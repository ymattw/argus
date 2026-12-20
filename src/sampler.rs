use std::ffi::CString;
use std::fs::{self, File};
use std::mem::MaybeUninit;
use std::os::unix::fs::FileExt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuTimes {
    pub user: u64,
    pub nice: u64,
    pub system: u64,
    pub idle: u64,
    pub iowait: u64,
    pub irq: u64,
    pub softirq: u64,
    pub steal: u64,
}

impl CpuTimes {
    pub fn total(&self) -> u64 {
        self.user
            .saturating_add(self.nice)
            .saturating_add(self.system)
            .saturating_add(self.idle)
            .saturating_add(self.iowait)
            .saturating_add(self.irq)
            .saturating_add(self.softirq)
            .saturating_add(self.steal)
    }

    pub fn idle_all(&self) -> u64 {
        self.idle.saturating_add(self.iowait)
    }

    pub fn delta_bp(prev: &CpuTimes, curr: &CpuTimes) -> (u16, u16) {
        let d_total = curr.total().saturating_sub(prev.total());
        if d_total == 0 {
            return (0, 0);
        }
        let d_idle = curr.idle_all().saturating_sub(prev.idle_all());
        let d_busy = d_total.saturating_sub(d_idle);
        let d_steal = curr.steal.saturating_sub(prev.steal);
        (ratio_to_bp(d_busy, d_total), ratio_to_bp(d_steal, d_total))
    }

    pub fn since_boot_bp(&self) -> (u16, u16) {
        let zero = CpuTimes {
            user: 0,
            nice: 0,
            system: 0,
            idle: 0,
            iowait: 0,
            irq: 0,
            softirq: 0,
            steal: 0,
        };
        Self::delta_bp(&zero, self)
    }

    pub fn per_core_delta_bp(prev: &[CpuTimes], curr: &[CpuTimes]) -> Vec<u16> {
        prev.iter()
            .zip(curr.iter())
            .map(|(p, c)| Self::delta_bp(p, c).0)
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemStats {
    pub mem_bp: u16,
    pub swap_bp: u16,
    pub mem_total_kb: u64,
    pub mem_used_kb: u64,
    pub swap_total_kb: u64,
    pub swap_used_kb: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetCounters {
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

impl NetCounters {
    /// Compute per-interval byte delta. If a counter decreases (NIC reset or
    /// counter wrap), treat the delta as 0 and let the caller advance baseline
    /// to `curr`.
    pub fn delta(prev: &NetCounters, curr: &NetCounters) -> (u64, u64) {
        let rx = curr.rx_bytes.saturating_sub(prev.rx_bytes);
        let tx = curr.tx_bytes.saturating_sub(prev.tx_bytes);
        (rx, tx)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiskCounters {
    pub read_bytes: u64,
    pub write_bytes: u64,
}

impl DiskCounters {
    pub fn delta(prev: &DiskCounters, curr: &DiskCounters) -> (u64, u64) {
        let r = curr.read_bytes.saturating_sub(prev.read_bytes);
        let w = curr.write_bytes.saturating_sub(prev.write_bytes);
        (r, w)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawSnapshot {
    pub cpu: CpuTimes,
    pub cpu_cores: Vec<CpuTimes>,
    pub net: NetCounters,
    pub disk: DiskCounters,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstantMetrics {
    pub mem_bp: u16,
    pub swap_bp: u16,
    pub load1_x100: i64,
    pub tcp_conns: i64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RootDiskInfo {
    pub used_pct: f64,
    pub avail_bytes: u64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct LiveExtras {
    pub root_disk: Option<RootDiskInfo>,
    pub uptime_secs: Option<f64>,
    pub zram_ratio: Option<f64>,
}

fn ratio_to_bp(num: u64, den: u64) -> u16 {
    if den == 0 {
        return 0;
    }
    let bp = (num as f64 / den as f64 * 10000.0).round();
    bp.clamp(0.0, 10000.0) as u16
}

fn parse_cpu_line(line: &str) -> Result<CpuTimes, String> {
    let mut parts = line.split_whitespace();
    let _label = parts.next();

    let next_u64 = |it: &mut std::str::SplitWhitespace<'_>, name: &str| {
        it.next()
            .ok_or_else(|| format!("missing {name} field in /proc/stat"))?
            .parse::<u64>()
            .map_err(|e| format!("invalid {name} field in /proc/stat: {e}"))
    };

    let user = next_u64(&mut parts, "user")?;
    let nice = next_u64(&mut parts, "nice")?;
    let system = next_u64(&mut parts, "system")?;
    let idle = next_u64(&mut parts, "idle")?;
    let iowait = next_u64(&mut parts, "iowait").unwrap_or(0);
    let irq = next_u64(&mut parts, "irq").unwrap_or(0);
    let softirq = next_u64(&mut parts, "softirq").unwrap_or(0);
    let steal = next_u64(&mut parts, "steal").unwrap_or(0);

    Ok(CpuTimes {
        user,
        nice,
        system,
        idle,
        iowait,
        irq,
        softirq,
        steal,
    })
}

pub fn parse_proc_stat(content: &str) -> Result<CpuTimes, String> {
    let line =
        content
            .lines()
            .find(|l| l.starts_with("cpu "))
            .ok_or_else(|| {
                "missing aggregate 'cpu' line in /proc/stat".to_string()
            })?;
    parse_cpu_line(line)
}

/// Parse at most `max` per-core lines (`cpu0`, `cpu1`, ...).
pub fn parse_proc_stat_cores(content: &str, max: usize) -> Vec<CpuTimes> {
    if max == 0 {
        return Vec::new();
    }
    content
        .lines()
        .take_while(|l| l.starts_with("cpu"))
        .filter(|line| {
            let Some(tok) = line.split_whitespace().next() else {
                return false;
            };
            let Some(rest) = tok.strip_prefix("cpu") else {
                return false;
            };
            !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
        })
        .take(max)
        .filter_map(|line| parse_cpu_line(line).ok())
        .collect()
}

pub fn parse_proc_meminfo(content: &str) -> Result<MemStats, String> {
    let mut mem_total: Option<u64> = None;
    let mut mem_avail: Option<u64> = None;
    let mut mem_free: u64 = 0;
    let mut buffers: u64 = 0;
    let mut cached: u64 = 0;
    let mut swap_total: u64 = 0;
    let mut swap_free: u64 = 0;

    for line in content.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let Some(val_str) = rest.split_whitespace().next() else {
            continue;
        };
        let Ok(val) = val_str.parse::<u64>() else {
            continue;
        };
        match key {
            "MemTotal" => mem_total = Some(val),
            "MemAvailable" => mem_avail = Some(val),
            "MemFree" => mem_free = val,
            "Buffers" => buffers = val,
            "Cached" => cached = val,
            "SwapTotal" => swap_total = val,
            "SwapFree" => swap_free = val,
            _ => {}
        }
    }

    let total = mem_total
        .ok_or_else(|| "missing MemTotal in /proc/meminfo".to_string())?;
    let avail = mem_avail.unwrap_or_else(|| {
        mem_free.saturating_add(buffers).saturating_add(cached)
    });
    let mem_used = total.saturating_sub(avail);
    let swap_used = swap_total.saturating_sub(swap_free);

    Ok(MemStats {
        mem_bp: ratio_to_bp(mem_used, total),
        swap_bp: ratio_to_bp(swap_used, swap_total),
        mem_total_kb: total,
        mem_used_kb: mem_used,
        swap_total_kb: swap_total,
        swap_used_kb: swap_used,
    })
}

pub fn parse_proc_loadavg(content: &str) -> Result<i64, String> {
    let first = content
        .split_whitespace()
        .next()
        .ok_or_else(|| "empty /proc/loadavg".to_string())?;
    let load1: f64 = first
        .parse()
        .map_err(|e| format!("invalid load1 in /proc/loadavg: {e}"))?;
    Ok((load1.max(0.0) * 100.0).round() as i64)
}

pub fn parse_proc_sockstat(content: &str) -> Result<i64, String> {
    for line in content.lines() {
        if !line.starts_with("TCP:") {
            continue;
        }
        let mut tokens = line.split_whitespace();
        while let Some(tok) = tokens.next() {
            if tok == "inuse" {
                let val_str = tokens.next().ok_or_else(|| {
                    "missing value after 'inuse' in /proc/net/sockstat"
                        .to_string()
                })?;
                let val: i64 = val_str.parse().map_err(|e| {
                    format!("invalid TCP inuse in /proc/net/sockstat: {e}")
                })?;
                return Ok(val.max(0));
            }
        }
    }
    Err("missing 'TCP: ... inuse' in /proc/net/sockstat".to_string())
}

pub fn parse_proc_net_route(content: &str) -> Option<String> {
    let mut best: Option<(bool, u32, String)> = None;
    for line in content.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 4 {
            continue;
        }
        let iface = cols[0];
        let dest = cols[1];
        if iface == "lo" || dest != "00000000" {
            continue;
        }
        let flags = u32::from_str_radix(cols[3], 16).unwrap_or(0);
        let is_up = (flags & 0x1) != 0;
        let metric = cols
            .get(6)
            .and_then(|m| m.parse::<u32>().ok())
            .unwrap_or(u32::MAX);

        let replace = match &best {
            None => true,
            Some((best_up, best_metric, _)) => {
                (is_up && !*best_up)
                    || (is_up == *best_up && metric < *best_metric)
            }
        };
        if replace {
            best = Some((is_up, metric, iface.to_string()));
        }
    }
    best.map(|(_, _, iface)| iface)
}

pub fn parse_proc_net_dev(
    content: &str,
    iface: &str,
) -> Result<NetCounters, String> {
    for line in content.lines().skip(2) {
        let Some((name, rest)) = line.split_once(':') else {
            continue;
        };
        if name.trim() != iface {
            continue;
        }
        let cols: Vec<&str> = rest.split_whitespace().collect();
        if cols.len() < 9 {
            return Err(format!(
                "malformed /proc/net/dev row for interface '{iface}'"
            ));
        }
        let rx_bytes: u64 = cols[0].parse().map_err(|e| {
            format!("invalid rx_bytes for '{iface}' in /proc/net/dev: {e}")
        })?;
        let tx_bytes: u64 = cols[8].parse().map_err(|e| {
            format!("invalid tx_bytes for '{iface}' in /proc/net/dev: {e}")
        })?;
        return Ok(NetCounters { rx_bytes, tx_bytes });
    }
    Err(format!("interface '{iface}' not found in /proc/net/dev"))
}

pub fn parse_proc_uptime(content: &str) -> Result<f64, String> {
    let first = content
        .split_whitespace()
        .next()
        .ok_or_else(|| "empty /proc/uptime".to_string())?;
    let secs: f64 = first
        .parse()
        .map_err(|e| format!("invalid uptime in /proc/uptime: {e}"))?;
    Ok(secs.max(0.0))
}

pub fn parse_zram_mm_stat(content: &str) -> Option<f64> {
    let mut parts = content.split_whitespace();
    let orig: f64 = parts.next()?.parse().ok()?;
    let compr: f64 = parts.next()?.parse().ok()?;
    if compr > 0.0 && orig >= 0.0 {
        Some(orig / compr)
    } else {
        None
    }
}

pub fn detect_default_iface() -> Result<String, String> {
    let content = fs::read_to_string("/proc/net/route")
        .map_err(|e| format!("failed to read /proc/net/route: {e}"))?;
    parse_proc_net_route(&content).ok_or_else(|| {
        "no default network interface found in /proc/net/route".to_string()
    })
}

pub fn resolve_iface(override_iface: Option<&str>) -> Result<String, String> {
    match override_iface {
        Some(iface) if !iface.trim().is_empty() => Ok(iface.trim().to_string()),
        _ => detect_default_iface(),
    }
}

pub fn is_whole_disk(name: &str) -> bool {
    for prefix in ["sd", "vd", "hd", "xvd"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            return !rest.is_empty()
                && rest.bytes().all(|b| b.is_ascii_lowercase());
        }
    }
    if let Some(rest) = name.strip_prefix("nvme") {
        if let Some((ctrl, ns)) = rest.split_once('n') {
            return !ctrl.is_empty()
                && !ns.is_empty()
                && ctrl.bytes().all(|b| b.is_ascii_digit())
                && ns.bytes().all(|b| b.is_ascii_digit());
        }
        return false;
    }
    if let Some(rest) = name.strip_prefix("mmcblk") {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

/// Sum read/write bytes across whole physical block devices in
/// `/proc/diskstats` (sectors are always 512 bytes in the Linux kernel).
pub fn parse_proc_diskstats(content: &str) -> DiskCounters {
    let mut read_sectors: u64 = 0;
    let mut write_sectors: u64 = 0;
    for line in content.lines() {
        // major minor name reads merged sectors_read ms writes merged
        // sectors_written
        let mut it = line.split_whitespace();
        let Some(name) = it.nth(2) else {
            continue;
        };
        if !is_whole_disk(name) {
            continue;
        }
        let (Some(r), Some(w)) = (it.nth(2), it.nth(3)) else {
            continue;
        };
        if let (Ok(r), Ok(w)) = (r.parse::<u64>(), w.parse::<u64>()) {
            read_sectors = read_sectors.saturating_add(r);
            write_sectors = write_sectors.saturating_add(w);
        }
    }
    DiskCounters {
        read_bytes: read_sectors.saturating_mul(512),
        write_bytes: write_sectors.saturating_mul(512),
    }
}

/// Kept-open procfs/sysfs file re-read from offset 0 into a reused buffer:
/// avoids open/close/statx and heap allocation on every sample.
struct ProcFile {
    path: &'static str,
    file: File,
    buf: Vec<u8>,
}

impl ProcFile {
    fn open(path: &'static str) -> Result<Self, String> {
        let file = File::open(path)
            .map_err(|e| format!("failed to open {path}: {e}"))?;
        Ok(Self {
            path,
            file,
            buf: vec![0; 4096],
        })
    }

    fn read(&mut self) -> Result<&str, String> {
        let mut len = 0;
        loop {
            if len == self.buf.len() {
                self.buf.resize(self.buf.len() * 2, 0);
            }
            let n = self
                .file
                .read_at(&mut self.buf[len..], len as u64)
                .map_err(|e| format!("failed to read {}: {e}", self.path))?;
            if n == 0 {
                break;
            }
            len += n;
        }
        std::str::from_utf8(&self.buf[..len])
            .map_err(|e| format!("invalid UTF-8 in {}: {e}", self.path))
    }
}

enum NetSource {
    /// `/sys/class/net/<iface>/statistics/{rx,tx}_bytes`: O(1) in kernel.
    Sysfs(File, File, [u8; 32]),
    ProcNetDev(ProcFile, String),
}

impl NetSource {
    fn open(iface: &str) -> Result<Self, String> {
        let dir = format!("/sys/class/net/{iface}/statistics");
        if let (Ok(rx), Ok(tx)) = (
            File::open(format!("{dir}/rx_bytes")),
            File::open(format!("{dir}/tx_bytes")),
        ) {
            return Ok(Self::Sysfs(rx, tx, [0; 32]));
        }
        Ok(Self::ProcNetDev(
            ProcFile::open("/proc/net/dev")?,
            iface.to_string(),
        ))
    }

    fn read(&mut self) -> Result<NetCounters, String> {
        match self {
            Self::Sysfs(rx, tx, buf) => Ok(NetCounters {
                rx_bytes: read_u64_at(rx, buf)?,
                tx_bytes: read_u64_at(tx, buf)?,
            }),
            Self::ProcNetDev(f, iface) => parse_proc_net_dev(f.read()?, iface),
        }
    }
}

fn read_u64_at(f: &File, buf: &mut [u8; 32]) -> Result<u64, String> {
    let n = f
        .read_at(buf, 0)
        .map_err(|e| format!("failed to read NIC counter: {e}"))?;
    std::str::from_utf8(&buf[..n])
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .ok_or_else(|| "invalid NIC counter in sysfs".to_string())
}

/// Persistent sampler used by the collector and Live view.
pub struct ProcReader {
    stat: ProcFile,
    net: NetSource,
    disk: Option<ProcFile>,
    meminfo: ProcFile,
    loadavg: ProcFile,
    sockstat: ProcFile,
    max_cores: usize,
}

impl ProcReader {
    /// `max_cores` caps per-core parsing (0 skips per-core lines entirely).
    pub fn new(iface: &str, max_cores: usize) -> Result<Self, String> {
        Ok(Self {
            stat: ProcFile::open("/proc/stat")?,
            net: NetSource::open(iface)?,
            disk: ProcFile::open("/proc/diskstats").ok(),
            meminfo: ProcFile::open("/proc/meminfo")?,
            loadavg: ProcFile::open("/proc/loadavg")?,
            sockstat: ProcFile::open("/proc/net/sockstat")?,
            max_cores,
        })
    }

    pub fn raw_snapshot(&mut self) -> Result<RawSnapshot, String> {
        let stat = self.stat.read()?;
        let cpu = parse_proc_stat(stat)?;
        let cpu_cores = parse_proc_stat_cores(stat, self.max_cores);
        let net = self.net.read()?;
        let disk = self
            .disk
            .as_mut()
            .and_then(|f| f.read().ok().map(parse_proc_diskstats))
            .unwrap_or_default();
        Ok(RawSnapshot {
            cpu,
            cpu_cores,
            net,
            disk,
        })
    }

    pub fn instant_metrics(&mut self) -> Result<InstantMetrics, String> {
        let mem = parse_proc_meminfo(self.meminfo.read()?)?;
        let load1_x100 = parse_proc_loadavg(self.loadavg.read()?)?;
        let tcp_conns = parse_proc_sockstat(self.sockstat.read()?)?;
        Ok(InstantMetrics {
            mem_bp: mem.mem_bp,
            swap_bp: mem.swap_bp,
            load1_x100,
            tcp_conns,
        })
    }
}

pub fn read_uptime_secs() -> Option<f64> {
    let content = fs::read_to_string("/proc/uptime").ok()?;
    parse_proc_uptime(&content).ok()
}

pub fn read_zram_ratio() -> Option<f64> {
    let content = fs::read_to_string("/sys/block/zram0/mm_stat").ok()?;
    parse_zram_mm_stat(&content)
}

#[allow(clippy::unnecessary_cast)]
pub fn read_root_disk_info() -> Option<RootDiskInfo> {
    let path = CString::new("/").ok()?;
    let mut stat = MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` is a valid NUL-terminated C string and `stat` is a valid
    // writable pointer for `statvfs`.
    let rc = unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: `statvfs` returned 0 so `stat` is initialized.
    let st = unsafe { stat.assume_init() };
    let blocks = st.f_blocks as u64;
    let bfree = st.f_bfree as u64;
    let bavail = st.f_bavail as u64;
    let unit = if st.f_frsize > 0 {
        st.f_frsize as u64
    } else {
        st.f_bsize as u64
    };
    let used = blocks.saturating_sub(bfree);
    let effective_total = used.saturating_add(bavail);
    if effective_total == 0 {
        return None;
    }
    Some(RootDiskInfo {
        used_pct: (used as f64 / effective_total as f64 * 100.0)
            .clamp(0.0, 100.0),
        avail_bytes: bavail.saturating_mul(unit),
    })
}

pub fn read_live_extras() -> LiveExtras {
    LiveExtras {
        root_disk: read_root_disk_info(),
        uptime_secs: read_uptime_secs(),
        zram_ratio: read_zram_ratio(),
    }
}

pub fn read_cpu_cores() -> Option<usize> {
    std::thread::available_parallelism()
        .ok()
        .map(std::num::NonZeroUsize::get)
}

pub fn read_mem_totals_bytes() -> Option<(u64, u64)> {
    let content = fs::read_to_string("/proc/meminfo").ok()?;
    let mem = parse_proc_meminfo(&content).ok()?;
    if mem.mem_total_kb > 0 {
        Some((
            mem.mem_total_kb.saturating_mul(1024),
            mem.swap_total_kb.saturating_mul(1024),
        ))
    } else {
        None
    }
}

pub fn read_hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is valid writable memory of length 256.
    let rc = unsafe {
        libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len())
    };
    if rc == 0 {
        let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        if let Ok(s) = std::str::from_utf8(&buf[..len]) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    "unknown".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_proc_stat_and_delta() {
        let sample1 = "\
cpu  100 10 50 800 20 5 5 10 0 0
cpu0 100 10 50 800 20 5 5 10 0 0
";
        let sample2 = "\
cpu  150 10 70 840 30 5 5 20 0 0
cpu0 150 10 70 840 30 5 5 20 0 0
";
        let c1 = parse_proc_stat(sample1).unwrap();
        let c2 = parse_proc_stat(sample2).unwrap();
        assert_eq!(c1.total(), 1000);
        assert_eq!(c2.total(), 1130);

        // d_total = 130, d_idle = 40 + 10 = 50, d_busy = 80, d_steal = 10
        let (cpu_bp, steal_bp) = CpuTimes::delta_bp(&c1, &c2);
        assert_eq!(cpu_bp, ((80.0 / 130.0) * 10000.0_f64).round() as u16);
        assert_eq!(steal_bp, ((10.0 / 130.0) * 10000.0_f64).round() as u16);
    }

    #[test]
    fn test_parse_proc_stat_per_core_delta() {
        let s1 = "\
cpu  200 0 0 800 0 0 0 0
cpu0 100 0 0 400 0 0 0 0
cpu1 100 0 0 400 0 0 0 0
intr 123
";
        let s2 = "\
cpu  280 0 0 920 0 0 0 0
cpu0 160 0 0 440 0 0 0 0
cpu1 120 0 0 480 0 0 0 0
";
        let cores1 = parse_proc_stat_cores(s1, usize::MAX);
        let cores2 = parse_proc_stat_cores(s2, usize::MAX);
        assert_eq!(cores1.len(), 2);
        assert_eq!(cores2.len(), 2);
        assert!(parse_proc_stat_cores(s1, 0).is_empty());
        assert_eq!(parse_proc_stat_cores(s1, 1).len(), 1);
        // cpu0: 60/100 = 60%, cpu1: 20/100 = 20%, agg: 80/200 = 40%
        assert_eq!(
            CpuTimes::per_core_delta_bp(&cores1, &cores2),
            vec![6000, 2000]
        );
    }

    #[test]
    fn test_cpu_delta_zero_total() {
        let c = CpuTimes {
            user: 10,
            nice: 0,
            system: 5,
            idle: 85,
            iowait: 0,
            irq: 0,
            softirq: 0,
            steal: 0,
        };
        assert_eq!(CpuTimes::delta_bp(&c, &c), (0, 0));
    }

    #[test]
    fn test_cpu_since_boot() {
        let c = CpuTimes {
            user: 20,
            nice: 0,
            system: 5,
            idle: 70,
            iowait: 0,
            irq: 0,
            softirq: 0,
            steal: 5,
        };
        // total=100, busy=30, steal=5
        assert_eq!(c.since_boot_bp(), (3000, 500));
    }

    #[test]
    fn test_parse_proc_meminfo() {
        let content = "\
MemTotal:        1000000 kB
MemFree:          100000 kB
MemAvailable:     750000 kB
Buffers:           50000 kB
Cached:           500000 kB
SwapTotal:        500000 kB
SwapFree:         400000 kB
";
        let m = parse_proc_meminfo(content).unwrap();
        assert_eq!(m.mem_bp, 2500);
        assert_eq!(m.swap_bp, 2000);
        assert_eq!(m.mem_used_kb, 250_000);
        assert_eq!(m.swap_used_kb, 100_000);
    }

    #[test]
    fn test_parse_proc_meminfo_no_swap() {
        let content = "\
MemTotal:        1000000 kB
MemAvailable:     600000 kB
SwapTotal:             0 kB
SwapFree:              0 kB
";
        let m = parse_proc_meminfo(content).unwrap();
        assert_eq!(m.mem_bp, 4000);
        assert_eq!(m.swap_bp, 0);
    }

    #[test]
    fn test_parse_proc_loadavg() {
        let content = "0.12 0.25 0.30 1/120 4567\n";
        assert_eq!(parse_proc_loadavg(content).unwrap(), 12);
    }

    #[test]
    fn test_parse_proc_sockstat() {
        let content = "\
sockets: used 132
TCP: inuse 48 orphan 0 tw 3 alloc 52 mem 8
UDP: inuse 4 mem 2
";
        assert_eq!(parse_proc_sockstat(content).unwrap(), 48);
    }

    #[test]
    fn test_parse_proc_net_route() {
        let content = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT
lo\t00000000\t00000000\t0003\t0\t0\t0\t00000000\t0\t0\t0
eth1\t00000000\t0100000A\t0003\t0\t0\t200\t00000000\t0\t0\t0
ens3\t00000000\t0100000A\t0003\t0\t0\t100\t00000000\t0\t0\t0
ens3\t0000000A\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0
";
        assert_eq!(parse_proc_net_route(content).as_deref(), Some("ens3"));
    }

    #[test]
    fn test_parse_proc_net_dev_and_delta_reset() {
        let content = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 123456      100    0    0    0     0          0         0   123456      100    0    0    0     0       0          0
  ens3: 9000000    5000    0    0    0     0          0         0  4000000     3000    0    0    0     0       0          0
";
        let n1 = parse_proc_net_dev(content, "ens3").unwrap();
        assert_eq!(n1.rx_bytes, 9_000_000);
        assert_eq!(n1.tx_bytes, 4_000_000);

        let n2 = NetCounters {
            rx_bytes: 9_500_000,
            tx_bytes: 4_250_000,
        };
        assert_eq!(NetCounters::delta(&n1, &n2), (500_000, 250_000));

        // Counter reset (NIC recreated or rebooted)
        let n3 = NetCounters {
            rx_bytes: 1_000,
            tx_bytes: 500,
        };
        assert_eq!(NetCounters::delta(&n2, &n3), (0, 0));

        // Subsequent sample diffs from new baseline n3
        let n4 = NetCounters {
            rx_bytes: 3_500,
            tx_bytes: 2_000,
        };
        assert_eq!(NetCounters::delta(&n3, &n4), (2_500, 1_500));
    }

    #[test]
    fn test_parse_proc_uptime_and_zram() {
        assert_eq!(parse_proc_uptime("12345.67 9876.54\n").unwrap(), 12345.67);
        let zram = "104857600 26214400 30000000 0 30000000 0 0 0\n";
        let ratio = parse_zram_mm_stat(zram).unwrap();
        assert!((ratio - 4.0).abs() < 1e-9);
        assert_eq!(parse_zram_mm_stat("0 0 0 0 0 0 0 0\n"), None);
    }

    #[test]
    fn test_parse_proc_diskstats_and_whole_disk_filter() {
        assert!(is_whole_disk("sda"));
        assert!(is_whole_disk("vda"));
        assert!(is_whole_disk("xvda"));
        assert!(is_whole_disk("nvme0n1"));
        assert!(is_whole_disk("mmcblk0"));
        assert!(!is_whole_disk("sda1"));
        assert!(!is_whole_disk("sda15"));
        assert!(!is_whole_disk("nvme0n1p1"));
        assert!(!is_whole_disk("mmcblk0p1"));
        assert!(!is_whole_disk("mmcblk0boot0"));
        assert!(!is_whole_disk("loop0"));
        assert!(!is_whole_disk("zram0"));
        assert!(!is_whole_disk("dm-0"));

        let content = "\
   8       0 sda 100 0 2000 50 200 0 4000 80 0 100 130
   8       1 sda1 90 0 1800 40 180 0 3600 70 0 90 110
 252       0 zram0 50 0 1000 10 50 0 1000 10 0 10 20
 259       0 nvme0n1 10 0 500 5 20 0 1000 8 0 10 13
 259       1 nvme0n1p1 10 0 500 5 20 0 1000 8 0 10 13
";
        let d1 = parse_proc_diskstats(content);
        // Only sda (2000r / 4000w) + nvme0n1 (500r / 1000w) counted
        assert_eq!(d1.read_bytes, 2500 * 512);
        assert_eq!(d1.write_bytes, 5000 * 512);

        let d2 = DiskCounters {
            read_bytes: 3000 * 512,
            write_bytes: 5500 * 512,
        };
        assert_eq!(DiskCounters::delta(&d1, &d2), (500 * 512, 500 * 512));
    }

    #[test]
    fn test_root_disk_and_hostname() {
        let disk = read_root_disk_info();
        assert!(disk.is_some());
        let d = disk.unwrap();
        assert!((0.0..=100.0).contains(&d.used_pct));
        assert!(d.avail_bytes > 0);
        assert!(!read_hostname().is_empty());
        assert!(read_cpu_cores().unwrap_or(0) >= 1);
    }
}
