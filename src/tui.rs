use std::collections::VecDeque;
use std::io::{self, BufWriter, Stdout};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::Utc;
use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::style::Print;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, Clear, ClearType, EnterAlternateScreen,
    LeaveAlternateScreen,
};
use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::Marker;
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Axis, Block, Borders, Chart, Dataset, GraphType, Paragraph,
};
use ratatui::{Frame, Terminal};

use crate::db::{Database, Sample};
use crate::sampler::{
    detect_default_iface, read_cpu_cores, read_hostname, read_live_extras,
    read_mem_totals_bytes, CpuTimes, DiskCounters, InstantMetrics, LiveExtras,
    NetCounters, ProcReader, PsiAvg10, RawSnapshot,
};
use crate::stats::{
    build_chart_series, bytes_rate_unit_scale, format_axis_ts,
    format_bytes_iec, format_bytes_rate, format_live_ts, format_mem_total,
    format_rate_bps, format_uptime, format_window_span, rate_unit_scale,
    summarize, AggMode, ChartPoint, Summary, TimeRange,
};

const LIVE_MIN_WINDOW_SECS: usize = 60;
const LIVE_MAX_WINDOW_SECS: usize = 900;
const LIVE_MAX_RETENTION_SECS: usize = 3_600;
const LIVE_POLL_INTERVAL: Duration = Duration::from_secs(1);
const LIVE_EXTRAS_INTERVAL: Duration = Duration::from_secs(10);
/// Only this many per-core series are charted, so only parse this many.
const MAX_CHART_CORES: usize = 8;

type ChartKey = (AggMode, usize);

/// Scale the visible Live window to terminal width (~2s per chart column,
/// matching Braille's 2 horizontal dots per cell), rounded to whole minutes
/// within `[60s, 900s]`.
fn live_window_secs(term_width: u16) -> usize {
    let plot_cols = usize::from(term_width.saturating_sub(12));
    let raw_secs = plot_cols.saturating_mul(2);
    let mins = raw_secs.saturating_add(30) / 60;
    (mins * 60).clamp(LIVE_MIN_WINDOW_SECS, LIVE_MAX_WINDOW_SECS)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChartMetric {
    Cpu,
    Mem,
    Disk,
    Net,
}

impl ChartMetric {
    fn next(self) -> Self {
        match self {
            Self::Cpu => Self::Mem,
            Self::Mem => Self::Disk,
            Self::Disk => Self::Net,
            Self::Net => Self::Cpu,
        }
    }

    fn prev(self) -> Self {
        match self {
            Self::Cpu => Self::Net,
            Self::Mem => Self::Cpu,
            Self::Disk => Self::Mem,
            Self::Net => Self::Disk,
        }
    }
}

#[derive(Debug, Clone)]
struct LivePoint {
    pt: ChartPoint,
    per_core_cpu: Vec<f64>,
    steal: f64,
    load1: f64,
    tcp_conns: i64,
}

struct App {
    db_path: PathBuf,
    host: String,
    cpu_cores: Option<usize>,
    mem_total_bytes: Option<u64>,
    swap_total_bytes: Option<u64>,
    iface: String,
    range: TimeRange,
    metric: ChartMetric,
    agg_mode: AggMode,
    live_mode: bool,

    samples: Vec<Sample>,
    summary: Summary,
    history_offset: usize,
    history_anchor_ts: i64,
    oldest_sample_ts: Option<i64>,
    window_start_ts: i64,
    window_end_ts: i64,

    live_points: VecDeque<LivePoint>,
    live_window: usize,
    live_offset: usize,
    live_anchor_ts: f64,
    live_prev: Option<(RawSnapshot, Instant)>,
    live_extras: LiveExtras,
    last_extras_tick: Instant,

    reader: Option<ProcReader>,
    chart_cache: Option<(ChartKey, Vec<ChartPoint>)>,

    fatal_error: Option<String>,
    needs_clear: bool,
    should_quit: bool,
}

impl App {
    fn new(db_path: PathBuf) -> Self {
        let range = TimeRange::D7;
        let host = read_hostname();
        let cpu_cores = read_cpu_cores();
        let (mem_total_bytes, swap_total_bytes) = match read_mem_totals_bytes()
        {
            Some((m, s)) => (Some(m), Some(s)),
            None => (None, None),
        };
        let iface_res = detect_default_iface();
        let iface = iface_res
            .as_ref()
            .cloned()
            .unwrap_or_else(|_| "unknown".to_string());
        let now_ts = Utc::now().timestamp();
        let mut app = Self {
            db_path,
            host,
            cpu_cores,
            mem_total_bytes,
            swap_total_bytes,
            iface,
            range,
            metric: ChartMetric::Cpu,
            agg_mode: AggMode::P95,
            live_mode: false,
            samples: Vec::new(),
            summary: Summary::default(),
            history_offset: 0,
            history_anchor_ts: now_ts,
            oldest_sample_ts: None,
            window_start_ts: now_ts - range.duration_secs(),
            window_end_ts: now_ts,
            live_points: VecDeque::new(),
            live_window: LIVE_MIN_WINDOW_SECS,
            live_offset: 0,
            live_anchor_ts: 0.0,
            live_prev: None,
            live_extras: LiveExtras::default(),
            last_extras_tick: Instant::now(),
            reader: None,
            chart_cache: None,
            fatal_error: None,
            needs_clear: false,
            should_quit: false,
        };
        if let Err(e) = iface_res {
            app.fail(format!(
                "{e}\nFix: check default network route in /proc/net/route"
            ));
        } else {
            app.enter_live();
        }
        app
    }

    fn fail(&mut self, err: String) {
        self.fatal_error = Some(err);
        self.should_quit = true;
    }

    fn can_step_history_back(&self) -> bool {
        self.oldest_sample_ts
            .is_some_and(|oldest| oldest < self.window_start_ts)
    }

    fn reload_history(&mut self) {
        if self.history_offset == 0 {
            self.history_anchor_ts = Utc::now().timestamp();
        }
        let span = self.range.duration_secs();
        let shift = span.saturating_mul(self.history_offset as i64);
        self.window_end_ts = self.history_anchor_ts.saturating_sub(shift);
        self.window_start_ts = self.window_end_ts.saturating_sub(span);
        self.live_extras = read_live_extras();
        self.last_extras_tick = Instant::now();
        self.chart_cache = None;

        let res = Database::open_ro(&self.db_path).and_then(|db| {
            let oldest = db.first_sample_ts()?;
            let rows =
                db.query_range(self.window_start_ts, self.window_end_ts)?;
            Ok((oldest, rows))
        });

        match res {
            Ok((oldest, rows)) => {
                self.oldest_sample_ts = oldest;
                self.summary = summarize(&rows, self.range);
                self.samples = rows;
            }
            Err(e) => {
                self.samples.clear();
                self.summary = summarize(&[], self.range);
                self.fail(e);
            }
        }
    }

    fn enter_live(&mut self) {
        self.live_mode = true;
        self.history_offset = 0;
        self.live_offset = 0;
        self.samples = Vec::new();
        self.chart_cache = None;
        self.live_extras = read_live_extras();
        self.last_extras_tick = Instant::now();
        if self.live_prev.is_none() {
            self.init_live_sampler();
        }
    }

    fn init_live_sampler(&mut self) {
        if self.reader.is_none() {
            match ProcReader::new(&self.iface, MAX_CHART_CORES) {
                Ok(r) => self.reader = Some(r),
                Err(e) => {
                    self.live_prev = None;
                    self.fail(format!(
                        "failed to read live metrics: {e}\nFix: check /proc access and default network route"
                    ));
                    return;
                }
            }
        }
        let reader = self.reader.as_mut().expect("reader initialized");
        match (reader.raw_snapshot(), reader.instant_metrics()) {
            (Ok(snap), Ok(_)) => {
                self.live_prev = Some((snap, Instant::now()));
            }
            (Err(e), _) | (_, Err(e)) => {
                self.live_prev = None;
                self.fail(format!(
                    "failed to read live metrics: {e}\nFix: check /proc access and default network route"
                ));
            }
        }
    }

    fn set_live_window(&mut self, window_secs: usize) {
        self.live_window =
            window_secs.clamp(LIVE_MIN_WINDOW_SECS, LIVE_MAX_WINDOW_SECS);
        self.clamp_live_offset();
    }

    fn live_view_bounds(&self) -> Option<(f64, f64)> {
        let latest_ts = self.live_points.back()?.pt.x;
        let x_max = if self.live_offset == 0 {
            latest_ts
        } else {
            let shift = (self.live_offset * self.live_window) as f64;
            (self.live_anchor_ts - shift).min(latest_ts)
        };
        let x_min = x_max - self.live_window as f64;
        Some((x_min, x_max))
    }

    fn visible_live_points(&self) -> Vec<&LivePoint> {
        let Some((x_min, x_max)) = self.live_view_bounds() else {
            return Vec::new();
        };
        self.live_points
            .iter()
            .filter(|p| p.pt.x >= x_min && p.pt.x <= x_max)
            .collect()
    }

    fn can_step_live_back(&self) -> bool {
        let Some(oldest_ts) = self.live_points.front().map(|p| p.pt.x) else {
            return false;
        };
        let Some((x_min, _)) = self.live_view_bounds() else {
            return false;
        };
        oldest_ts < x_min
    }

    fn clamp_live_offset(&mut self) {
        if self.live_offset == 0 {
            return;
        }
        let Some(oldest_ts) = self.live_points.front().map(|p| p.pt.x) else {
            self.live_offset = 0;
            return;
        };
        while self.live_offset > 0 {
            if let Some((_, x_max)) = self.live_view_bounds() {
                if x_max >= oldest_ts {
                    break;
                }
            }
            self.live_offset -= 1;
        }
    }

    fn prune_live_points(&mut self) {
        if let Some(latest_ts) = self.live_points.back().map(|p| p.pt.x) {
            let cutoff = latest_ts - LIVE_MAX_RETENTION_SECS as f64;
            while self.live_points.front().is_some_and(|p| p.pt.x < cutoff) {
                self.live_points.pop_front();
            }
        }
        let max_len = LIVE_MAX_RETENTION_SECS.saturating_add(1);
        while self.live_points.len() > max_len {
            self.live_points.pop_front();
        }
        self.clamp_live_offset();
    }

    fn record_live_sample(
        &mut self,
        curr_snap: RawSnapshot,
        instant: InstantMetrics,
        now_inst: Instant,
        now_ts: f64,
    ) {
        let Some((prev_snap, prev_inst)) = &self.live_prev else {
            return;
        };
        let dt_secs =
            now_inst.duration_since(*prev_inst).as_secs_f64().max(0.1);
        let (cpu_bp, steal_bp) =
            CpuTimes::delta_bp(&prev_snap.cpu, &curr_snap.cpu);
        let per_core_cpu: Vec<f64> = CpuTimes::per_core_delta_bp(
            &prev_snap.cpu_cores,
            &curr_snap.cpu_cores,
        )
        .into_iter()
        .map(|bp| f64::from(bp) / 100.0)
        .collect();
        let (rx_bytes, tx_bytes) =
            NetCounters::delta(&prev_snap.net, &curr_snap.net);
        let (dr_bytes, dw_bytes) =
            DiskCounters::delta(&prev_snap.disk, &curr_snap.disk);

        let pt = LivePoint {
            pt: ChartPoint {
                x: now_ts,
                cpu: f64::from(cpu_bp) / 100.0,
                mem: f64::from(instant.mem_bp) / 100.0,
                swap: f64::from(instant.swap_bp) / 100.0,
                rx_bps: rx_bytes as f64 * 8.0 / dt_secs,
                tx_bps: tx_bytes as f64 * 8.0 / dt_secs,
                disk_read_bps: dr_bytes as f64 / dt_secs,
                disk_write_bps: dw_bytes as f64 / dt_secs,
            },
            per_core_cpu,
            steal: f64::from(steal_bp) / 100.0,
            load1: instant.load1_x100 as f64 / 100.0,
            tcp_conns: instant.tcp_conns,
        };
        self.live_points.push_back(pt);
        self.prune_live_points();
        self.live_prev = Some((curr_snap, now_inst));
    }

    fn poll_live(&mut self) -> bool {
        let Some((_, prev_inst)) = &self.live_prev else {
            return false;
        };
        let now_inst = Instant::now();
        if now_inst.duration_since(*prev_inst) < LIVE_POLL_INTERVAL {
            return false;
        }
        if self.live_mode
            && self.last_extras_tick.elapsed() >= LIVE_EXTRAS_INTERVAL
        {
            self.live_extras = read_live_extras();
            self.last_extras_tick = now_inst;
        }

        let Some(reader) = self.reader.as_mut() else {
            return false;
        };
        match (reader.raw_snapshot(), reader.instant_metrics()) {
            (Ok(curr_snap), Ok(instant)) => {
                let now_ts = Utc::now().timestamp_millis() as f64 / 1000.0;
                self.record_live_sample(curr_snap, instant, now_inst, now_ts);
                true
            }
            (Err(e), _) | (_, Err(e)) => {
                self.fail(format!("live sampling error: {e}"));
                true
            }
        }
    }

    fn next_poll_timeout(&self) -> Option<Duration> {
        let (_, inst) = self.live_prev.as_ref()?;
        Some(
            LIVE_POLL_INTERVAL
                .saturating_sub(inst.elapsed())
                .max(Duration::from_millis(1)),
        )
    }

    fn handle_key(&mut self, code: KeyCode, modifiers: KeyModifiers) -> bool {
        let code = match code {
            KeyCode::Char(c) => KeyCode::Char(c.to_ascii_lowercase()),
            other => other,
        };
        if modifiers.contains(KeyModifiers::CONTROL) {
            return match code {
                KeyCode::Char('c') => {
                    self.should_quit = true;
                    true
                }
                KeyCode::Char('l') => {
                    self.needs_clear = true;
                    true
                }
                _ => false,
            };
        }

        match code {
            KeyCode::Char('q') | KeyCode::Esc => {
                self.should_quit = true;
                true
            }
            KeyCode::Char('0') => {
                if !self.live_mode {
                    self.enter_live();
                    true
                } else if self.live_offset > 0 {
                    self.live_offset = 0;
                    true
                } else {
                    false
                }
            }
            KeyCode::Char(c @ '1'..='5') => {
                self.select_range(TimeRange::ALL[(c as u8 - b'1') as usize]);
                true
            }
            KeyCode::Char('c') => self.select_metric(ChartMetric::Cpu),
            KeyCode::Char('m') => self.select_metric(ChartMetric::Mem),
            KeyCode::Char('d') => self.select_metric(ChartMetric::Disk),
            KeyCode::Char('n') => self.select_metric(ChartMetric::Net),
            KeyCode::Tab => {
                self.metric = self.metric.next();
                true
            }
            KeyCode::BackTab => {
                self.metric = self.metric.prev();
                true
            }
            KeyCode::Char('p') if !self.live_mode => {
                self.agg_mode = self.agg_mode.toggle();
                true
            }
            KeyCode::Left => {
                if self.live_mode {
                    self.step_live_back()
                } else {
                    self.step_history_back()
                }
            }
            KeyCode::Right => {
                if self.live_mode {
                    self.step_live_forward()
                } else {
                    self.step_history_forward()
                }
            }
            _ => false,
        }
    }

    fn step_live_back(&mut self) -> bool {
        if !self.can_step_live_back() {
            return false;
        }
        if self.live_offset == 0 {
            if let Some(latest_ts) = self.live_points.back().map(|p| p.pt.x) {
                self.live_anchor_ts = latest_ts;
            }
        }
        self.live_offset = self.live_offset.saturating_add(1);
        true
    }

    fn step_live_forward(&mut self) -> bool {
        if self.live_offset == 0 {
            return false;
        }
        self.live_offset -= 1;
        true
    }

    fn step_history_back(&mut self) -> bool {
        if !self.can_step_history_back() {
            return false;
        }
        self.history_offset = self.history_offset.saturating_add(1);
        self.reload_history();
        true
    }

    fn step_history_forward(&mut self) -> bool {
        if self.history_offset == 0 {
            return false;
        }
        self.history_offset -= 1;
        self.reload_history();
        true
    }

    fn select_metric(&mut self, metric: ChartMetric) -> bool {
        if self.metric != metric {
            self.metric = metric;
            true
        } else {
            false
        }
    }

    fn select_range(&mut self, range: TimeRange) {
        self.live_mode = false;
        self.range = range;
        self.history_offset = 0;
        self.reload_history();
    }
}

type Out = BufWriter<Stdout>;

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Out>>,
}

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(
            stdout,
            EnterAlternateScreen,
            Clear(ClearType::All),
            MoveTo(0, 0),
            Hide
        )?;
        // One write(2) per frame instead of per 1 KiB LineWriter chunk.
        let backend =
            CrosstermBackend::new(BufWriter::with_capacity(32 * 1024, stdout));
        let mut terminal = Terminal::new(backend)?;
        terminal.clear()?;
        Ok(Self { terminal })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let bottom = self
            .terminal
            .size()
            .map(|s| s.height.saturating_sub(1))
            .unwrap_or(0);
        // Move below the rendered frame before leaving the alternate screen so
        // terminals with alternate-screen disabled don't overwrite the border.
        let _ = execute!(
            self.terminal.backend_mut(),
            MoveTo(0, bottom),
            Print("\r\n"),
            Show,
            LeaveAlternateScreen
        );
        let _ = disable_raw_mode();
    }
}

pub fn run_tui(db_path: &Path) -> Result<(), String> {
    let mut app = App::new(db_path.to_path_buf());
    if let Some(err) = app.fatal_error.take() {
        return Err(err);
    }

    let mut guard = TerminalGuard::enter()
        .map_err(|e| format!("failed to initialize terminal: {e}"))?;

    let loop_res = run_event_loop(&mut guard.terminal, &mut app);
    drop(guard);
    if loop_res.is_err() || app.fatal_error.is_some() {
        eprintln!();
    }
    loop_res.map_err(|e| format!("terminal error: {e}"))?;
    if let Some(err) = app.fatal_error.take() {
        return Err(err);
    }
    Ok(())
}

fn run_event_loop<B: Backend>(
    terminal: &mut Terminal<B>,
    app: &mut App,
) -> io::Result<()> {
    if let Ok(size) = terminal.size() {
        app.set_live_window(live_window_secs(size.width));
    }
    let mut dirty = true;
    while !app.should_quit {
        if app.poll_live() {
            if app.should_quit {
                break;
            }
            if app.live_mode {
                dirty = true;
            }
        }
        if dirty {
            if app.needs_clear {
                terminal.clear()?;
                app.needs_clear = false;
            }
            terminal.draw(|f| draw_ui(f, app))?;
            dirty = false;
        }

        let has_event = match app.next_poll_timeout() {
            Some(timeout) => event::poll(timeout)?,
            None => true,
        };
        if has_event {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    if app.handle_key(key.code, key.modifiers) {
                        dirty = true;
                    }
                }
                Event::Resize(w, _) => {
                    app.set_live_window(live_window_secs(w));
                    app.needs_clear = true;
                    dirty = true;
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn draw_ui(f: &mut Frame<'_>, app: &mut App) {
    let area = f.area();
    app.set_live_window(live_window_secs(area.width));
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(4),
            Constraint::Length(5),
            Constraint::Min(4),
        ])
        .split(area);

    draw_header(f, chunks[0], app);
    if app.live_mode {
        draw_live_cards(f, chunks[1], app);
        draw_live_chart(f, chunks[2], app);
    } else {
        draw_history_cards(f, chunks[1], app);
        draw_history_chart(f, chunks[2], app);
    }
}

fn active_tab_style() -> Style {
    Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD | Modifier::REVERSED)
}

fn draw_header(f: &mut Frame<'_>, area: Rect, app: &App) {
    let pad = app.host.len().max(5);
    let inactive_tab = Style::default().fg(Color::White);
    let active_tab = active_tab_style();
    let live_span = if app.live_mode {
        Span::styled("[0:live]", active_tab)
    } else {
        Span::styled("[0:live]", inactive_tab)
    };

    let mut line1 = vec![
        Span::styled(
            format!("{:<pad$}", "argus"),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" | "),
        live_span,
    ];

    for (i, &r) in TimeRange::ALL.iter().enumerate() {
        line1.push(Span::raw(" "));
        let active = !app.live_mode && app.range == r;
        let label = format!("[{}:{}]", i + 1, r.label());
        let style = if active { active_tab } else { inactive_tab };
        line1.push(Span::styled(label, style));
    }

    if app.live_mode && app.live_offset > 0 {
        if let Some((x_min, x_max)) = app.live_view_bounds() {
            line1.push(Span::raw(" | "));
            line1.push(Span::styled(
                format!(
                    "{}–{}",
                    format_live_ts(x_min.round() as i64),
                    format_live_ts(x_max.round() as i64),
                ),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ));
        }
    } else if !app.live_mode && app.history_offset > 0 {
        line1.push(Span::raw(" | "));
        line1.push(Span::styled(
            format_window_span(
                app.window_start_ts,
                app.window_end_ts,
                app.range,
            ),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }

    let (load_str, tcp_str) = if app.live_mode {
        let vis = app.visible_live_points();
        match vis.last() {
            Some(p) => (format!("{:.2}", p.load1), p.tcp_conns.to_string()),
            None => ("-".to_string(), "-".to_string()),
        }
    } else {
        (
            app.summary
                .latest_load1
                .map(|v| format!("{v:.2}"))
                .unwrap_or_else(|| "-".to_string()),
            app.summary
                .latest_tcp_conns
                .map(|v| v.to_string())
                .unwrap_or_else(|| "-".to_string()),
        )
    };

    let mut parts = Vec::new();
    if let Some(up) = app.live_extras.uptime_secs {
        parts.push(format!("up: {}", format_uptime(up)));
    }
    parts.push(format!("Load: {load_str}"));
    parts.push(format!("Conn: {tcp_str}"));

    let host_prefix = format!("{:<pad$} | ", app.host);
    let info_text = parts.join(" | ");
    let rootfs = app.live_extras.root_disk.map(|disk| {
        (
            format!("Rootfs: {:.0}%", disk.used_pct),
            format!(" ({} avail)", format_mem_total(disk.avail_bytes)),
            disk.used_pct,
        )
    });
    let psi_items = app.live_extras.pressure.map(|p| {
        [
            (
                format!("CPU {:.1}%", p.cpu.some),
                p.cpu.some,
                psi_color(p.cpu, 10.0, 30.0, f64::INFINITY, f64::INFINITY),
            ),
            (
                format!("Mem {:.1}%", p.mem.some),
                p.mem.some,
                psi_color(p.mem, 5.0, 25.0, 1.0, 5.0),
            ),
            (
                format!("IO {:.1}%", p.io.some),
                p.io.some,
                psi_color(p.io, 10.0, 30.0, 2.0, 10.0),
            ),
        ]
    });

    let mut base_w = host_prefix.len() + info_text.len();
    let mut bar_count = 0usize;
    if let Some((ref head, ref tail, _)) = rootfs {
        base_w += " | ".len() + head.len() + tail.len();
        bar_count += 1;
    }
    if let Some(ref items) = psi_items {
        base_w += " | PSI: ".len()
            + items.iter().map(|(s, _, _)| s.len()).sum::<usize>()
            + (items.len() - 1);
        bar_count += items.len();
    }
    let inner = usize::from(area.width.saturating_sub(2));
    let header_bar_w = inner
        .saturating_sub(base_w)
        .checked_div(bar_count)
        .unwrap_or(0)
        .saturating_sub(1)
        .min(6);

    let mut line2 = vec![Span::raw(host_prefix), Span::raw(info_text)];
    if let Some((head, tail, used_pct)) = rootfs {
        line2.push(Span::raw(" | "));
        line2.push(Span::raw(head));
        if header_bar_w >= 4 {
            line2.push(Span::raw(" "));
            push_bar_spans(
                &mut line2,
                used_pct,
                header_bar_w,
                usage_color(used_pct),
                0,
            );
        }
        line2.push(Span::raw(tail));
    }
    if let Some(items) = psi_items {
        line2.push(Span::raw(" | PSI: "));
        for (i, (text, pct, color)) in items.into_iter().enumerate() {
            if i > 0 {
                line2.push(Span::raw(" "));
            }
            let mut style = Style::default().fg(color);
            if color != Color::Green {
                style = style.add_modifier(Modifier::BOLD);
            }
            line2.push(Span::styled(text, style));
            if header_bar_w >= 4 {
                line2.push(Span::raw(" "));
                let min_filled = usize::from(color != Color::Green);
                push_bar_spans(
                    &mut line2,
                    pct,
                    header_bar_w,
                    color,
                    min_filled,
                );
            }
        }
    }

    let header = Paragraph::new(vec![Line::from(line1), Line::from(line2)])
        .block(Block::default().borders(Borders::ALL));
    f.render_widget(header, area);
}

fn psi_color(
    psi: PsiAvg10,
    some_warn: f64,
    some_crit: f64,
    full_warn: f64,
    full_crit: f64,
) -> Color {
    if psi.some >= some_crit || psi.full >= full_crit {
        Color::Red
    } else if psi.some >= some_warn || psi.full >= full_warn {
        Color::Yellow
    } else {
        Color::Green
    }
}

fn card_cols(area: Rect) -> [Rect; 6] {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Ratio(1, 6); 6])
        .split(area);
    [cols[0], cols[1], cols[2], cols[3], cols[4], cols[5]]
}

fn render_card(
    f: &mut Frame<'_>,
    area: Rect,
    title: impl Into<String>,
    lines: [impl Into<Line<'static>>; 3],
) {
    let text: Vec<Line<'static>> = lines.into_iter().map(Into::into).collect();
    f.render_widget(
        Paragraph::new(text)
            .block(Block::default().borders(Borders::ALL).title(title.into())),
        area,
    );
}

fn usage_color(pct: f64) -> Color {
    if pct >= 90.0 {
        Color::Red
    } else if pct >= 70.0 {
        Color::Yellow
    } else {
        Color::Green
    }
}

fn push_bar_spans(
    spans: &mut Vec<Span<'static>>,
    pct: f64,
    bar_w: usize,
    color: Color,
    min_filled: usize,
) {
    let clamped = pct.clamp(0.0, 100.0);
    let filled = (((clamped / 100.0) * bar_w as f64).round() as usize)
        .max(min_filled)
        .min(bar_w);
    let empty = bar_w - filled;
    if filled > 0 {
        spans
            .push(Span::styled("█".repeat(filled), Style::default().fg(color)));
    }
    if empty > 0 {
        spans.push(Span::styled(
            "░".repeat(empty),
            Style::default().fg(Color::DarkGray),
        ));
    }
}

fn pct_bar_line(label: &str, pct: f64, card_width: u16) -> Line<'static> {
    let clamped = pct.clamp(0.0, 100.0);
    let prefix = format!("{label:<6}{pct:>5.1}%");
    let inner = usize::from(card_width.saturating_sub(2));
    let bar_w = inner.saturating_sub(prefix.len() + 2);
    if bar_w < 4 {
        return Line::from(prefix);
    }
    let mut spans = vec![Span::raw(format!("{prefix} "))];
    push_bar_spans(&mut spans, clamped, bar_w, usage_color(clamped), 0);
    Line::from(spans)
}

fn draw_history_cards(f: &mut Frame<'_>, area: Rect, app: &App) {
    let cols = card_cols(area);
    let s = &app.summary;

    render_card(
        f,
        cols[0],
        cpu_card_title(app.cpu_cores, cols[0].width),
        [
            pct_bar_line("P95:", s.cpu.p95, cols[0].width),
            pct_bar_line("Mean:", s.cpu.mean, cols[0].width),
            pct_bar_line("St:", s.steal.p95, cols[0].width),
        ],
    );
    render_card(
        f,
        cols[1],
        mem_card_title(
            app.mem_total_bytes,
            app.swap_total_bytes,
            cols[1].width,
        ),
        [
            pct_bar_line("P95:", s.mem.p95, cols[1].width),
            pct_bar_line("Mean:", s.mem.mean, cols[1].width),
            pct_bar_line("Swap:", s.swap.p95, cols[1].width),
        ],
    );
    render_card(
        f,
        cols[2],
        "Disk Read",
        [
            format!("P95:   {}", format_bytes_rate(s.disk_read_bps.p95)),
            format!("Mean:  {}", format_bytes_rate(s.disk_read_bps.mean)),
            format!("Total: {}", format_bytes_iec(s.total_disk_read_bytes)),
        ],
    );
    render_card(
        f,
        cols[3],
        "Disk Write",
        [
            format!("P95:   {}", format_bytes_rate(s.disk_write_bps.p95)),
            format!("Mean:  {}", format_bytes_rate(s.disk_write_bps.mean)),
            format!("Total: {}", format_bytes_iec(s.total_disk_write_bytes)),
        ],
    );
    render_card(
        f,
        cols[4],
        nic_card_title("NIC RX", &app.iface),
        [
            format!("P95:   {}", format_rate_bps(s.rx_bps.p95)),
            format!("Mean:  {}", format_rate_bps(s.rx_bps.mean)),
            format!("Total: {}", format_bytes_iec(s.total_rx_bytes)),
        ],
    );
    render_card(
        f,
        cols[5],
        nic_card_title("NIC TX", &app.iface),
        [
            format!("P95:   {}", format_rate_bps(s.tx_bps.p95)),
            format!("Mean:  {}", format_rate_bps(s.tx_bps.mean)),
            format!("Total: {}", format_bytes_iec(s.total_tx_bytes)),
        ],
    );
}

fn draw_live_cards(f: &mut Frame<'_>, area: Rect, app: &App) {
    let cols = card_cols(area);
    let vis = app.visible_live_points();
    let last = vis.last().copied();
    let cpu_peak = vis.iter().map(|p| p.pt.cpu).fold(0.0_f64, f64::max);
    let mem_peak = vis.iter().map(|p| p.pt.mem).fold(0.0_f64, f64::max);
    let dr_peak = vis
        .iter()
        .map(|p| p.pt.disk_read_bps)
        .fold(0.0_f64, f64::max);
    let dw_peak = vis
        .iter()
        .map(|p| p.pt.disk_write_bps)
        .fold(0.0_f64, f64::max);
    let rx_peak = vis.iter().map(|p| p.pt.rx_bps).fold(0.0_f64, f64::max);
    let tx_peak = vis.iter().map(|p| p.pt.tx_bps).fold(0.0_f64, f64::max);

    let (boot_dr, boot_dw, boot_rx, boot_tx) = match &app.live_prev {
        Some((snap, _)) => (
            snap.disk.read_bytes,
            snap.disk.write_bytes,
            snap.net.rx_bytes,
            snap.net.tx_bytes,
        ),
        None => (0, 0, 0, 0),
    };

    render_card(
        f,
        cols[0],
        cpu_card_title(app.cpu_cores, cols[0].width),
        [
            pct_bar_line(
                "CPU:",
                last.map(|p| p.pt.cpu).unwrap_or(0.0),
                cols[0].width,
            ),
            pct_bar_line("Peak:", cpu_peak, cols[0].width),
            pct_bar_line(
                "St:",
                last.map(|p| p.steal).unwrap_or(0.0),
                cols[0].width,
            ),
        ],
    );
    render_card(
        f,
        cols[1],
        mem_card_title(
            app.mem_total_bytes,
            app.swap_total_bytes,
            cols[1].width,
        ),
        [
            pct_bar_line(
                "Mem:",
                last.map(|p| p.pt.mem).unwrap_or(0.0),
                cols[1].width,
            ),
            pct_bar_line(
                "Swap:",
                last.map(|p| p.pt.swap).unwrap_or(0.0),
                cols[1].width,
            ),
            pct_bar_line("Peak:", mem_peak, cols[1].width),
        ],
    );
    render_card(
        f,
        cols[2],
        "Disk Read",
        [
            format!(
                "Now:   {}",
                format_bytes_rate(
                    last.map(|p| p.pt.disk_read_bps).unwrap_or(0.0)
                )
            ),
            format!("Peak:  {}", format_bytes_rate(dr_peak)),
            format!("Total: {}", format_bytes_iec(boot_dr)),
        ],
    );
    render_card(
        f,
        cols[3],
        "Disk Write",
        [
            format!(
                "Now:   {}",
                format_bytes_rate(
                    last.map(|p| p.pt.disk_write_bps).unwrap_or(0.0)
                )
            ),
            format!("Peak:  {}", format_bytes_rate(dw_peak)),
            format!("Total: {}", format_bytes_iec(boot_dw)),
        ],
    );
    render_card(
        f,
        cols[4],
        nic_card_title("NIC RX", &app.iface),
        [
            format!(
                "Now:   {}",
                format_rate_bps(last.map(|p| p.pt.rx_bps).unwrap_or(0.0))
            ),
            format!("Peak:  {}", format_rate_bps(rx_peak)),
            format!("Total: {}", format_bytes_iec(boot_rx)),
        ],
    );
    render_card(
        f,
        cols[5],
        nic_card_title("NIC TX", &app.iface),
        [
            format!(
                "Now:   {}",
                format_rate_bps(last.map(|p| p.pt.tx_bps).unwrap_or(0.0))
            ),
            format!("Peak:  {}", format_rate_bps(tx_peak)),
            format!("Total: {}", format_bytes_iec(boot_tx)),
        ],
    );
}

fn chart_block(app: &App) -> Block<'static> {
    let metrics = [
        (ChartMetric::Cpu, "[c:CPU]"),
        (ChartMetric::Mem, "[m:Mem]"),
        (ChartMetric::Disk, "[d:Disk]"),
        (ChartMetric::Net, "[n:NIC]"),
    ];
    let mut spans = vec![Span::raw(" Chart: ")];
    for (i, (m, label)) in metrics.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw(" "));
        }
        let style = if app.metric == *m {
            active_tab_style()
        } else {
            Style::default().fg(Color::White)
        };
        spans.push(Span::styled(*label, style));
    }
    if !app.live_mode {
        spans.push(Span::raw("  "));
        spans.push(Span::styled(
            format!("[p:{}]", app.agg_mode.label()),
            Style::default().fg(Color::Yellow),
        ));
    }
    let can_prev = if app.live_mode {
        app.can_step_live_back()
    } else {
        app.can_step_history_back()
    };
    let can_next = if app.live_mode {
        app.live_offset > 0
    } else {
        app.history_offset > 0
    };
    let prev_style = if can_prev {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let next_style = if can_next {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    spans.push(Span::raw("  "));
    spans.push(Span::styled("[", Style::default().fg(Color::DarkGray)));
    spans.push(Span::styled("←", prev_style));
    spans.push(Span::styled("/", Style::default().fg(Color::DarkGray)));
    spans.push(Span::styled("→", next_style));
    spans.push(Span::styled("]", Style::default().fg(Color::DarkGray)));
    spans.push(Span::raw(" "));
    Block::default()
        .borders(Borders::ALL)
        .title(Line::from(spans))
}

struct ChartSpec {
    block: Block<'static>,
    x_bounds: [f64; 2],
    x_labels: Vec<Span<'static>>,
    single_point: bool,
}

fn make_dataset<'a>(
    name: &'a str,
    color: Color,
    single_point: bool,
    data: &'a [(f64, f64)],
) -> Dataset<'a> {
    let (graph_type, marker) = if single_point {
        (GraphType::Scatter, Marker::Dot)
    } else {
        (GraphType::Line, Marker::Braille)
    };
    Dataset::default()
        .name(name)
        .marker(marker)
        .graph_type(graph_type)
        .style(Style::default().fg(color))
        .data(data)
}

fn render_metric_chart<'a>(
    f: &mut Frame<'_>,
    area: Rect,
    spec: ChartSpec,
    metric: ChartMetric,
    pts: impl Iterator<Item = &'a ChartPoint>,
) {
    let single = spec.single_point;
    match metric {
        ChartMetric::Cpu => {
            let data: Vec<(f64, f64)> = pts.map(|p| (p.x, p.cpu)).collect();
            render_chart(
                f,
                area,
                spec,
                vec![make_dataset("CPU%", Color::Cyan, single, &data)],
                [0.0, 100.0],
                pct_y_labels(area.height),
            );
        }
        ChartMetric::Mem => {
            let (mut mem, mut swap) = (Vec::new(), Vec::new());
            for p in pts {
                mem.push((p.x, p.mem));
                swap.push((p.x, p.swap));
            }
            render_chart(
                f,
                area,
                spec,
                vec![
                    make_dataset("Mem%", Color::Green, single, &mem),
                    make_dataset("Swap%", Color::Magenta, single, &swap),
                ],
                [0.0, 100.0],
                pct_y_labels(area.height),
            );
        }
        ChartMetric::Disk | ChartMetric::Net => {
            let is_disk = metric == ChartMetric::Disk;
            let (mut a, mut b) = (Vec::new(), Vec::new());
            let mut max_v = 0.0_f64;
            for p in pts {
                let (va, vb) = if is_disk {
                    (p.disk_read_bps, p.disk_write_bps)
                } else {
                    (p.rx_bps, p.tx_bps)
                };
                max_v = max_v.max(va).max(vb);
                a.push((p.x, va));
                b.push((p.x, vb));
            }
            let ((scale, unit), names) = if is_disk {
                (bytes_rate_unit_scale(max_v), ["Read", "Write"])
            } else {
                (rate_unit_scale(max_v), ["RX", "TX"])
            };
            for (_, y) in a.iter_mut().chain(b.iter_mut()) {
                *y /= scale;
            }
            let y_max = net_y_max(max_v / scale);
            render_chart(
                f,
                area,
                spec,
                vec![
                    make_dataset(names[0], Color::Cyan, single, &a),
                    make_dataset(names[1], Color::Yellow, single, &b),
                ],
                [0.0, y_max],
                net_y_labels(y_max, unit, area.height),
            );
        }
    }
}

fn draw_live_chart(f: &mut Frame<'_>, area: Rect, app: &App) {
    let block = chart_block(app);
    let Some((x_min, x_max)) = app.live_view_bounds() else {
        let msg = Paragraph::new("Collecting live samples (1s interval)...")
            .style(Style::default().fg(Color::DarkGray))
            .block(block);
        f.render_widget(msg, area);
        return;
    };
    let vis = app.visible_live_points();
    if vis.is_empty() {
        let msg = Paragraph::new("No live samples in this window.")
            .style(Style::default().fg(Color::DarkGray))
            .block(block);
        f.render_widget(msg, area);
        return;
    }

    let count = if area.width >= 70 { 5 } else { 3 };
    let spec = ChartSpec {
        block,
        x_bounds: [x_min, x_max],
        x_labels: build_x_labels(
            x_min.round() as i64,
            x_max.round() as i64,
            count,
            format_live_ts,
        ),
        single_point: vis.len() == 1,
    };

    if app.metric == ChartMetric::Cpu {
        const CORE_COLORS: [Color; MAX_CHART_CORES] = [
            Color::Green,
            Color::Yellow,
            Color::Magenta,
            Color::Blue,
            Color::Red,
            Color::LightGreen,
            Color::LightYellow,
            Color::LightMagenta,
        ];
        let agg_data: Vec<(f64, f64)> =
            vis.iter().map(|p| (p.pt.x, p.pt.cpu)).collect();
        let core_count = vis
            .iter()
            .map(|p| p.per_core_cpu.len())
            .max()
            .unwrap_or(0)
            .min(MAX_CHART_CORES);
        let core_series: Vec<_> = (0..core_count)
            .map(|idx| {
                let pts: Vec<(f64, f64)> = vis
                    .iter()
                    .filter_map(|p| {
                        p.per_core_cpu.get(idx).map(|&v| (p.pt.x, v))
                    })
                    .collect();
                (format!("cpu{idx}%"), CORE_COLORS[idx], pts)
            })
            .collect();

        let single = spec.single_point;
        let mut datasets = Vec::with_capacity(1 + core_series.len());
        for (name, color, pts) in &core_series {
            datasets.push(make_dataset(name, *color, single, pts));
        }
        datasets.push(make_dataset("CPU%", Color::Cyan, single, &agg_data));
        render_chart(
            f,
            area,
            spec,
            datasets,
            [0.0, 100.0],
            pct_y_labels(area.height),
        );
    } else {
        render_metric_chart(
            f,
            area,
            spec,
            app.metric,
            vis.into_iter().map(|p| &p.pt),
        );
    }
}

fn draw_history_chart(f: &mut Frame<'_>, area: Rect, app: &mut App) {
    let block = chart_block(app);
    let max_buckets = area.width.saturating_sub(10).max(8) as usize;
    // Metric switches and redraws reuse the series; reload_history clears
    // the cache, so only agg_mode or width changes recompute it.
    let key = (app.agg_mode, max_buckets);
    if app.chart_cache.as_ref().map(|(k, _)| k) != Some(&key) {
        let pts = build_chart_series(
            &app.samples,
            app.range,
            app.agg_mode,
            app.window_start_ts,
            app.window_end_ts,
            max_buckets,
        );
        app.chart_cache = Some((key, pts));
    }
    let points = &app.chart_cache.as_ref().expect("chart cache filled").1;

    if points.is_empty() {
        let msg = Paragraph::new("No historical samples in this range.")
            .style(Style::default().fg(Color::DarkGray))
            .block(block);
        f.render_widget(msg, area);
        return;
    }

    let first_x = points.first().map(|p| p.x).unwrap_or(0.0);
    let last_x = points.last().map(|p| p.x).unwrap_or(1.0);
    let x_min = (app.window_start_ts as f64).min(first_x);
    let mut x_max = (app.window_end_ts as f64).max(last_x);
    if (x_max - x_min).abs() < 1.0 {
        x_max = x_min + 60.0;
    }
    let count = if area.width >= 100 {
        6
    } else if area.width >= 70 {
        5
    } else {
        3
    };
    let range = app.range;
    let spec = ChartSpec {
        block,
        x_bounds: [x_min, x_max],
        x_labels: build_x_labels(x_min as i64, x_max as i64, count, |ts| {
            format_axis_ts(ts, range)
        }),
        single_point: points.len() == 1,
    };

    render_metric_chart(f, area, spec, app.metric, points.iter());
}

fn render_chart(
    f: &mut Frame<'_>,
    area: Rect,
    spec: ChartSpec,
    datasets: Vec<Dataset<'_>>,
    y_bounds: [f64; 2],
    y_labels: Vec<Span<'static>>,
) {
    let grid_pts = build_grid_points(
        spec.x_bounds,
        y_bounds,
        spec.x_labels.len(),
        y_labels.len(),
        area,
    );
    let mut all_datasets = Vec::with_capacity(datasets.len() + 1);
    if !grid_pts.is_empty() {
        all_datasets.push(
            Dataset::default()
                .marker(Marker::Braille)
                .graph_type(GraphType::Scatter)
                .style(Style::default().fg(Color::DarkGray))
                .data(&grid_pts),
        );
    }
    all_datasets.extend(datasets);

    let chart = Chart::new(all_datasets)
        .block(spec.block)
        .x_axis(
            Axis::default()
                .style(Style::default().fg(Color::Gray))
                .bounds(spec.x_bounds)
                .labels(spec.x_labels),
        )
        .y_axis(
            Axis::default()
                .style(Style::default().fg(Color::Gray))
                .bounds(y_bounds)
                .labels(y_labels),
        );
    f.render_widget(chart, area);
}

fn build_grid_points(
    x_bounds: [f64; 2],
    y_bounds: [f64; 2],
    x_ticks: usize,
    y_ticks: usize,
    area: Rect,
) -> Vec<(f64, f64)> {
    let x_span = x_bounds[1] - x_bounds[0];
    let y_span = y_bounds[1] - y_bounds[0];
    if x_span <= 0.0 || y_span <= 0.0 {
        return Vec::new();
    }

    let h_steps = (area.width.saturating_sub(10) / 2).max(12) as usize;
    let v_steps = area.height.saturating_sub(4).max(6) as usize;
    let mut pts = Vec::new();

    if y_ticks >= 2 {
        for i in 1..y_ticks {
            let y = y_bounds[0] + y_span * (i as f64 / (y_ticks - 1) as f64);
            for s in 1..h_steps {
                let x = x_bounds[0] + x_span * (s as f64 / h_steps as f64);
                pts.push((x, y));
            }
        }
    }

    if x_ticks >= 3 {
        for i in 1..(x_ticks - 1) {
            let x = x_bounds[0] + x_span * (i as f64 / (x_ticks - 1) as f64);
            for s in 1..v_steps {
                let y = y_bounds[0] + y_span * (s as f64 / v_steps as f64);
                pts.push((x, y));
            }
        }
    }

    pts
}

fn cpu_card_title(cores: Option<usize>, width: u16) -> String {
    match cores {
        Some(n) if width >= 18 => {
            let unit = if n == 1 { "core" } else { "cores" };
            format!("CPU ({n} {unit})")
        }
        Some(n) => format!("CPU ({n}c)"),
        None => "CPU".to_string(),
    }
}

fn mem_card_title(
    mem_bytes: Option<u64>,
    swap_bytes: Option<u64>,
    width: u16,
) -> String {
    let inner = usize::from(width.saturating_sub(2));
    match (mem_bytes, swap_bytes) {
        (Some(m), Some(s)) => {
            let swap_str = if s == 0 {
                "0".to_string()
            } else {
                format_mem_total(s)
            };
            let full =
                format!("Mem ({}) / Swap ({swap_str})", format_mem_total(m));
            if full.len() <= inner {
                full
            } else {
                format!("Mem ({})", format_mem_total(m))
            }
        }
        (Some(m), None) => format!("Mem ({})", format_mem_total(m)),
        (None, _) => {
            if inner >= 10 {
                "Mem / Swap".to_string()
            } else {
                "Mem".to_string()
            }
        }
    }
}

fn nic_card_title(label: &str, iface: &str) -> String {
    if iface.is_empty() || iface == "unknown" {
        label.to_string()
    } else {
        format!("{label} ({iface})")
    }
}

fn pct_y_labels(chart_height: u16) -> Vec<Span<'static>> {
    if chart_height >= 10 {
        vec![
            Span::raw("0%"),
            Span::raw("20%"),
            Span::raw("40%"),
            Span::raw("60%"),
            Span::raw("80%"),
            Span::raw("100%"),
        ]
    } else {
        vec![Span::raw("0%"), Span::raw("50%"), Span::raw("100%")]
    }
}

fn net_y_max(max_scaled: f64) -> f64 {
    let target = (max_scaled * 1.15).max(1.0);
    let mag = 10.0_f64.powf(target.log10().floor());
    let norm = target / mag;
    let nice = if norm <= 1.0 {
        1.0
    } else if norm <= 2.0 {
        2.0
    } else if norm <= 5.0 {
        5.0
    } else {
        10.0
    };
    nice * mag
}

fn net_y_labels(
    y_max: f64,
    unit: &str,
    chart_height: u16,
) -> Vec<Span<'static>> {
    let ticks = if chart_height >= 10 { 6 } else { 3 };
    (0..ticks)
        .map(|i| {
            let v = y_max * (i as f64 / (ticks - 1) as f64);
            if i == 0 {
                Span::raw("0")
            } else if i == ticks - 1 {
                Span::raw(format!("{v:.1} {unit}"))
            } else {
                Span::raw(format!("{v:.1}"))
            }
        })
        .collect()
}

fn build_x_labels(
    start_ts: i64,
    end_ts: i64,
    count: usize,
    fmt: impl Fn(i64) -> String,
) -> Vec<Span<'static>> {
    let span = (end_ts - start_ts).max(1) as f64;
    (0..count)
        .map(|i| {
            let ts = start_ts
                + ((i as f64 / (count - 1) as f64) * span).round() as i64;
            Span::raw(fmt(ts))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    fn sample_app() -> App {
        let now = 1_704_672_000_i64;
        let samples: Vec<Sample> = (0..14)
            .map(|i| Sample {
                ts: now - (14 - i) * 43_200,
                dt_sec: 60,
                cpu_bp: 1800 + (i as u16) * 200,
                steal_bp: 120,
                mem_bp: 2400 + (i as u16) * 50,
                swap_bp: 170,
                load1_x100: 15,
                tcp_conns: 48,
                rx_bytes: 12_000_000,
                tx_bytes: 8_000_000,
                disk_read_bytes: 4_000_000,
                disk_write_bytes: 2_000_000,
            })
            .collect();
        let summary = summarize(&samples, TimeRange::D7);
        App {
            db_path: PathBuf::from("/nonexistent/metrics.db"),
            host: "zrh1".to_string(),
            cpu_cores: Some(2),
            mem_total_bytes: Some(966 * 1024 * 1024),
            swap_total_bytes: Some(483 * 1024 * 1024),
            iface: "ens3".to_string(),
            range: TimeRange::D7,
            metric: ChartMetric::Cpu,
            agg_mode: AggMode::P95,
            live_mode: false,
            samples,
            summary,
            history_offset: 0,
            history_anchor_ts: now,
            oldest_sample_ts: Some(now - 14 * 43_200),
            window_start_ts: now - TimeRange::D7.duration_secs(),
            window_end_ts: now,
            live_points: VecDeque::new(),
            live_window: LIVE_MIN_WINDOW_SECS,
            live_offset: 0,
            live_anchor_ts: 0.0,
            live_prev: None,
            live_extras: LiveExtras {
                root_disk: Some(crate::sampler::RootDiskInfo {
                    used_pct: 8.0,
                    avail_bytes: 41 * 1024 * 1024 * 1024,
                }),
                uptime_secs: Some(90_000.0),
                pressure: Some(crate::sampler::PressureInfo {
                    cpu: PsiAvg10 {
                        some: 1.2,
                        full: 0.0,
                    },
                    mem: PsiAvg10 {
                        some: 8.5,
                        full: 0.5,
                    },
                    io: PsiAvg10 {
                        some: 32.0,
                        full: 12.0,
                    },
                }),
            },
            last_extras_tick: Instant::now(),
            reader: None,
            chart_cache: None,
            fatal_error: None,
            needs_clear: false,
            should_quit: false,
        }
    }

    #[test]
    fn test_draw_history_all_metrics_and_sizes() {
        let mut app = sample_app();
        for (w, h) in [(80, 24), (120, 32), (60, 14)] {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).unwrap();
            for metric in [
                ChartMetric::Cpu,
                ChartMetric::Mem,
                ChartMetric::Disk,
                ChartMetric::Net,
            ] {
                app.metric = metric;
                terminal.draw(|f| draw_ui(f, &mut app)).unwrap();
            }
        }
    }

    #[test]
    fn test_draw_live_mode_and_key_navigation() {
        let mut app = sample_app();
        app.live_mode = true;
        app.live_points.push_back(LivePoint {
            pt: ChartPoint {
                x: 1_704_672_000.0,
                cpu: 28.5,
                mem: 31.2,
                swap: 2.0,
                rx_bps: 5_000_000.0,
                tx_bps: 2_500_000.0,
                disk_read_bps: 204_800.0,
                disk_write_bps: 102_400.0,
            },
            per_core_cpu: vec![40.0, 17.0],
            steal: 1.0,
            load1: 0.42,
            tcp_conns: 33,
        });

        let backend = TestBackend::new(100, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        for metric in [
            ChartMetric::Cpu,
            ChartMetric::Mem,
            ChartMetric::Disk,
            ChartMetric::Net,
        ] {
            app.metric = metric;
            terminal.draw(|f| draw_ui(f, &mut app)).unwrap();
        }

        assert!(app.handle_key(KeyCode::Char('c'), KeyModifiers::NONE));
        assert_eq!(app.metric, ChartMetric::Cpu);
        assert!(app.handle_key(KeyCode::Char('m'), KeyModifiers::NONE));
        assert_eq!(app.metric, ChartMetric::Mem);
        assert!(app.handle_key(KeyCode::Char('d'), KeyModifiers::NONE));
        assert_eq!(app.metric, ChartMetric::Disk);
        assert!(app.handle_key(KeyCode::Char('n'), KeyModifiers::NONE));
        assert_eq!(app.metric, ChartMetric::Net);

        app.handle_key(KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(app.metric, ChartMetric::Cpu);
        app.live_mode = false;
        assert!(app.handle_key(KeyCode::Char('p'), KeyModifiers::NONE));
        assert_eq!(app.agg_mode, AggMode::Mean);
        assert!(app.handle_key(KeyCode::Char('0'), KeyModifiers::NONE));
        assert!(app.live_mode);
        assert!(app.samples.is_empty());
        assert!(app.chart_cache.is_none());
        app.handle_key(KeyCode::Char('q'), KeyModifiers::NONE);
        assert!(app.should_quit);
    }

    fn dummy_snapshot(tick: u64) -> RawSnapshot {
        let cpu = CpuTimes {
            user: tick * 50,
            idle: tick * 50,
            ..CpuTimes::default()
        };
        RawSnapshot {
            cpu,
            cpu_cores: vec![cpu],
            net: NetCounters {
                rx_bytes: tick * 1000,
                tx_bytes: tick * 500,
            },
            disk: DiskCounters {
                read_bytes: tick * 4096,
                write_bytes: tick * 2048,
            },
        }
    }

    fn dummy_instant() -> InstantMetrics {
        InstantMetrics {
            mem_bp: 3000,
            swap_bp: 100,
            load1_x100: 42,
            tcp_conns: 12,
        }
    }

    #[test]
    fn test_live_persists_across_range_switch_and_collects_in_history() {
        let mut app = sample_app();
        let t0 = Instant::now();
        app.live_mode = true;
        app.live_prev = Some((dummy_snapshot(0), t0));
        app.record_live_sample(
            dummy_snapshot(1),
            dummy_instant(),
            t0 + Duration::from_secs(1),
            1_704_672_001.0,
        );
        assert_eq!(app.live_points.len(), 1);

        // Switch to history mode: polling remains scheduled and keeps sampling.
        app.live_mode = false;
        assert!(app.next_poll_timeout().is_some());
        app.record_live_sample(
            dummy_snapshot(2),
            dummy_instant(),
            t0 + Duration::from_secs(2),
            1_704_672_002.0,
        );
        assert_eq!(app.live_points.len(), 2);

        // Switching back to Live preserves points and baseline without error.
        assert!(app.handle_key(KeyCode::Char('0'), KeyModifiers::NONE));
        assert!(app.live_mode);
        assert!(!app.should_quit);
        assert!(app.fatal_error.is_none());
        assert_eq!(app.live_points.len(), 2);
        assert_eq!(app.live_points[0].pt.x, 1_704_672_001.0);
        assert_eq!(app.live_points[1].pt.x, 1_704_672_002.0);
    }

    #[test]
    fn test_live_points_retained_up_to_one_hour_and_navigable() {
        let mut app = sample_app();
        let t0 = Instant::now();
        app.live_mode = true;
        app.set_live_window(60);
        app.live_prev = Some((dummy_snapshot(0), t0));

        // Capture 3700 samples (> 1h): retained buffer caps at 3601 (1h).
        for i in 1..=3700_u64 {
            app.record_live_sample(
                dummy_snapshot(i),
                dummy_instant(),
                t0 + Duration::from_secs(i),
                1_704_672_000.0 + i as f64,
            );
        }
        assert_eq!(app.live_points.len(), LIVE_MAX_RETENTION_SECS + 1);
        assert_eq!(app.live_points.front().unwrap().pt.x, 1_704_672_100.0);
        assert_eq!(app.live_points.back().unwrap().pt.x, 1_704_675_700.0);

        // Visible window only exposes the active 60s slice.
        let vis = app.visible_live_points();
        assert_eq!(vis.len(), 61);
        assert_eq!(vis.first().unwrap().pt.x, 1_704_675_640.0);
        assert_eq!(vis.last().unwrap().pt.x, 1_704_675_700.0);

        // Right at offset 0 is a no-op; Left steps back by live_window (60s).
        assert!(!app.handle_key(KeyCode::Right, KeyModifiers::NONE));
        assert!(app.handle_key(KeyCode::Left, KeyModifiers::NONE));
        assert_eq!(app.live_offset, 1);
        let vis = app.visible_live_points();
        assert_eq!(vis.first().unwrap().pt.x, 1_704_675_580.0);
        assert_eq!(vis.last().unwrap().pt.x, 1_704_675_640.0);

        // Render with live_offset > 0.
        let backend = TestBackend::new(100, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw_ui(f, &mut app)).unwrap();

        // Pressing '0' in Live mode jumps back to the live edge.
        assert!(app.handle_key(KeyCode::Char('0'), KeyModifiers::NONE));
        assert_eq!(app.live_offset, 0);

        // Narrowing the terminal preserves the 1h retained buffer.
        let backend = TestBackend::new(40, 24); // live_window_secs(40) == 60
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw_ui(f, &mut app)).unwrap();
        assert_eq!(app.live_window, 60);
        assert_eq!(app.live_points.len(), LIVE_MAX_RETENTION_SECS + 1);

        // Even on a backward wall-clock jump, length stays bounded by 1h + 1.
        app.record_live_sample(
            dummy_snapshot(3701),
            dummy_instant(),
            t0 + Duration::from_secs(3701),
            1_704_670_000.0,
        );
        assert_eq!(app.live_points.len(), LIVE_MAX_RETENTION_SECS + 1);
    }

    #[test]
    fn test_missing_db_sets_fatal_error_and_quits() {
        let mut app = sample_app();
        app.db_path = PathBuf::from("/nonexistent/argus_missing_99999.db");
        app.reload_history();
        assert!(app.should_quit);
        let err = app.fatal_error.expect("expected fatal_error");
        assert!(err.contains("not found"));
        assert!(err.contains("Fix:"));
    }

    #[test]
    fn test_history_arrow_navigation() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "argus_tui_nav_{}_{}.db",
            std::process::id(),
            nanos
        ));

        let now = Utc::now().timestamp();
        let mk = |ts: i64, cpu_bp: u16| Sample {
            ts,
            dt_sec: 60,
            cpu_bp,
            steal_bp: 0,
            mem_bp: 2000,
            swap_bp: 0,
            load1_x100: 10,
            tcp_conns: 5,
            rx_bytes: 1000,
            tx_bytes: 500,
            disk_read_bytes: 100,
            disk_write_bytes: 50,
        };
        // Samples in current 1h, previous 1h, and 2h ago.
        let rw = Database::open_rw(&path).unwrap();
        rw.insert_samples(&[
            mk(now - 9000, 1000),
            mk(now - 5400, 2000),
            mk(now - 1800, 3000),
        ])
        .unwrap();
        drop(rw);

        let mut app = sample_app();
        app.db_path = path.clone();

        // In Live mode with no captured samples, Left/Right do nothing.
        app.live_mode = true;
        assert!(!app.handle_key(KeyCode::Left, KeyModifiers::NONE));
        assert!(!app.handle_key(KeyCode::Right, KeyModifiers::NONE));

        // Select 1h range (offset 0 -> latest 1h).
        assert!(app.handle_key(KeyCode::Char('1'), KeyModifiers::NONE));
        assert_eq!(app.range, TimeRange::H1);
        assert_eq!(app.history_offset, 0);
        assert_eq!(app.samples.len(), 1);
        assert_eq!(app.samples[0].cpu_bp, 3000);
        // Right at offset 0 is a no-op.
        assert!(!app.handle_key(KeyCode::Right, KeyModifiers::NONE));

        // Left steps back 1h.
        assert!(app.handle_key(KeyCode::Left, KeyModifiers::NONE));
        assert_eq!(app.history_offset, 1);
        assert_eq!(app.samples.len(), 1);
        assert_eq!(app.samples[0].cpu_bp, 2000);

        // Render with history_offset > 0 to cover header/chart indicators.
        let backend = TestBackend::new(100, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw_ui(f, &mut app)).unwrap();

        // Left steps back another 1h (now window_start <= oldest_sample_ts).
        assert!(app.handle_key(KeyCode::Left, KeyModifiers::NONE));
        assert_eq!(app.history_offset, 2);
        assert_eq!(app.samples.len(), 1);
        assert_eq!(app.samples[0].cpu_bp, 1000);

        // Further Left is blocked because no older samples exist.
        assert!(!app.handle_key(KeyCode::Left, KeyModifiers::NONE));
        assert_eq!(app.history_offset, 2);

        // Right steps forward 1h.
        assert!(app.handle_key(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(app.history_offset, 1);
        assert_eq!(app.samples[0].cpu_bp, 2000);

        // Switching range resets offset to 0.
        assert!(app.handle_key(KeyCode::Char('3'), KeyModifiers::NONE));
        assert_eq!(app.range, TimeRange::D7);
        assert_eq!(app.history_offset, 0);
        assert_eq!(app.samples.len(), 3);

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }
}
