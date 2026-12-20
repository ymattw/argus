use std::collections::BTreeMap;
use std::fmt;

use chrono::{DateTime, Local, NaiveDate, TimeZone, Utc};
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
    #[value(name = "1y")]
    Y1,
}

impl TimeRange {
    pub fn label(self) -> &'static str {
        match self {
            Self::H1 => "1h",
            Self::H24 => "24h",
            Self::D7 => "7d",
            Self::D30 => "30d",
            Self::Y1 => "1y",
        }
    }

    pub fn duration_secs(self) -> i64 {
        match self {
            Self::H1 => 3_600,
            Self::H24 => 86_400,
            Self::D7 => 7 * 86_400,
            Self::D30 => 30 * 86_400,
            Self::Y1 => 365 * 86_400,
        }
    }

    pub fn expected_samples(self) -> usize {
        (self.duration_secs() / 60) as usize
    }

    pub fn is_daily_chart(self) -> bool {
        matches!(self, Self::D7 | Self::D30 | Self::Y1)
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
    pub ts: i64,
    pub cpu: f64,
    pub mem: f64,
    pub swap: f64,
    pub rx_bps: f64,
    pub tx_bps: f64,
    pub disk_read_bps: f64,
    pub disk_write_bps: f64,
}

pub fn rx_rate_bps(s: &Sample) -> f64 {
    s.rx_bytes as f64 * 8.0 / s.dt_sec.max(1) as f64
}

pub fn tx_rate_bps(s: &Sample) -> f64 {
    s.tx_bytes as f64 * 8.0 / s.dt_sec.max(1) as f64
}

pub fn disk_read_bps(s: &Sample) -> f64 {
    s.disk_read_bytes as f64 / s.dt_sec.max(1) as f64
}

pub fn disk_write_bps(s: &Sample) -> f64 {
    s.disk_write_bytes as f64 / s.dt_sec.max(1) as f64
}

/// Nearest-rank 95th percentile: idx = ceil(0.95 * n) - 1.
pub fn percentile_p95(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let n = sorted.len();
    let idx = ((0.95 * n as f64).ceil() as usize)
        .saturating_sub(1)
        .min(n - 1);
    sorted[idx]
}

pub fn compute_stats(values: &[f64]) -> StatValues {
    if values.is_empty() {
        return StatValues::default();
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let n = sorted.len();
    let idx = ((0.95 * n as f64).ceil() as usize)
        .saturating_sub(1)
        .min(n - 1);
    let sum: f64 = sorted.iter().sum();
    StatValues {
        p95: sorted[idx],
        mean: sum / n as f64,
        max: sorted[n - 1],
    }
}

fn aggregate_slice(values: &[f64], mode: AggMode) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    match mode {
        AggMode::P95 => percentile_p95(values),
        AggMode::Mean => values.iter().sum::<f64>() / values.len() as f64,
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

    let mut cpu = Vec::with_capacity(count);
    let mut steal = Vec::with_capacity(count);
    let mut mem = Vec::with_capacity(count);
    let mut swap = Vec::with_capacity(count);
    let mut load1 = Vec::with_capacity(count);
    let mut tcp = Vec::with_capacity(count);
    let mut rx_rates = Vec::with_capacity(count);
    let mut tx_rates = Vec::with_capacity(count);
    let mut dr_rates = Vec::with_capacity(count);
    let mut dw_rates = Vec::with_capacity(count);
    let mut total_rx: u64 = 0;
    let mut total_tx: u64 = 0;
    let mut total_dr: u64 = 0;
    let mut total_dw: u64 = 0;
    let mut total_dt: u64 = 0;

    for s in samples {
        cpu.push(f64::from(s.cpu_bp) / 100.0);
        steal.push(f64::from(s.steal_bp) / 100.0);
        mem.push(f64::from(s.mem_bp) / 100.0);
        swap.push(f64::from(s.swap_bp) / 100.0);
        load1.push(s.load1_x100 as f64 / 100.0);
        tcp.push(s.tcp_conns as f64);
        rx_rates.push(rx_rate_bps(s));
        tx_rates.push(tx_rate_bps(s));
        dr_rates.push(disk_read_bps(s));
        dw_rates.push(disk_write_bps(s));
        total_rx = total_rx.saturating_add(s.rx_bytes);
        total_tx = total_tx.saturating_add(s.tx_bytes);
        total_dr = total_dr.saturating_add(s.disk_read_bytes);
        total_dw = total_dw.saturating_add(s.disk_write_bytes);
        total_dt = total_dt.saturating_add(s.dt_sec.max(1) as u64);
    }

    let mut rx_stats = compute_stats(&rx_rates);
    let mut tx_stats = compute_stats(&tx_rates);
    let mut dr_stats = compute_stats(&dr_rates);
    let mut dw_stats = compute_stats(&dw_rates);
    if total_dt > 0 {
        rx_stats.mean = total_rx as f64 * 8.0 / total_dt as f64;
        tx_stats.mean = total_tx as f64 * 8.0 / total_dt as f64;
        dr_stats.mean = total_dr as f64 / total_dt as f64;
        dw_stats.mean = total_dw as f64 / total_dt as f64;
    }

    let latest = samples.last();
    Summary {
        count,
        expected,
        completeness_pct,
        cpu: compute_stats(&cpu),
        steal: compute_stats(&steal),
        mem: compute_stats(&mem),
        swap: compute_stats(&swap),
        load1: compute_stats(&load1),
        tcp_conns: compute_stats(&tcp),
        rx_bps: rx_stats,
        tx_bps: tx_stats,
        total_rx_bytes: total_rx,
        total_tx_bytes: total_tx,
        disk_read_bps: dr_stats,
        disk_write_bps: dw_stats,
        total_disk_read_bytes: total_dr,
        total_disk_write_bytes: total_dw,
        latest_load1: latest.map(|s| s.load1_x100 as f64 / 100.0),
        latest_tcp_conns: latest.map(|s| s.tcp_conns),
    }
}

pub fn sample_date(ts: i64, use_utc: bool) -> NaiveDate {
    let dt_utc = DateTime::from_timestamp(ts, 0).unwrap_or_default();
    if use_utc {
        dt_utc.date_naive()
    } else {
        dt_utc.with_timezone(&Local).date_naive()
    }
}

pub fn daily_breakdown(samples: &[Sample], use_utc: bool) -> Vec<DailyRow> {
    let mut groups: BTreeMap<NaiveDate, Vec<&Sample>> = BTreeMap::new();
    for s in samples {
        let day = sample_date(s.ts, use_utc);
        groups.entry(day).or_default().push(s);
    }

    groups
        .into_iter()
        .map(|(date, day_samples)| {
            let n = day_samples.len();
            let mut cpu = Vec::with_capacity(n);
            let mut steal = Vec::with_capacity(n);
            let mut mem = Vec::with_capacity(n);
            let mut swap = Vec::with_capacity(n);
            let mut rx_rates = Vec::with_capacity(n);
            let mut tx_rates = Vec::with_capacity(n);
            let mut dr_rates = Vec::with_capacity(n);
            let mut dw_rates = Vec::with_capacity(n);
            let mut total_rx: u64 = 0;
            let mut total_tx: u64 = 0;
            let mut total_dr: u64 = 0;
            let mut total_dw: u64 = 0;
            let mut total_dt: u64 = 0;

            for s in day_samples {
                cpu.push(f64::from(s.cpu_bp) / 100.0);
                steal.push(f64::from(s.steal_bp) / 100.0);
                mem.push(f64::from(s.mem_bp) / 100.0);
                swap.push(f64::from(s.swap_bp) / 100.0);
                rx_rates.push(rx_rate_bps(s));
                tx_rates.push(tx_rate_bps(s));
                dr_rates.push(disk_read_bps(s));
                dw_rates.push(disk_write_bps(s));
                total_rx = total_rx.saturating_add(s.rx_bytes);
                total_tx = total_tx.saturating_add(s.tx_bytes);
                total_dr = total_dr.saturating_add(s.disk_read_bytes);
                total_dw = total_dw.saturating_add(s.disk_write_bytes);
                total_dt = total_dt.saturating_add(s.dt_sec.max(1) as u64);
            }

            let cpu_s = compute_stats(&cpu);
            let mem_s = compute_stats(&mem);
            let rx_s = compute_stats(&rx_rates);
            let tx_s = compute_stats(&tx_rates);
            let rx_mean = if total_dt > 0 {
                total_rx as f64 * 8.0 / total_dt as f64
            } else {
                rx_s.mean
            };
            let tx_mean = if total_dt > 0 {
                total_tx as f64 * 8.0 / total_dt as f64
            } else {
                tx_s.mean
            };

            DailyRow {
                date,
                samples: n,
                cpu_p95: cpu_s.p95,
                cpu_mean: cpu_s.mean,
                steal_p95: percentile_p95(&steal),
                mem_p95: mem_s.p95,
                mem_mean: mem_s.mean,
                swap_p95: percentile_p95(&swap),
                rx_bps_p95: rx_s.p95,
                rx_bps_mean: rx_mean,
                tx_bps_p95: tx_s.p95,
                tx_bps_mean: tx_mean,
                total_rx_bytes: total_rx,
                total_tx_bytes: total_tx,
                disk_read_bps_p95: percentile_p95(&dr_rates),
                disk_write_bps_p95: percentile_p95(&dw_rates),
                total_disk_read_bytes: total_dr,
                total_disk_write_bytes: total_dw,
            }
        })
        .collect()
}

fn aggregate_point(ts: i64, samples: &[&Sample], mode: AggMode) -> ChartPoint {
    let n = samples.len();
    let mut cpu = Vec::with_capacity(n);
    let mut mem = Vec::with_capacity(n);
    let mut swap = Vec::with_capacity(n);
    let mut rx_rates = Vec::with_capacity(n);
    let mut tx_rates = Vec::with_capacity(n);
    let mut dr_rates = Vec::with_capacity(n);
    let mut dw_rates = Vec::with_capacity(n);
    let mut total_rx: u64 = 0;
    let mut total_tx: u64 = 0;
    let mut total_dr: u64 = 0;
    let mut total_dw: u64 = 0;
    let mut total_dt: u64 = 0;

    for s in samples {
        cpu.push(f64::from(s.cpu_bp) / 100.0);
        mem.push(f64::from(s.mem_bp) / 100.0);
        swap.push(f64::from(s.swap_bp) / 100.0);
        rx_rates.push(rx_rate_bps(s));
        tx_rates.push(tx_rate_bps(s));
        dr_rates.push(disk_read_bps(s));
        dw_rates.push(disk_write_bps(s));
        total_rx = total_rx.saturating_add(s.rx_bytes);
        total_tx = total_tx.saturating_add(s.tx_bytes);
        total_dr = total_dr.saturating_add(s.disk_read_bytes);
        total_dw = total_dw.saturating_add(s.disk_write_bytes);
        total_dt = total_dt.saturating_add(s.dt_sec.max(1) as u64);
    }

    let (rx_bps, tx_bps, disk_read_bps, disk_write_bps) = match mode {
        AggMode::P95 => (
            percentile_p95(&rx_rates),
            percentile_p95(&tx_rates),
            percentile_p95(&dr_rates),
            percentile_p95(&dw_rates),
        ),
        AggMode::Mean if total_dt > 0 => (
            total_rx as f64 * 8.0 / total_dt as f64,
            total_tx as f64 * 8.0 / total_dt as f64,
            total_dr as f64 / total_dt as f64,
            total_dw as f64 / total_dt as f64,
        ),
        AggMode::Mean => (
            aggregate_slice(&rx_rates, mode),
            aggregate_slice(&tx_rates, mode),
            aggregate_slice(&dr_rates, mode),
            aggregate_slice(&dw_rates, mode),
        ),
    };

    ChartPoint {
        x: ts as f64,
        ts,
        cpu: aggregate_slice(&cpu, mode),
        mem: aggregate_slice(&mem, mode),
        swap: aggregate_slice(&swap, mode),
        rx_bps,
        tx_bps,
        disk_read_bps,
        disk_write_bps,
    }
}

/// Build chart points from historical samples:
/// - `1h` / `24h`: divide `[start_ts, end_ts]` into `max_buckets` equal buckets.
/// - `7d` / `30d` / `1y`: aggregate by natural day; if day count exceeds
///   `max_buckets`, merge consecutive days into multi-day buckets.
pub fn build_chart_series(
    samples: &[Sample],
    range: TimeRange,
    mode: AggMode,
    start_ts: i64,
    end_ts: i64,
    max_buckets: usize,
    use_utc: bool,
) -> Vec<ChartPoint> {
    if samples.is_empty() {
        return Vec::new();
    }
    let max_buckets = max_buckets.max(1);

    if range.is_daily_chart() {
        let mut by_day: BTreeMap<NaiveDate, Vec<&Sample>> = BTreeMap::new();
        for s in samples {
            by_day
                .entry(sample_date(s.ts, use_utc))
                .or_default()
                .push(s);
        }
        let days: Vec<(NaiveDate, Vec<&Sample>)> = by_day.into_iter().collect();
        let group_size = days.len().div_ceil(max_buckets).max(1);
        let mut points = Vec::with_capacity(days.len().div_ceil(group_size));

        for chunk in days.chunks(group_size) {
            let mut merged: Vec<&Sample> = Vec::new();
            for (_, day_samples) in chunk {
                merged.extend_from_slice(day_samples);
            }
            if merged.is_empty() {
                continue;
            }
            let mid_day = chunk[chunk.len() / 2].0;
            let ts = date_to_noon_ts(mid_day, use_utc);
            points.push(aggregate_point(ts, &merged, mode));
        }
        return points;
    }

    let span = (end_ts - start_ts).max(1);
    let bucket_count = max_buckets.min(span as usize).max(1);
    let mut buckets: Vec<Vec<&Sample>> = vec![Vec::new(); bucket_count];

    for s in samples {
        let rel = (s.ts - start_ts).clamp(0, span);
        let mut idx =
            ((rel as u128 * bucket_count as u128) / span as u128) as usize;
        if idx >= bucket_count {
            idx = bucket_count - 1;
        }
        buckets[idx].push(s);
    }

    let mut points = Vec::new();
    for (i, bucket) in buckets.into_iter().enumerate() {
        if bucket.is_empty() {
            continue;
        }
        let bucket_center = start_ts
            + (((i as f64 + 0.5) / bucket_count as f64) * span as f64).round()
                as i64;
        points.push(aggregate_point(bucket_center, &bucket, mode));
    }
    points
}

fn date_to_noon_ts(date: NaiveDate, use_utc: bool) -> i64 {
    let naive = date.and_hms_opt(12, 0, 0).unwrap_or_default();
    if use_utc {
        Utc.from_utc_datetime(&naive).timestamp()
    } else {
        Local
            .from_local_datetime(&naive)
            .earliest()
            .map(|dt| dt.timestamp())
            .unwrap_or_else(|| Utc.from_utc_datetime(&naive).timestamp())
    }
}

pub fn format_rate_bps(bps: f64) -> String {
    let v = bps.max(0.0);
    if v >= 1_000_000_000.0 {
        format!("{:.2} Gbps", v / 1_000_000_000.0)
    } else if v >= 1_000_000.0 {
        format!("{:.1} Mbps", v / 1_000_000.0)
    } else if v >= 1_000.0 {
        format!("{:.1} Kbps", v / 1_000.0)
    } else {
        format!("{:.0} bps", v)
    }
}

pub fn rate_unit_scale(max_bps: f64) -> (f64, &'static str) {
    if max_bps >= 1_000_000_000.0 {
        (1_000_000_000.0, "Gbps")
    } else if max_bps >= 1_000_000.0 {
        (1_000_000.0, "Mbps")
    } else if max_bps >= 1_000.0 {
        (1_000.0, "Kbps")
    } else {
        (1.0, "bps")
    }
}

pub fn format_bytes_rate(bytes_per_sec: f64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;

    let v = bytes_per_sec.max(0.0);
    if v >= GIB {
        format!("{:.2} GiB/s", v / GIB)
    } else if v >= MIB {
        format!("{:.1} MiB/s", v / MIB)
    } else if v >= KIB {
        format!("{:.1} KiB/s", v / KIB)
    } else {
        format!("{:.0} B/s", v)
    }
}

pub fn bytes_rate_unit_scale(max_bps: f64) -> (f64, &'static str) {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;

    if max_bps >= GIB {
        (GIB, "GiB/s")
    } else if max_bps >= MIB {
        (MIB, "MiB/s")
    } else if max_bps >= KIB {
        (KIB, "KiB/s")
    } else {
        (1.0, "B/s")
    }
}

pub fn format_bytes_iec(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;

    let b = bytes as f64;
    if b >= TIB {
        format!("{:.2} TiB", b / TIB)
    } else if b >= GIB {
        format!("{:.1} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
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

pub fn format_axis_ts(ts: i64, range: TimeRange, use_utc: bool) -> String {
    let dt_utc = DateTime::from_timestamp(ts, 0).unwrap_or_default();
    let fmt = if range.is_daily_chart() {
        "%b %d"
    } else {
        "%H:%M"
    };
    if use_utc {
        dt_utc.format(fmt).to_string()
    } else {
        dt_utc.with_timezone(&Local).format(fmt).to_string()
    }
}

pub fn format_live_ts(ts: i64, use_utc: bool) -> String {
    let dt_utc = DateTime::from_timestamp(ts, 0).unwrap_or_default();
    if use_utc {
        dt_utc.format("%H:%M:%S").to_string()
    } else {
        dt_utc.with_timezone(&Local).format("%H:%M:%S").to_string()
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
        // 10 days of samples in UTC
        let base_ts = 1_704_067_200_i64; // 2024-01-01 00:00:00 UTC
        let mut samples = Vec::new();
        for d in 0..10_i64 {
            let day_start = base_ts + d * 86_400;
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

        let rows = daily_breakdown(&samples, true);
        assert_eq!(rows.len(), 10);
        assert_eq!(rows[0].samples, 2);
        assert_eq!(rows[0].total_rx_bytes, 300);
        assert_eq!(rows[0].cpu_p95, 6.0);

        // With max_buckets = 4, 10 days should merge into ceil(10/3) = 4 buckets
        let pts = build_chart_series(
            &samples,
            TimeRange::D30,
            AggMode::P95,
            base_ts,
            base_ts + 10 * 86_400,
            4,
            true,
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
            true,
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
        assert_eq!(format_mem_total(966 * 1024 * 1024), "966 MiB");
        assert_eq!(format_mem_total(2 * 1024 * 1024 * 1024), "2.0 GiB");
        assert_eq!(format_mem_total(16 * 1024 * 1024 * 1024), "16 GiB");

        assert_eq!(format_uptime(90_061.0), "1d 1h 1m");
        assert_eq!(format_uptime(3_660.0), "1h 1m");
        assert_eq!(format_uptime(125.0), "2m 5s");
        assert_eq!(format_live_ts(1_704_067_265, true), "00:01:05");
    }
}
