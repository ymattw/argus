use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use chrono::Utc;
use signal_hook::consts::signal::{SIGINT, SIGTERM};
use signal_hook::low_level::pipe as sig_pipe;

use crate::db::{Database, Sample};
use crate::sampler::{
    detect_default_iface, read_uptime_secs, CpuTimes, DiskCounters,
    InstantMetrics, NetCounters, ProcReader, RawSnapshot,
};

const CLEANUP_EVERY_WRITES: u64 = 1440;
const BOOT_CAPTURE_MAX_UPTIME_SECS: f64 = 300.0;
/// Fixed collector parameters optimized for minimal CPU, memory, and disk
/// writes: 60s sampling, 15-sample batch commits (~80% fewer WAL writes,
/// <=15 min max crash loss), and 183-day (6-month) retention.
const SAMPLE_INTERVAL_SECS: u64 = 60;
const FLUSH_EVERY_SAMPLES: usize = 15;
const RETENTION_DAYS: u64 = 183;

fn should_record_boot_sample(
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

fn build_delta_sample(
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

fn build_boot_sample(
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
    let ms = if timeout.is_zero() {
        0
    } else {
        // Round up so sub-millisecond remainders don't busy-spin poll(2).
        let ceil_ms = timeout.as_nanos().div_ceil(1_000_000);
        i32::try_from(ceil_ms).unwrap_or(i32::MAX)
    };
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

pub fn run_collector(db_path: &Path) -> Result<(), String> {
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
    for (sig, tx, name) in
        [(SIGTERM, sig_tx, "SIGTERM"), (SIGINT, sig_tx2, "SIGINT")]
    {
        sig_pipe::register(sig, tx)
            .map_err(|e| format!("failed to register {name} pipe: {e}"))?;
    }

    let iface = detect_default_iface()?;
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
                if let Err(e) = db.insert_samples(&[sample]) {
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

    loop {
        if let Some(remaining) = interval.checked_sub(prev_instant.elapsed()) {
            if wait_or_signal(&sig_rx, remaining) {
                break;
            }
            if prev_instant.elapsed() < interval {
                continue;
            }
        } else if wait_or_signal(&sig_rx, Duration::ZERO) {
            break;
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
                            db.cleanup_retention(now_ts, RETENTION_DAYS)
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
    fn test_wait_or_signal_timeout_and_wakeup() {
        let (rx, mut tx) = UnixStream::pair().unwrap();
        rx.set_nonblocking(true).unwrap();

        assert!(!wait_or_signal(&rx, Duration::from_millis(10)));

        tx.write_all(&[1]).unwrap();
        assert!(wait_or_signal(&rx, Duration::from_secs(5)));
    }
}
