use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use signal_hook::consts::signal::{SIGINT, SIGTERM};
use signal_hook::flag;
use signal_hook::low_level::pipe as sig_pipe;

use crate::db::{Database, Sample};
use crate::sampler::{
    read_uptime_secs, resolve_iface, CpuTimes, DiskCounters, InstantMetrics,
    NetCounters, ProcReader, RawSnapshot,
};

const CLEANUP_EVERY_WRITES: u64 = 1440;
const BOOT_CAPTURE_MAX_UPTIME_SECS: f64 = 300.0;
/// Fixed sampling interval and batch size optimized for low CPU and minimal
/// WAL write amplification (~80% fewer disk writes, <=15 min max crash loss).
const SAMPLE_INTERVAL_SECS: u64 = 60;
const FLUSH_EVERY_SAMPLES: usize = 15;

pub fn should_record_boot_sample(
    uptime_secs: f64,
    now_ts: i64,
    last_ts: Option<i64>,
) -> bool {
    if !(uptime_secs > 0.0 && uptime_secs < BOOT_CAPTURE_MAX_UPTIME_SECS) {
        return false;
    }
    let boot_ts = now_ts.saturating_sub(uptime_secs.floor() as i64);
    match last_ts {
        None => true,
        Some(ts) => ts < boot_ts,
    }
}

pub fn build_delta_sample(
    ts: i64,
    dt_sec: i64,
    prev: &RawSnapshot,
    curr: &RawSnapshot,
    instant: &InstantMetrics,
) -> Sample {
    let (cpu_bp, steal_bp) = CpuTimes::delta_bp(&prev.cpu, &curr.cpu);
    let (rx_bytes, tx_bytes) = NetCounters::delta(&prev.net, &curr.net);
    let (disk_read_bytes, disk_write_bytes) =
        DiskCounters::delta(&prev.disk, &curr.disk);
    Sample {
        ts,
        dt_sec: dt_sec.max(1),
        cpu_bp,
        steal_bp,
        mem_bp: instant.mem_bp,
        swap_bp: instant.swap_bp,
        load1_x100: instant.load1_x100,
        tcp_conns: instant.tcp_conns,
        rx_bytes,
        tx_bytes,
        disk_read_bytes,
        disk_write_bytes,
    }
}

pub fn build_boot_sample(
    ts: i64,
    uptime_secs: f64,
    snap: &RawSnapshot,
    instant: &InstantMetrics,
) -> Sample {
    let (cpu_bp, steal_bp) = snap.cpu.since_boot_bp();
    Sample {
        ts,
        dt_sec: (uptime_secs.round() as i64).max(1),
        cpu_bp,
        steal_bp,
        mem_bp: instant.mem_bp,
        swap_bp: instant.swap_bp,
        load1_x100: instant.load1_x100,
        tcp_conns: instant.tcp_conns,
        rx_bytes: snap.net.rx_bytes,
        tx_bytes: snap.net.tx_bytes,
        disk_read_bytes: snap.disk.read_bytes,
        disk_write_bytes: snap.disk.write_bytes,
    }
}

/// Block until either `timeout` elapses or the signal self-pipe becomes
/// readable, avoiding periodic wakeups during long sampling intervals.
fn wait_or_signal(rx: &UnixStream, timeout: Duration) -> bool {
    let mut pfd = libc::pollfd {
        fd: rx.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let ms = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
    // SAFETY: `pfd` is a valid pointer to a single `pollfd` struct.
    let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
    rc > 0 && (pfd.revents & libc::POLLIN) != 0
}

/// Maximum samples kept in memory while the DB keeps rejecting writes.
const MAX_PENDING: usize = 1440;

/// Write buffered samples in one transaction. On failure keep them (bounded
/// by `MAX_PENDING`) so the next flush retries.
fn flush(db: &Database, pending: &mut Vec<Sample>) -> bool {
    if pending.is_empty() {
        return true;
    }
    match db.insert_samples(pending) {
        Ok(()) => {
            pending.clear();
            true
        }
        Err(e) => {
            eprintln!("argus collect: failed to insert samples: {e}");
            if pending.len() > MAX_PENDING {
                pending.drain(..pending.len() - MAX_PENDING);
            }
            false
        }
    }
}

pub fn run_collector(
    db_path: &Path,
    retention_days: u64,
    iface_override: Option<&str>,
) -> Result<(), String> {
    if retention_days == 0 {
        return Err("retention-days must be at least 1 day".to_string());
    }

    let stop = Arc::new(AtomicBool::new(false));
    flag::register(SIGTERM, Arc::clone(&stop))
        .map_err(|e| format!("failed to register SIGTERM handler: {e}"))?;
    flag::register(SIGINT, Arc::clone(&stop))
        .map_err(|e| format!("failed to register SIGINT handler: {e}"))?;

    let (sig_rx, sig_tx) = UnixStream::pair()
        .map_err(|e| format!("failed to create signal wakeup pipe: {e}"))?;
    sig_rx
        .set_nonblocking(true)
        .map_err(|e| format!("failed to configure signal pipe: {e}"))?;
    sig_tx
        .set_nonblocking(true)
        .map_err(|e| format!("failed to configure signal pipe: {e}"))?;
    let sig_tx2 = sig_tx
        .try_clone()
        .map_err(|e| format!("failed to clone signal pipe: {e}"))?;
    sig_pipe::register(SIGTERM, sig_tx)
        .map_err(|e| format!("failed to register SIGTERM pipe: {e}"))?;
    sig_pipe::register(SIGINT, sig_tx2)
        .map_err(|e| format!("failed to register SIGINT pipe: {e}"))?;

    let iface = resolve_iface(iface_override)?;
    let db = Database::open_rw(db_path)?;
    let mut reader = ProcReader::new(&iface, 0)?;

    let mut prev_snap = reader.raw_snapshot()?;
    let mut prev_instant = Instant::now();
    let mut writes_since_cleanup: u64 = 0;
    let mut pending: Vec<Sample> = Vec::with_capacity(FLUSH_EVERY_SAMPLES);

    // Capture traffic accrued between kernel boot and service startup when the
    // machine just rebooted and no post-boot sample exists yet.
    if let Some(uptime_secs) = read_uptime_secs() {
        let now_ts = Utc::now().timestamp();
        let last_ts = db.last_sample_ts()?;
        if should_record_boot_sample(uptime_secs, now_ts, last_ts)
            && (prev_snap.net.rx_bytes > 0
                || prev_snap.net.tx_bytes > 0
                || prev_snap.disk.read_bytes > 0
                || prev_snap.disk.write_bytes > 0)
        {
            if let Ok(instant) = reader.instant_metrics() {
                let sample = build_boot_sample(
                    now_ts,
                    uptime_secs,
                    &prev_snap,
                    &instant,
                );
                if let Err(e) = db.insert_sample(&sample) {
                    eprintln!(
                        "argus collect: failed to write boot sample: {e}"
                    );
                } else {
                    writes_since_cleanup += 1;
                }
            }
        }
    }

    let interval = Duration::from_secs(SAMPLE_INTERVAL_SECS);

    while !stop.load(Ordering::Relaxed) {
        let elapsed = prev_instant.elapsed();
        if elapsed < interval {
            let remaining = interval - elapsed;
            if wait_or_signal(&sig_rx, remaining) {
                break;
            }
            continue;
        }

        let now_instant = Instant::now();
        let dt_sec =
            now_instant.duration_since(prev_instant).as_secs().max(1) as i64;
        let now_ts = Utc::now().timestamp();

        match (reader.raw_snapshot(), reader.instant_metrics()) {
            (Ok(curr_snap), Ok(instant)) => {
                pending.push(build_delta_sample(
                    now_ts, dt_sec, &prev_snap, &curr_snap, &instant,
                ));
                let batch = pending.len() as u64;
                if batch >= FLUSH_EVERY_SAMPLES as u64
                    && flush(&db, &mut pending)
                {
                    writes_since_cleanup += batch;
                    if writes_since_cleanup >= CLEANUP_EVERY_WRITES {
                        if let Err(e) =
                            db.cleanup_retention(now_ts, retention_days)
                        {
                            eprintln!(
                                "argus collect: retention cleanup failed: {e}"
                            );
                        }
                        db.shrink_memory();
                        writes_since_cleanup = 0;
                    }
                }
                prev_snap = curr_snap;
                prev_instant = now_instant;
            }
            (Err(e), _) | (_, Err(e)) => {
                eprintln!("argus collect: sampling error: {e}");
                prev_instant = now_instant;
            }
        }
    }

    // Flush trailing interval bytes on graceful shutdown (SIGTERM / SIGINT).
    let tail_secs = prev_instant.elapsed().as_secs();
    if tail_secs >= 1 {
        if let (Ok(curr_snap), Ok(instant)) =
            (reader.raw_snapshot(), reader.instant_metrics())
        {
            let now_ts = Utc::now().timestamp();
            pending.push(build_delta_sample(
                now_ts,
                tail_secs as i64,
                &prev_snap,
                &curr_snap,
                &instant,
            ));
        }
    }
    flush(&db, &mut pending);

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn snap(
        user: u64,
        idle: u64,
        steal: u64,
        rx_bytes: u64,
        tx_bytes: u64,
    ) -> RawSnapshot {
        RawSnapshot {
            cpu: CpuTimes {
                user,
                nice: 0,
                system: 0,
                idle,
                iowait: 0,
                irq: 0,
                softirq: 0,
                steal,
            },
            cpu_cores: Vec::new(),
            net: NetCounters { rx_bytes, tx_bytes },
            disk: DiskCounters {
                read_bytes: rx_bytes / 2,
                write_bytes: tx_bytes / 2,
            },
        }
    }

    #[test]
    fn test_should_record_boot_sample() {
        let now = 1_700_000_100;
        assert!(should_record_boot_sample(45.0, now, Some(now - 600)));
        assert!(should_record_boot_sample(45.0, now, None));
        assert!(!should_record_boot_sample(45.0, now, Some(now - 10)));
        assert!(!should_record_boot_sample(3600.0, now, None));
        assert!(!should_record_boot_sample(3600.0, now, Some(now - 5000)));
    }

    #[test]
    fn test_build_delta_sample_and_reset() {
        let prev = snap(100, 900, 0, 5_000_000, 2_000_000);
        let curr = snap(140, 950, 10, 5_600_000, 2_300_000);
        let inst = InstantMetrics {
            mem_bp: 2500,
            swap_bp: 100,
            load1_x100: 25,
            tcp_conns: 40,
        };

        let s = build_delta_sample(1_700_000_060, 60, &prev, &curr, &inst);
        assert_eq!(s.cpu_bp, 5000);
        assert_eq!(s.steal_bp, 1000);
        assert_eq!(s.rx_bytes, 600_000);
        assert_eq!(s.tx_bytes, 300_000);

        let reset = snap(150, 960, 10, 1000, 500);
        let s2 = build_delta_sample(1_700_000_120, 60, &curr, &reset, &inst);
        assert_eq!(s2.rx_bytes, 0);
        assert_eq!(s2.tx_bytes, 0);
    }

    #[test]
    fn test_build_boot_sample() {
        let s0 = snap(30, 65, 5, 123_456, 65_432);
        let inst = InstantMetrics {
            mem_bp: 2100,
            swap_bp: 0,
            load1_x100: 15,
            tcp_conns: 12,
        };
        let sample = build_boot_sample(1_700_000_050, 42.4, &s0, &inst);
        assert_eq!(sample.dt_sec, 42);
        assert_eq!(sample.cpu_bp, 3500);
        assert_eq!(sample.steal_bp, 500);
        assert_eq!(sample.rx_bytes, 123_456);
        assert_eq!(sample.tx_bytes, 65_432);
    }

    #[test]
    fn test_wait_or_signal_timeout_and_wakeup() {
        let (rx, mut tx) = UnixStream::pair().unwrap();
        rx.set_nonblocking(true).unwrap();

        assert!(!wait_or_signal(&rx, Duration::from_millis(10)));

        tx.write_all(&[1]).unwrap();
        assert!(wait_or_signal(&rx, Duration::from_secs(5)));
    }
}
