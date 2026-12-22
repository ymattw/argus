use std::borrow::Cow;
use std::fmt;
use std::ops::Range;

use chrono::{
    DateTime, Datelike, Local, NaiveDate, NaiveDateTime, TimeZone, Utc,
};
use clap::ValueEnum;

use crate::db::Sample;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TimeRange {
    #[value(name = "1h")]
    H1,
    #[value(name = "24h")]
    H24,
    #[value(name = "7d")]
    D7,
    #[value(name = "30d")]
    D30,
    #[value(name = "6m")]
    M6,
}

impl TimeRange {
    pub const ALL: [Self; 5] =
        [Self::H1, Self::H24, Self::D7, Self::D30, Self::M6];

    pub fn label(self) -> &'static str {
        match self {
            Self::H1 => "1h",
            Self::H24 => "24h",
            Self::D7 => "7d",
            Self::D30 => "30d",
            Self::M6 => "6m",
        }
    }

    pub fn duration_secs(self) -> i64 {
        match self {
            Self::H1 => 3_600,
            Self::H24 => 86_400,
            Self::D7 => 7 * 86_400,
            Self::D30 => 30 * 86_400,
            Self::M6 => 183 * 86_400,
        }
    }

    fn expected_samples(self) -> usize {
        (self.duration_secs() / 60) as usize
    }

    fn is_daily_chart(self) -> bool {
        matches!(self, Self::D7 | Self::D30 | Self::M6)
    }
}

impl fmt::Display for TimeRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggMode {
    P95,
    Mean,
}

impl AggMode {
    pub fn toggle(self) -> Self {
        match self {
            Self::P95 => Self::Mean,
            Self::Mean => Self::P95,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::P95 => "P95",
            Self::Mean => "Mean",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct StatValues {
    pub p95: f64,
    pub mean: f64,
    pub max: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Summary {
    pub count: usize,
    pub expected: usize,
    pub completeness_pct: f64,
    pub cpu: StatValues,
    pub steal: StatValues,
    pub mem: StatValues,
    pub swap: StatValues,
    pub load1: StatValues,
    pub tcp_conns: StatValues,
    pub rx_bps: StatValues,
    pub tx_bps: StatValues,
    pub total_rx_bytes: u64,
    pub total_tx_bytes: u64,
    pub disk_read_bps: StatValues,
    pub disk_write_bps: StatValues,
    pub total_disk_read_bytes: u64,
    pub total_disk_write_bytes: u64,
    pub latest_load1: Option<f64>,
    pub latest_tcp_conns: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DailyRow {
    pub date: NaiveDate,
    pub samples: usize,
    pub cpu_p95: f64,
    pub cpu_mean: f64,
    pub steal_p95: f64,
    pub mem_p95: f64,
    pub mem_mean: f64,
    pub swap_p95: f64,
    pub rx_bps_p95: f64,
    pub rx_bps_mean: f64,
    pub tx_bps_p95: f64,
    pub tx_bps_mean: f64,
    pub total_rx_bytes: u64,
    pub total_tx_bytes: u64,
    pub disk_read_bps_p95: f64,
    pub disk_write_bps_p95: f64,
    pub total_disk_read_bytes: u64,
    pub total_disk_write_bytes: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChartPoint {
    pub x: f64,
    pub cpu: f64,
    pub mem: f64,
    pub swap: f64,
    pub rx_bps: f64,
    pub tx_bps: f64,
    pub disk_read_bps: f64,
    pub disk_write_bps: f64,
}

fn rx_rate_bps(s: &Sample) -> f64 {
    s.rx_bytes as f64 * 8.0 / s.dt_sec.max(1) as f64
}

fn tx_rate_bps(s: &Sample) -> f64 {
    s.tx_bytes as f64 * 8.0 / s.dt_sec.max(1) as f64
}

fn disk_read_bps(s: &Sample) -> f64 {
    s.disk_read_bytes as f64 / s.dt_sec.max(1) as f64
}

fn disk_write_bps(s: &Sample) -> f64 {
    s.disk_write_bytes as f64 / s.dt_sec.max(1) as f64
}

fn p95_idx(n: usize) -> usize {
    ((0.95 * n as f64).ceil() as usize)
        .saturating_sub(1)
        .min(n - 1)
}

/// Nearest-rank P95 via in-place O(n) selection (reorders `values`).
fn p95_in_place(values: &mut [f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let idx = p95_idx(values.len());
    *values.select_nth_unstable_by(idx, |a, b| a.total_cmp(b)).1
}

/// Nearest-rank 95th percentile: idx = ceil(0.95 * n) - 1.
#[cfg(test)]
fn percentile_p95(values: &[f64]) -> f64 {
    p95_in_place(&mut values.to_vec())
}

fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        0.0
    } else {
        values.iter().sum::<f64>() / values.len() as f64
    }
}

fn stats_in_place(values: &mut [f64]) -> StatValues {
    if values.is_empty() {
        return StatValues::default();
    }
    let max = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    StatValues {
        mean: mean(values),
        max,
        p95: p95_in_place(values),
    }
}

/// Refill the reusable scratch buffer with one metric of `samples`.
fn fill<'a>(
    buf: &'a mut Vec<f64>,
    samples: &[Sample],
    f: fn(&Sample) -> f64,
) -> &'a mut [f64] {
    buf.clear();
    buf.extend(samples.iter().map(f));
    buf
}

fn cpu_pct(s: &Sample) -> f64 {
    f64::from(s.cpu_bp) / 100.0
}
fn steal_pct(s: &Sample) -> f64 {
    f64::from(s.steal_bp) / 100.0
}
fn mem_pct(s: &Sample) -> f64 {
    f64::from(s.mem_bp) / 100.0
}
fn swap_pct(s: &Sample) -> f64 {
    f64::from(s.swap_bp) / 100.0
}
fn load1(s: &Sample) -> f64 {
    s.load1_x100 as f64 / 100.0
}
fn tcp_conns(s: &Sample) -> f64 {
    s.tcp_conns as f64
}

#[derive(Default)]
struct Totals {
    rx: u64,
    tx: u64,
    dr: u64,
    dw: u64,
    dt: u64,
}

impl Totals {
    fn of(samples: &[Sample]) -> Self {
        let mut t = Self::default();
        for s in samples {
            t.rx = t.rx.saturating_add(s.rx_bytes);
            t.tx = t.tx.saturating_add(s.tx_bytes);
            t.dr = t.dr.saturating_add(s.disk_read_bytes);
            t.dw = t.dw.saturating_add(s.disk_write_bytes);
            t.dt = t.dt.saturating_add(s.dt_sec.max(1) as u64);
        }
        t
    }

    /// Time-weighted mean (rx bps, tx bps, read B/s, write B/s).
    fn mean_rates(&self) -> Option<(f64, f64, f64, f64)> {
        if self.dt == 0 {
            return None;
        }
        let dt = self.dt as f64;
        Some((
            self.rx as f64 * 8.0 / dt,
            self.tx as f64 * 8.0 / dt,
            self.dr as f64 / dt,
            self.dw as f64 / dt,
        ))
    }
}

/// Samples from the DB are already ordered by ts; only sort if a caller
/// passes unordered data.
fn ensure_sorted(samples: &[Sample]) -> Cow<'_, [Sample]> {
    if samples.windows(2).all(|w| w[0].ts <= w[1].ts) {
        Cow::Borrowed(samples)
    } else {
        let mut v = samples.to_vec();
        v.sort_by_key(|s| s.ts);
        Cow::Owned(v)
    }
}

pub fn summarize(samples: &[Sample], range: TimeRange) -> Summary {
    let expected = range.expected_samples();
    let count = samples.len();
    let completeness_pct = if expected == 0 {
        0.0
    } else {
        (count as f64 / expected as f64 * 100.0).min(100.0)
    };

    if samples.is_empty() {
        return Summary {
            count,
            expected,
            completeness_pct,
            ..Summary::default()
        };
    }

    // One scratch buffer reused for every metric keeps peak memory at
    // n * 8 bytes instead of n * 80.
    let mut buf = Vec::with_capacity(count);
    let mut st = |f| stats_in_place(fill(&mut buf, samples, f));
    let cpu = st(cpu_pct);
    let steal = st(steal_pct);
    let mem = st(mem_pct);
    let swap = st(swap_pct);
    let load1_s = st(load1);
    let tcp = st(tcp_conns);
    let mut rx_stats = st(rx_rate_bps);
    let mut tx_stats = st(tx_rate_bps);
    let mut dr_stats = st(disk_read_bps);
    let mut dw_stats = st(disk_write_bps);

    let t = Totals::of(samples);
    if let Some((rx, tx, dr, dw)) = t.mean_rates() {
        rx_stats.mean = rx;
        tx_stats.mean = tx;
        dr_stats.mean = dr;
        dw_stats.mean = dw;
    }

    let latest = samples.last();
    Summary {
        count,
        expected,
        completeness_pct,
        cpu,
        steal,
        mem,
        swap,
        load1: load1_s,
        tcp_conns: tcp,
        rx_bps: rx_stats,
        tx_bps: tx_stats,
        total_rx_bytes: t.rx,
        total_tx_bytes: t.tx,
        disk_read_bps: dr_stats,
        disk_write_bps: dw_stats,
        total_disk_read_bytes: t.dr,
        total_disk_write_bytes: t.dw,
        latest_load1: latest.map(|s| s.load1_x100 as f64 / 100.0),
        latest_tcp_conns: latest.map(|s| s.tcp_conns),
    }
}

fn local_datetime(ts: i64) -> DateTime<Local> {
    DateTime::from_timestamp(ts, 0)
        .unwrap_or_default()
        .with_timezone(&Local)
}

fn sample_date(ts: i64) -> NaiveDate {
    local_datetime(ts).date_naive()
}

fn local_ts(naive: NaiveDateTime) -> Option<i64> {
    Local
        .from_local_datetime(&naive)
        .earliest()
        .map(|dt| dt.timestamp())
}

/// First instant of `date` in local time, handling zones where midnight is
/// skipped.
fn day_start_ts(date: NaiveDate) -> i64 {
    let naive = date.and_hms_opt(0, 0, 0).unwrap_or_default();
    local_ts(naive)
        .or_else(|| local_ts(naive + chrono::Duration::hours(1)))
        .unwrap_or_else(|| Utc.from_utc_datetime(&naive).timestamp())
}

/// Split ts-ordered samples into per-day index ranges with one timezone
/// conversion per day instead of per sample.
fn day_ranges(samples: &[Sample]) -> Vec<(NaiveDate, Range<usize>)> {
    let mut out: Vec<(NaiveDate, Range<usize>)> = Vec::new();
    let mut i = 0;
    while i < samples.len() {
        let date = sample_date(samples[i].ts);
        let end_ts = date.succ_opt().map(day_start_ts).unwrap_or(i64::MAX);
        let start = i;
        i += 1;
        while i < samples.len() && samples[i].ts < end_ts {
            i += 1;
        }
        match out.last_mut() {
            Some((d, r)) if *d == date => r.end = i,
            _ => out.push((date, start..i)),
        }
    }
    out
}

pub fn daily_breakdown(samples: &[Sample]) -> Vec<DailyRow> {
    let samples = ensure_sorted(samples);
    let mut buf = Vec::new();
    day_ranges(&samples)
        .into_iter()
        .map(|(date, r)| {
            let day = &samples[r];
            let t = Totals::of(day);
            let mut st = |f| stats_in_place(fill(&mut buf, day, f));
            let cpu_s = st(cpu_pct);
            let steal_s = st(steal_pct);
            let mem_s = st(mem_pct);
            let swap_s = st(swap_pct);
            let rx_s = st(rx_rate_bps);
            let tx_s = st(tx_rate_bps);
            let dr_s = st(disk_read_bps);
            let dw_s = st(disk_write_bps);
            let (rx_mean, tx_mean) = match t.mean_rates() {
                Some((rx, tx, _, _)) => (rx, tx),
                None => (rx_s.mean, tx_s.mean),
            };

            DailyRow {
                date,
                samples: day.len(),
                cpu_p95: cpu_s.p95,
                cpu_mean: cpu_s.mean,
                steal_p95: steal_s.p95,
                mem_p95: mem_s.p95,
                mem_mean: mem_s.mean,
                swap_p95: swap_s.p95,
                rx_bps_p95: rx_s.p95,
                rx_bps_mean: rx_mean,
                tx_bps_p95: tx_s.p95,
                tx_bps_mean: tx_mean,
                total_rx_bytes: t.rx,
                total_tx_bytes: t.tx,
                disk_read_bps_p95: dr_s.p95,
                disk_write_bps_p95: dw_s.p95,
                total_disk_read_bytes: t.dr,
                total_disk_write_bytes: t.dw,
            }
        })
        .collect()
}

fn aggregate_point(
    ts: i64,
    samples: &[Sample],
    mode: AggMode,
    buf: &mut Vec<f64>,
) -> ChartPoint {
    let mut agg = |f| {
        let v = fill(buf, samples, f);
        match mode {
            AggMode::P95 => p95_in_place(v),
            AggMode::Mean => mean(v),
        }
    };
    let cpu = agg(cpu_pct);
    let mem = agg(mem_pct);
    let swap = agg(swap_pct);
    let (rx_bps, tx_bps, disk_read_bps, disk_write_bps) =
        match (mode, Totals::of(samples).mean_rates()) {
            (AggMode::Mean, Some(r)) => r,
            _ => (
                agg(rx_rate_bps),
                agg(tx_rate_bps),
                agg(self::disk_read_bps),
                agg(self::disk_write_bps),
            ),
        };

    ChartPoint {
        x: ts as f64,
        cpu,
        mem,
        swap,
        rx_bps,
        tx_bps,
        disk_read_bps,
        disk_write_bps,
    }
}

/// Build chart points from historical samples:
/// - `1h` / `24h`: divide `[start_ts, end_ts]` into `max_buckets` equal buckets.
/// - `7d` / `30d` / `6m`: aggregate by natural day; if day count exceeds
///   `max_buckets`, merge consecutive days into multi-day buckets.
pub fn build_chart_series(
    samples: &[Sample],
    range: TimeRange,
    mode: AggMode,
    start_ts: i64,
    end_ts: i64,
    max_buckets: usize,
) -> Vec<ChartPoint> {
    if samples.is_empty() {
        return Vec::new();
    }
    let samples = ensure_sorted(samples);
    let max_buckets = max_buckets.max(1);
    let mut buf = Vec::new();

    if range.is_daily_chart() {
        let days = day_ranges(&samples);
        let group_size = days.len().div_ceil(max_buckets).max(1);
        return days
            .chunks(group_size)
            .map(|chunk| {
                let r = chunk[0].1.start..chunk[chunk.len() - 1].1.end;
                let ts = date_to_noon_ts(chunk[chunk.len() / 2].0);
                aggregate_point(ts, &samples[r], mode, &mut buf)
            })
            .collect();
    }

    let span = (end_ts - start_ts).max(1);
    let bucket_count = max_buckets.min(span as usize).max(1);
    let bucket_of = |ts: i64| {
        let rel = (ts - start_ts).clamp(0, span);
        (((rel as u128 * bucket_count as u128) / span as u128) as usize)
            .min(bucket_count - 1)
    };

    // Ordered samples map to non-decreasing buckets: aggregate each run.
    let mut points = Vec::new();
    let mut start = 0;
    while start < samples.len() {
        let idx = bucket_of(samples[start].ts);
        let mut end = start + 1;
        while end < samples.len() && bucket_of(samples[end].ts) == idx {
            end += 1;
        }
        let center = start_ts
            + (((idx as f64 + 0.5) / bucket_count as f64) * span as f64).round()
                as i64;
        points.push(aggregate_point(
            center,
            &samples[start..end],
            mode,
            &mut buf,
        ));
        start = end;
    }
    points
}

fn date_to_noon_ts(date: NaiveDate) -> i64 {
    let naive = date.and_hms_opt(12, 0, 0).unwrap_or_default();
    local_ts(naive).unwrap_or_else(|| Utc.from_utc_datetime(&naive).timestamp())
}

const BIT_RATE_UNITS: [(f64, &str); 4] = [
    (1_000_000_000.0, "Gbps"),
    (1_000_000.0, "Mbps"),
    (1_000.0, "Kbps"),
    (1.0, "bps"),
];

const BYTE_RATE_UNITS: [(f64, &str); 4] = [
    (1024.0 * 1024.0 * 1024.0, "GiB/s"),
    (1024.0 * 1024.0, "MiB/s"),
    (1024.0, "KiB/s"),
    (1.0, "B/s"),
];

const BYTE_UNITS: [(f64, &str); 5] = [
    (1024.0 * 1024.0 * 1024.0 * 1024.0, "TiB"),
    (1024.0 * 1024.0 * 1024.0, "GiB"),
    (1024.0 * 1024.0, "MiB"),
    (1024.0, "KiB"),
    (1.0, "B"),
];

fn pick_unit_scale(
    val: f64,
    units: &[(f64, &'static str)],
) -> (f64, &'static str) {
    for &(scale, unit) in units {
        if val >= scale {
            return (scale, unit);
        }
    }
    units[units.len() - 1]
}

fn format_scaled(val: f64, units: &[(f64, &'static str)]) -> String {
    let v = val.max(0.0);
    let (scale, unit) = pick_unit_scale(v, units);
    let scaled = v / scale;
    if scale >= units[0].0 {
        format!("{scaled:.2} {unit}")
    } else if scale > 1.0 {
        format!("{scaled:.1} {unit}")
    } else {
        format!("{scaled:.0} {unit}")
    }
}

pub fn format_rate_bps(bps: f64) -> String {
    format_scaled(bps, &BIT_RATE_UNITS)
}

pub fn rate_unit_scale(max_bps: f64) -> (f64, &'static str) {
    pick_unit_scale(max_bps, &BIT_RATE_UNITS)
}

pub fn format_bytes_rate(bytes_per_sec: f64) -> String {
    format_scaled(bytes_per_sec, &BYTE_RATE_UNITS)
}

pub fn bytes_rate_unit_scale(max_bps: f64) -> (f64, &'static str) {
    pick_unit_scale(max_bps, &BYTE_RATE_UNITS)
}

pub fn format_bytes_iec(bytes: u64) -> String {
    format_scaled(bytes as f64, &BYTE_UNITS)
}

pub fn format_mem_total(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = MIB * 1024.0;

    let b = bytes as f64;
    if b >= 10.0 * GIB {
        format!("{:.0} GiB", b / GIB)
    } else if b >= GIB {
        format!("{:.1} GiB", b / GIB)
    } else {
        format!("{:.0} MiB", b / MIB)
    }
}

pub fn format_uptime(secs: f64) -> String {
    let total = secs.max(0.0) as u64;
    let days = total / 86_400;
    let hours = (total % 86_400) / 3_600;
    let mins = (total % 3_600) / 60;
    if days > 0 {
        format!("{days}d {hours}h {mins}m")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else {
        format!("{mins}m {}s", total % 60)
    }
}

pub fn format_axis_ts(ts: i64, range: TimeRange) -> String {
    let fmt = if range.is_daily_chart() {
        "%b %d"
    } else {
        "%H:%M"
    };
    local_datetime(ts).format(fmt).to_string()
}

pub fn format_live_ts(ts: i64) -> String {
    local_datetime(ts).format("%H:%M:%S").to_string()
}

pub fn format_window_span(
    start_ts: i64,
    end_ts: i64,
    range: TimeRange,
) -> String {
    let s = local_datetime(start_ts);
    let e = local_datetime(end_ts);
    if range.is_daily_chart() {
        if s.year() == e.year() {
            format!("{}–{}", s.format("%b %d"), e.format("%b %d"))
        } else {
            format!("{}–{}", s.format("%Y %b %d"), e.format("%Y %b %d"))
        }
    } else if s.date_naive() == e.date_naive() {
        format!("{}–{}", s.format("%b %d %H:%M"), e.format("%H:%M"))
    } else {
        format!("{}–{}", s.format("%b %d %H:%M"), e.format("%b %d %H:%M"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(ts: i64, dt_sec: i64, cpu_bp: u16, rx: u64, tx: u64) -> Sample {
        Sample {
            ts,
            dt_sec,
            cpu_bp,
            steal_bp: 100,
            mem_bp: 3000,
            swap_bp: 200,
            load1_x100: 50,
            tcp_conns: 10,
            rx_bytes: rx,
            tx_bytes: tx,
            disk_read_bytes: rx / 2,
            disk_write_bytes: tx / 2,
        }
    }

    #[test]
    fn test_percentile_p95_boundaries() {
        assert_eq!(percentile_p95(&[]), 0.0);
        assert_eq!(percentile_p95(&[42.0]), 42.0);

        // 1..=100 -> ceil(95) - 1 = 94 -> value 95.0
        let vals: Vec<f64> = (1..=100).map(|v| v as f64).collect();
        assert_eq!(percentile_p95(&vals), 95.0);

        // Unsorted 20 items -> ceil(19) - 1 = 18 -> 19th smallest
        let mut v20: Vec<f64> = (1..=20).map(|v| v as f64).collect();
        v20.reverse();
        assert_eq!(percentile_p95(&v20), 19.0);
    }

    #[test]
    fn test_summarize_totals_and_rates() {
        let samples = vec![
            mk(1_700_000_000, 60, 1000, 600_000, 300_000),
            mk(1_700_000_060, 60, 3000, 1_200_000, 600_000),
            mk(1_700_000_090, 30, 5000, 300_000, 150_000),
        ];
        let s = summarize(&samples, TimeRange::H1);
        assert_eq!(s.count, 3);
        assert_eq!(s.expected, 60);
        assert!((s.completeness_pct - 5.0).abs() < 1e-6);
        assert_eq!(s.cpu.p95, 50.0);
        assert_eq!(s.cpu.mean, 30.0);
        assert_eq!(s.cpu.max, 50.0);
        assert_eq!(s.total_rx_bytes, 2_100_000);
        assert_eq!(s.total_tx_bytes, 1_050_000);
        // Time-weighted mean RX: 2_100_000 * 8 / 150 = 112_000 bps
        assert!((s.rx_bps.mean - 112_000.0).abs() < 1e-6);
        assert_eq!(s.latest_load1, Some(0.5));
        assert_eq!(s.latest_tcp_conns, Some(10));
    }

    #[test]
    fn test_daily_breakdown_and_multi_day_merge() {
        // 10 consecutive local days
        let base_day = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
        let base_ts = day_start_ts(base_day);
        let mut samples = Vec::new();
        for d in 0..10_i64 {
            let day = base_day + chrono::Duration::days(d);
            let day_start = day_start_ts(day);
            samples.push(mk(
                day_start + 3600,
                60,
                (d as u16 + 1) * 500,
                100,
                50,
            ));
            samples.push(mk(
                day_start + 7200,
                60,
                (d as u16 + 1) * 600,
                200,
                80,
            ));
        }

        let rows = daily_breakdown(&samples);
        assert_eq!(rows.len(), 10);
        assert_eq!(rows[0].samples, 2);
        assert_eq!(rows[0].total_rx_bytes, 300);
        assert_eq!(rows[0].cpu_p95, 6.0);

        let mut reversed = samples.clone();
        reversed.reverse();
        assert_eq!(daily_breakdown(&reversed), rows);

        // With max_buckets = 4, 10 days should merge into ceil(10/3) = 4 buckets
        let pts = build_chart_series(
            &samples,
            TimeRange::D30,
            AggMode::P95,
            base_ts,
            base_ts + 10 * 86_400,
            4,
        );
        assert_eq!(pts.len(), 4);
    }

    #[test]
    fn test_hourly_bucketing() {
        let start = 1_700_000_000_i64;
        let samples = vec![
            mk(start + 60, 60, 1000, 1000, 500),
            mk(start + 120, 60, 4000, 2000, 1000),
            mk(start + 3500, 60, 2500, 1500, 750),
        ];
        let pts = build_chart_series(
            &samples,
            TimeRange::H1,
            AggMode::P95,
            start,
            start + 3600,
            6,
        );
        // First bucket has 2 samples (P95 = 40.0), last bucket has 1 (25.0)
        assert_eq!(pts.len(), 2);
        assert_eq!(pts[0].cpu, 40.0);
        assert_eq!(pts[1].cpu, 25.0);
    }

    #[test]
    fn test_formatters() {
        assert_eq!(format_rate_bps(500.0), "500 bps");
        assert_eq!(format_rate_bps(12_500.0), "12.5 Kbps");
        assert_eq!(format_rate_bps(14_200_000.0), "14.2 Mbps");
        assert_eq!(format_rate_bps(1_500_000_000.0), "1.50 Gbps");

        assert_eq!(format_bytes_iec(512), "512 B");
        assert_eq!(format_bytes_iec(2048), "2.0 KiB");
        assert_eq!(format_bytes_iec(65_713_000_000), "61.2 GiB");
        assert_eq!(format_bytes_iec(1024_u64.pow(4)), "1.00 TiB");
        assert_eq!(format_mem_total(966 * 1024 * 1024), "966 MiB");
        assert_eq!(format_mem_total(2 * 1024 * 1024 * 1024), "2.0 GiB");
        assert_eq!(format_mem_total(16 * 1024 * 1024 * 1024), "16 GiB");

        assert_eq!(format_uptime(90_061.0), "1d 1h 1m");
        assert_eq!(format_uptime(3_660.0), "1h 1m");
        assert_eq!(format_uptime(125.0), "2m 5s");
        let ts = Local
            .with_ymd_and_hms(2024, 1, 1, 0, 1, 5)
            .earliest()
            .unwrap()
            .timestamp();
        assert_eq!(format_live_ts(ts), "00:01:05");

        let t1 = Local
            .with_ymd_and_hms(2024, 6, 15, 8, 30, 0)
            .earliest()
            .unwrap()
            .timestamp();
        let t2 = Local
            .with_ymd_and_hms(2024, 6, 15, 9, 30, 0)
            .earliest()
            .unwrap()
            .timestamp();
        assert_eq!(
            format_window_span(t1, t2, TimeRange::H1),
            "Jun 15 08:30–09:30"
        );

        let t3 = Local
            .with_ymd_and_hms(2024, 6, 16, 9, 30, 0)
            .earliest()
            .unwrap()
            .timestamp();
        assert_eq!(
            format_window_span(t2, t3, TimeRange::H24),
            "Jun 15 09:30–Jun 16 09:30"
        );

        let d1 = Local
            .with_ymd_and_hms(2024, 6, 1, 12, 0, 0)
            .earliest()
            .unwrap()
            .timestamp();
        let d2 = Local
            .with_ymd_and_hms(2024, 6, 8, 12, 0, 0)
            .earliest()
            .unwrap()
            .timestamp();
        assert_eq!(format_window_span(d1, d2, TimeRange::D7), "Jun 01–Jun 08");

        let y1 = Local
            .with_ymd_and_hms(2024, 12, 29, 12, 0, 0)
            .earliest()
            .unwrap()
            .timestamp();
        let y2 = Local
            .with_ymd_and_hms(2025, 1, 5, 12, 0, 0)
            .earliest()
            .unwrap()
            .timestamp();
        assert_eq!(
            format_window_span(y1, y2, TimeRange::D7),
            "2024 Dec 29–2025 Jan 05"
        );
    }
}
