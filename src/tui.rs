use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{self, BufWriter, Stdout};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::Utc;
use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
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
    read_cpu_cores, read_hostname, read_live_extras, read_mem_totals_bytes,
    resolve_iface, CpuTimes, DiskCounters, LiveExtras, NetCounters, ProcReader,
    RawSnapshot,
};
use crate::stats::{
    build_chart_series, bytes_rate_unit_scale, format_axis_ts,
    format_bytes_iec, format_bytes_rate, format_live_ts, format_mem_total,
    format_rate_bps, format_uptime, rate_unit_scale, summarize, AggMode,
    ChartPoint, Summary, TimeRange,
};

const LIVE_MIN_WINDOW_SECS: usize = 60;
const LIVE_MAX_CAPACITY: usize = 900;
const LIVE_POLL_INTERVAL: Duration = Duration::from_secs(1);
const LIVE_EXTRAS_INTERVAL: Duration = Duration::from_secs(10);
/// Only this many per-core series are charted, so only parse this many.
const MAX_CHART_CORES: usize = 8;

type ChartKey = (TimeRange, AggMode, usize, i64, i64, usize, bool);

/// Scale the visible Live window to terminal width (~2s per chart column,
/// matching Braille's 2 horizontal dots per cell), rounded to whole minutes
/// within `[60s, 900s]`.
pub fn live_window_secs(term_width: u16) -> usize {
    let plot_cols = usize::from(term_width.saturating_sub(12));
    let raw_secs = plot_cols.saturating_mul(2);
    let mins = raw_secs.saturating_add(30) / 60;
    (mins * 60).clamp(LIVE_MIN_WINDOW_SECS, LIVE_MAX_CAPACITY)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChartMetric {
    Cpu,
    Mem,
    Disk,
    Net,
}

impl ChartMetric {
    pub fn next(self) -> Self {
        match self {
            Self::Cpu => Self::Mem,
            Self::Mem => Self::Disk,
            Self::Disk => Self::Net,
            Self::Net => Self::Cpu,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::Cpu => Self::Net,
            Self::Mem => Self::Cpu,
            Self::Disk => Self::Mem,
            Self::Net => Self::Disk,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LivePoint {
    pub ts: f64,
    pub cpu: f64,
    pub per_core_cpu: Vec<f64>,
    pub steal: f64,
    pub mem: f64,
    pub swap: f64,
    pub load1: f64,
    pub tcp_conns: i64,
    pub rx_bps: f64,
    pub tx_bps: f64,
    pub disk_read_bps: f64,
    pub disk_write_bps: f64,
}

pub struct App {
    pub db_path: PathBuf,
    pub host: String,
    pub cpu_cores: Option<usize>,
    pub mem_total_bytes: Option<u64>,
    pub swap_total_bytes: Option<u64>,
    pub iface: String,
    pub range: TimeRange,
    pub use_utc: bool,
    pub metric: ChartMetric,
    pub agg_mode: AggMode,
    pub live_mode: bool,

    pub samples: Vec<Sample>,
    pub summary: Summary,
    pub window_start_ts: i64,
    pub window_end_ts: i64,

    pub live_points: VecDeque<LivePoint>,
    pub live_prev: Option<(RawSnapshot, Instant)>,
    pub live_extras: LiveExtras,
    pub last_live_tick: Instant,
    pub last_extras_tick: Instant,

    pub reader: Option<ProcReader>,
    pub chart_cache: RefCell<Option<(ChartKey, Vec<ChartPoint>)>>,

    pub fatal_error: Option<String>,
    pub needs_clear: bool,
    pub should_quit: bool,
}

impl App {
    pub fn new(
        db_path: PathBuf,
        initial_range: Option<TimeRange>,
        iface_override: Option<String>,
        use_utc: bool,
    ) -> Self {
        let range = initial_range.unwrap_or(TimeRange::D7);
        let host = read_hostname();
        let cpu_cores = read_cpu_cores();
        let (mem_total_bytes, swap_total_bytes) = match read_mem_totals_bytes()
        {
            Some((m, s)) => (Some(m), Some(s)),
            None => (None, None),
        };
        let iface_res = resolve_iface(iface_override.as_deref());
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
            use_utc,
            metric: ChartMetric::Cpu,
            agg_mode: AggMode::P95,
            live_mode: false,
            samples: Vec::new(),
            summary: Summary::default(),
            window_start_ts: now_ts - range.duration_secs(),
            window_end_ts: now_ts,
            live_points: VecDeque::with_capacity(LIVE_MAX_CAPACITY),
            live_prev: None,
            live_extras: read_live_extras(),
            last_live_tick: Instant::now(),
            last_extras_tick: Instant::now(),
            reader: None,
            chart_cache: RefCell::new(None),
            fatal_error: None,
            needs_clear: false,
            should_quit: false,
        };
        if initial_range.is_some() {
            app.reload_history();
        } else if let Err(e) = iface_res {
            app.fail(format!(
                "{e}\nFix: specify a network interface with --iface <IFACE>"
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

    pub fn reload_history(&mut self) {
        let now_ts = Utc::now().timestamp();
        self.window_end_ts = now_ts;
        self.window_start_ts = now_ts - self.range.duration_secs();
        self.live_extras = read_live_extras();
        self.chart_cache.borrow_mut().take();

        match Database::open_ro(&self.db_path)
            .and_then(|db| db.query_since(self.window_start_ts))
        {
            Ok(rows) => {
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

    pub fn enter_live(&mut self) {
        self.live_mode = true;
        self.live_points.clear();
        self.live_extras = read_live_extras();
        self.last_live_tick = Instant::now();
        self.last_extras_tick = Instant::now();
        if self.reader.is_none() {
            match ProcReader::new(&self.iface, MAX_CHART_CORES) {
                Ok(r) => self.reader = Some(r),
                Err(e) => {
                    self.live_prev = None;
                    self.fail(format!(
                        "failed to read live metrics: {e}\nFix: check /proc access or specify --iface <IFACE>"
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
                    "failed to read live metrics: {e}\nFix: check /proc access or specify --iface <IFACE>"
                ));
            }
        }
    }

    pub fn poll_live(&mut self) -> bool {
        if !self.live_mode {
            return false;
        }
        if self.last_live_tick.elapsed() < LIVE_POLL_INTERVAL {
            return false;
        }
        self.last_live_tick = Instant::now();
        if self.last_extras_tick.elapsed() >= LIVE_EXTRAS_INTERVAL {
            self.live_extras = read_live_extras();
            self.last_extras_tick = Instant::now();
        }

        let (prev_snap, prev_inst) = match &self.live_prev {
            Some((snap, inst)) => (snap, *inst),
            None => return false,
        };

        let now_inst = Instant::now();
        let dt_secs = now_inst.duration_since(prev_inst).as_secs_f64().max(0.1);

        let Some(reader) = self.reader.as_mut() else {
            return false;
        };
        match (reader.raw_snapshot(), reader.instant_metrics()) {
            (Ok(curr_snap), Ok(instant)) => {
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
                    ts: Utc::now().timestamp_millis() as f64 / 1000.0,
                    cpu: f64::from(cpu_bp) / 100.0,
                    per_core_cpu,
                    steal: f64::from(steal_bp) / 100.0,
                    mem: f64::from(instant.mem_bp) / 100.0,
                    swap: f64::from(instant.swap_bp) / 100.0,
                    load1: instant.load1_x100 as f64 / 100.0,
                    tcp_conns: instant.tcp_conns,
                    rx_bps: rx_bytes as f64 * 8.0 / dt_secs,
                    tx_bps: tx_bytes as f64 * 8.0 / dt_secs,
                    disk_read_bps: dr_bytes as f64 / dt_secs,
                    disk_write_bps: dw_bytes as f64 / dt_secs,
                };
                if self.live_points.len() >= LIVE_MAX_CAPACITY {
                    self.live_points.pop_front();
                }
                self.live_points.push_back(pt);
                self.live_prev = Some((curr_snap, now_inst));
                true
            }
            (Err(e), _) | (_, Err(e)) => {
                self.fail(format!("live sampling error: {e}"));
                true
            }
        }
    }

    pub fn next_poll_timeout(&self) -> Option<Duration> {
        if self.live_mode {
            Some(
                LIVE_POLL_INTERVAL
                    .saturating_sub(self.last_live_tick.elapsed())
                    .max(Duration::from_millis(1)),
            )
        } else {
            None
        }
    }

    pub fn handle_key(
        &mut self,
        code: KeyCode,
        modifiers: KeyModifiers,
    ) -> bool {
        if modifiers.contains(KeyModifiers::CONTROL)
            && matches!(code, KeyCode::Char('c') | KeyCode::Char('C'))
        {
            self.should_quit = true;
            return true;
        }
        if modifiers.contains(KeyModifiers::CONTROL)
            && matches!(code, KeyCode::Char('l') | KeyCode::Char('L'))
        {
            self.needs_clear = true;
            return true;
        }

        match code {
            KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc => {
                self.should_quit = true;
                true
            }
            KeyCode::Char('0') => {
                if !self.live_mode {
                    self.enter_live();
                    true
                } else {
                    false
                }
            }
            KeyCode::Char('1') => {
                self.select_range(TimeRange::H1);
                true
            }
            KeyCode::Char('2') => {
                self.select_range(TimeRange::H24);
                true
            }
            KeyCode::Char('3') => {
                self.select_range(TimeRange::D7);
                true
            }
            KeyCode::Char('4') => {
                self.select_range(TimeRange::D30);
                true
            }
            KeyCode::Char('5') => {
                self.select_range(TimeRange::M6);
                true
            }
            KeyCode::Char('l') | KeyCode::Char('L') => {
                if self.live_mode {
                    self.live_mode = false;
                    self.reload_history();
                } else {
                    self.enter_live();
                }
                true
            }
            KeyCode::Char('c') | KeyCode::Char('C') => {
                self.select_metric(ChartMetric::Cpu)
            }
            KeyCode::Char('m') | KeyCode::Char('M') => {
                self.select_metric(ChartMetric::Mem)
            }
            KeyCode::Char('d') | KeyCode::Char('D') => {
                self.select_metric(ChartMetric::Disk)
            }
            KeyCode::Char('n') | KeyCode::Char('N') => {
                self.select_metric(ChartMetric::Net)
            }
            KeyCode::Tab => {
                self.metric = self.metric.next();
                true
            }
            KeyCode::BackTab => {
                self.metric = self.metric.prev();
                true
            }
            KeyCode::Char('p') | KeyCode::Char('P') if !self.live_mode => {
                self.agg_mode = self.agg_mode.toggle();
                true
            }
            _ => false,
        }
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
        let _ = disable_raw_mode();
        let _ =
            execute!(self.terminal.backend_mut(), Show, LeaveAlternateScreen);
        let _ = self.terminal.show_cursor();
    }
}

pub fn run_tui(
    db_path: &Path,
    initial_range: Option<TimeRange>,
    iface_override: Option<String>,
    _threshold: f64,
    use_utc: bool,
) -> Result<(), String> {
    let mut app = App::new(
        db_path.to_path_buf(),
        initial_range,
        iface_override,
        use_utc,
    );
    if let Some(err) = app.fatal_error.take() {
        return Err(err);
    }

    let mut guard = TerminalGuard::enter()
        .map_err(|e| format!("failed to initialize terminal: {e}"))?;

    let loop_res = run_event_loop(&mut guard.terminal, &mut app);
    drop(guard);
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
    let mut dirty = true;
    while !app.should_quit {
        if app.poll_live() {
            if app.should_quit {
                break;
            }
            dirty = true;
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
                Event::Resize(_, _) => {
                    app.needs_clear = true;
                    dirty = true;
                }
                _ => {}
            }
        }
    }
    Ok(())
}

pub fn draw_ui(f: &mut Frame<'_>, app: &App) {
    let area = f.area();
    let live_win = live_window_secs(area.width);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(4),
            Constraint::Length(5),
            Constraint::Min(4),
        ])
        .split(area);

    draw_header(f, chunks[0], app);
    draw_cards(f, chunks[1], app, live_win);
    draw_chart(f, chunks[2], app, live_win);
}

fn visible_live_points(
    app: &App,
    window_secs: usize,
) -> (f64, Vec<&LivePoint>) {
    let latest_ts = app
        .live_points
        .back()
        .map(|p| p.ts)
        .unwrap_or_else(|| Utc::now().timestamp() as f64);
    let cutoff = latest_ts - window_secs as f64;
    let pts: Vec<&LivePoint> =
        app.live_points.iter().filter(|p| p.ts >= cutoff).collect();
    (latest_ts, pts)
}

fn draw_header(f: &mut Frame<'_>, area: Rect, app: &App) {
    let ranges = [
        ('1', TimeRange::H1),
        ('2', TimeRange::H24),
        ('3', TimeRange::D7),
        ('4', TimeRange::D30),
        ('5', TimeRange::M6),
    ];

    let pad = app.host.len().max(5);
    let inactive_tab = Style::default().fg(Color::White);
    let live_span = if app.live_mode {
        Span::styled(
            "[0:live]",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD | Modifier::REVERSED),
        )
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

    for (key, r) in &ranges {
        line1.push(Span::raw(" "));
        let active = !app.live_mode && app.range == *r;
        let label = format!("[{key}:{}]", r.label());
        let style = if active {
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD | Modifier::REVERSED)
        } else {
            inactive_tab
        };
        line1.push(Span::styled(label, style));
    }

    let (load_str, tcp_str) = if app.live_mode {
        match app.live_points.back() {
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
    if let Some(disk) = app.live_extras.root_disk {
        parts.push(format!(
            "Rootfs: {:.0}% ({} avail)",
            disk.used_pct,
            format_mem_total(disk.avail_bytes)
        ));
    }
    if let Some(zram) = app.live_extras.zram_ratio {
        parts.push(format!("zram: {zram:.1}x"));
    }

    let line2 = vec![
        Span::raw(format!("{:<pad$} | ", app.host)),
        Span::raw(parts.join(" | ")),
    ];

    let header = Paragraph::new(vec![Line::from(line1), Line::from(line2)])
        .block(Block::default().borders(Borders::ALL));
    f.render_widget(header, area);
}

fn draw_cards(f: &mut Frame<'_>, area: Rect, app: &App, live_win: usize) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Ratio(1, 6),
            Constraint::Ratio(1, 6),
            Constraint::Ratio(1, 6),
            Constraint::Ratio(1, 6),
            Constraint::Ratio(1, 6),
            Constraint::Ratio(1, 6),
        ])
        .split(area);

    if app.live_mode {
        draw_live_cards(f, &cols, app, live_win);
        return;
    }

    let s = &app.summary;

    // Card 1: CPU
    let cpu_lines = vec![
        Line::from(format!("P95:  {:>5.1}%", s.cpu.p95)),
        Line::from(format!("Mean: {:>5.1}%", s.cpu.mean)),
        Line::from(format!("St:   {:>5.1}%", s.steal.p95)),
    ];
    f.render_widget(
        Paragraph::new(cpu_lines).block(
            Block::default()
                .borders(Borders::ALL)
                .title(cpu_card_title(app.cpu_cores, cols[0].width)),
        ),
        cols[0],
    );

    // Card 2: Mem / Swap
    let mem_lines = vec![
        Line::from(format!("P95:  {:>5.1}%", s.mem.p95)),
        Line::from(format!("Mean: {:>5.1}%", s.mem.mean)),
        Line::from(format!("Swap: {:>5.1}%", s.swap.p95)),
    ];
    f.render_widget(
        Paragraph::new(mem_lines).block(
            Block::default().borders(Borders::ALL).title(mem_card_title(
                app.mem_total_bytes,
                app.swap_total_bytes,
                cols[1].width,
            )),
        ),
        cols[1],
    );

    // Card 3: Disk Read
    let dr_lines = vec![
        Line::from(format!(
            "P95:   {}",
            format_bytes_rate(s.disk_read_bps.p95)
        )),
        Line::from(format!(
            "Mean:  {}",
            format_bytes_rate(s.disk_read_bps.mean)
        )),
        Line::from(format!(
            "Total: {}",
            format_bytes_iec(s.total_disk_read_bytes)
        )),
    ];
    f.render_widget(
        Paragraph::new(dr_lines)
            .block(Block::default().borders(Borders::ALL).title("Disk Read")),
        cols[2],
    );

    // Card 4: Disk Write
    let dw_lines = vec![
        Line::from(format!(
            "P95:   {}",
            format_bytes_rate(s.disk_write_bps.p95)
        )),
        Line::from(format!(
            "Mean:  {}",
            format_bytes_rate(s.disk_write_bps.mean)
        )),
        Line::from(format!(
            "Total: {}",
            format_bytes_iec(s.total_disk_write_bytes)
        )),
    ];
    f.render_widget(
        Paragraph::new(dw_lines)
            .block(Block::default().borders(Borders::ALL).title("Disk Write")),
        cols[3],
    );

    // Card 5: NIC RX
    let rx_lines = vec![
        Line::from(format!("P95:   {}", format_rate_bps(s.rx_bps.p95))),
        Line::from(format!("Mean:  {}", format_rate_bps(s.rx_bps.mean))),
        Line::from(format!("Total: {}", format_bytes_iec(s.total_rx_bytes))),
    ];
    f.render_widget(
        Paragraph::new(rx_lines).block(
            Block::default()
                .borders(Borders::ALL)
                .title(nic_card_title("NIC RX", &app.iface)),
        ),
        cols[4],
    );

    // Card 6: NIC TX
    let tx_lines = vec![
        Line::from(format!("P95:   {}", format_rate_bps(s.tx_bps.p95))),
        Line::from(format!("Mean:  {}", format_rate_bps(s.tx_bps.mean))),
        Line::from(format!("Total: {}", format_bytes_iec(s.total_tx_bytes))),
    ];
    f.render_widget(
        Paragraph::new(tx_lines).block(
            Block::default()
                .borders(Borders::ALL)
                .title(nic_card_title("NIC TX", &app.iface)),
        ),
        cols[5],
    );
}

fn draw_live_cards(
    f: &mut Frame<'_>,
    cols: &[Rect],
    app: &App,
    live_win: usize,
) {
    let (_, vis) = visible_live_points(app, live_win);
    let last = vis.last().copied();
    let cpu_peak = vis.iter().map(|p| p.cpu).fold(0.0_f64, f64::max);
    let mem_peak = vis.iter().map(|p| p.mem).fold(0.0_f64, f64::max);
    let dr_peak = vis.iter().map(|p| p.disk_read_bps).fold(0.0_f64, f64::max);
    let dw_peak = vis.iter().map(|p| p.disk_write_bps).fold(0.0_f64, f64::max);
    let rx_peak = vis.iter().map(|p| p.rx_bps).fold(0.0_f64, f64::max);
    let tx_peak = vis.iter().map(|p| p.tx_bps).fold(0.0_f64, f64::max);

    let (boot_dr, boot_dw, boot_rx, boot_tx) = match &app.live_prev {
        Some((snap, _)) => (
            snap.disk.read_bytes,
            snap.disk.write_bytes,
            snap.net.rx_bytes,
            snap.net.tx_bytes,
        ),
        None => (0, 0, 0, 0),
    };

    let cpu_now = last.map(|p| p.cpu).unwrap_or(0.0);
    let stl_now = last.map(|p| p.steal).unwrap_or(0.0);
    let cpu_lines = vec![
        Line::from(format!("CPU:  {:>5.1}%", cpu_now)),
        Line::from(format!("Peak: {:>5.1}%", cpu_peak)),
        Line::from(format!("St:   {:>5.1}%", stl_now)),
    ];
    f.render_widget(
        Paragraph::new(cpu_lines).block(
            Block::default()
                .borders(Borders::ALL)
                .title(cpu_card_title(app.cpu_cores, cols[0].width)),
        ),
        cols[0],
    );

    let mem_now = last.map(|p| p.mem).unwrap_or(0.0);
    let swap_now = last.map(|p| p.swap).unwrap_or(0.0);
    let mem_lines = vec![
        Line::from(format!("Mem:  {:>5.1}%", mem_now)),
        Line::from(format!("Swap: {:>5.1}%", swap_now)),
        Line::from(format!("Peak: {:>5.1}%", mem_peak)),
    ];
    f.render_widget(
        Paragraph::new(mem_lines).block(
            Block::default().borders(Borders::ALL).title(mem_card_title(
                app.mem_total_bytes,
                app.swap_total_bytes,
                cols[1].width,
            )),
        ),
        cols[1],
    );

    let dr_now = last.map(|p| p.disk_read_bps).unwrap_or(0.0);
    let dr_lines = vec![
        Line::from(format!("Now:   {}", format_bytes_rate(dr_now))),
        Line::from(format!("Peak:  {}", format_bytes_rate(dr_peak))),
        Line::from(format!("Total: {}", format_bytes_iec(boot_dr))),
    ];
    f.render_widget(
        Paragraph::new(dr_lines)
            .block(Block::default().borders(Borders::ALL).title("Disk Read")),
        cols[2],
    );

    let dw_now = last.map(|p| p.disk_write_bps).unwrap_or(0.0);
    let dw_lines = vec![
        Line::from(format!("Now:   {}", format_bytes_rate(dw_now))),
        Line::from(format!("Peak:  {}", format_bytes_rate(dw_peak))),
        Line::from(format!("Total: {}", format_bytes_iec(boot_dw))),
    ];
    f.render_widget(
        Paragraph::new(dw_lines)
            .block(Block::default().borders(Borders::ALL).title("Disk Write")),
        cols[3],
    );

    let rx_now = last.map(|p| p.rx_bps).unwrap_or(0.0);
    let rx_lines = vec![
        Line::from(format!("Now:   {}", format_rate_bps(rx_now))),
        Line::from(format!("Peak:  {}", format_rate_bps(rx_peak))),
        Line::from(format!("Total: {}", format_bytes_iec(boot_rx))),
    ];
    f.render_widget(
        Paragraph::new(rx_lines).block(
            Block::default()
                .borders(Borders::ALL)
                .title(nic_card_title("NIC RX", &app.iface)),
        ),
        cols[4],
    );

    let tx_now = last.map(|p| p.tx_bps).unwrap_or(0.0);
    let tx_lines = vec![
        Line::from(format!("Now:   {}", format_rate_bps(tx_now))),
        Line::from(format!("Peak:  {}", format_rate_bps(tx_peak))),
        Line::from(format!("Total: {}", format_bytes_iec(boot_tx))),
    ];
    f.render_widget(
        Paragraph::new(tx_lines).block(
            Block::default()
                .borders(Borders::ALL)
                .title(nic_card_title("NIC TX", &app.iface)),
        ),
        cols[5],
    );
}

fn draw_chart(f: &mut Frame<'_>, area: Rect, app: &App, live_win: usize) {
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
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD | Modifier::REVERSED)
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
    spans.push(Span::raw(" "));
    let title = Line::from(spans);

    if app.live_mode {
        draw_live_chart(f, area, app, title, live_win);
    } else {
        draw_history_chart(f, area, app, title);
    }
}

fn draw_live_chart(
    f: &mut Frame<'_>,
    area: Rect,
    app: &App,
    title: Line<'static>,
    live_win: usize,
) {
    let block = Block::default().borders(Borders::ALL).title(title);
    let (latest_ts, vis) = visible_live_points(app, live_win);
    if vis.is_empty() {
        let msg = Paragraph::new("Collecting live samples (1s interval)...")
            .style(Style::default().fg(Color::DarkGray))
            .block(block);
        f.render_widget(msg, area);
        return;
    }

    let x_min = latest_ts - live_win as f64;
    let x_max = latest_ts;
    let x_bounds = [x_min, x_max];
    let x_labels = build_live_x_labels(
        x_min.round() as i64,
        x_max.round() as i64,
        app.use_utc,
        area.width,
    );
    let series_graph = if vis.len() == 1 {
        GraphType::Scatter
    } else {
        GraphType::Line
    };
    let series_marker = if vis.len() == 1 {
        Marker::Dot
    } else {
        Marker::Braille
    };

    match app.metric {
        ChartMetric::Cpu => {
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
                vis.iter().map(|p| (p.ts, p.cpu)).collect();
            let core_count = vis
                .iter()
                .map(|p| p.per_core_cpu.len())
                .max()
                .unwrap_or(0)
                .min(MAX_CHART_CORES);
            struct CoreSeries {
                name: String,
                color: Color,
                pts: Vec<(f64, f64)>,
            }
            let core_series: Vec<CoreSeries> = (0..core_count)
                .map(|idx| CoreSeries {
                    name: format!("cpu{idx}%"),
                    color: CORE_COLORS[idx],
                    pts: vis
                        .iter()
                        .filter_map(|p| {
                            p.per_core_cpu.get(idx).map(|&v| (p.ts, v))
                        })
                        .collect(),
                })
                .collect();

            let mut datasets = Vec::with_capacity(1 + core_series.len());
            for s in &core_series {
                datasets.push(
                    Dataset::default()
                        .name(s.name.as_str())
                        .marker(series_marker)
                        .graph_type(series_graph)
                        .style(Style::default().fg(s.color))
                        .data(&s.pts),
                );
            }
            datasets.push(
                Dataset::default()
                    .name("CPU%")
                    .marker(series_marker)
                    .graph_type(series_graph)
                    .style(Style::default().fg(Color::Cyan))
                    .data(&agg_data),
            );

            render_chart(
                f,
                area,
                block,
                datasets,
                x_bounds,
                x_labels,
                [0.0, 100.0],
                pct_y_labels(area.height),
            );
        }
        ChartMetric::Mem => {
            let mem_data: Vec<(f64, f64)> =
                vis.iter().map(|p| (p.ts, p.mem)).collect();
            let swap_data: Vec<(f64, f64)> =
                vis.iter().map(|p| (p.ts, p.swap)).collect();
            render_chart(
                f,
                area,
                block,
                vec![
                    Dataset::default()
                        .name("Mem%")
                        .marker(series_marker)
                        .graph_type(series_graph)
                        .style(Style::default().fg(Color::Green))
                        .data(&mem_data),
                    Dataset::default()
                        .name("Swap%")
                        .marker(series_marker)
                        .graph_type(series_graph)
                        .style(Style::default().fg(Color::Magenta))
                        .data(&swap_data),
                ],
                x_bounds,
                x_labels,
                [0.0, 100.0],
                pct_y_labels(area.height),
            );
        }
        ChartMetric::Disk => {
            let max_bps = vis
                .iter()
                .map(|p| p.disk_read_bps.max(p.disk_write_bps))
                .fold(0.0_f64, f64::max);
            let (scale, unit) = bytes_rate_unit_scale(max_bps);
            let r_data: Vec<(f64, f64)> = vis
                .iter()
                .map(|p| (p.ts, p.disk_read_bps / scale))
                .collect();
            let w_data: Vec<(f64, f64)> = vis
                .iter()
                .map(|p| (p.ts, p.disk_write_bps / scale))
                .collect();
            let y_max = net_y_max(max_bps / scale);
            render_chart(
                f,
                area,
                block,
                vec![
                    Dataset::default()
                        .name("Read")
                        .marker(series_marker)
                        .graph_type(series_graph)
                        .style(Style::default().fg(Color::Cyan))
                        .data(&r_data),
                    Dataset::default()
                        .name("Write")
                        .marker(series_marker)
                        .graph_type(series_graph)
                        .style(Style::default().fg(Color::Yellow))
                        .data(&w_data),
                ],
                x_bounds,
                x_labels,
                [0.0, y_max],
                net_y_labels(y_max, unit, area.height),
            );
        }
        ChartMetric::Net => {
            let max_bps = vis
                .iter()
                .map(|p| p.rx_bps.max(p.tx_bps))
                .fold(0.0_f64, f64::max);
            let (scale, unit) = rate_unit_scale(max_bps);
            let rx_data: Vec<(f64, f64)> =
                vis.iter().map(|p| (p.ts, p.rx_bps / scale)).collect();
            let tx_data: Vec<(f64, f64)> =
                vis.iter().map(|p| (p.ts, p.tx_bps / scale)).collect();
            let y_max = net_y_max(max_bps / scale);
            render_chart(
                f,
                area,
                block,
                vec![
                    Dataset::default()
                        .name("RX")
                        .marker(series_marker)
                        .graph_type(series_graph)
                        .style(Style::default().fg(Color::Cyan))
                        .data(&rx_data),
                    Dataset::default()
                        .name("TX")
                        .marker(series_marker)
                        .graph_type(series_graph)
                        .style(Style::default().fg(Color::Yellow))
                        .data(&tx_data),
                ],
                x_bounds,
                x_labels,
                [0.0, y_max],
                net_y_labels(y_max, unit, area.height),
            );
        }
    }
}

fn draw_history_chart(
    f: &mut Frame<'_>,
    area: Rect,
    app: &App,
    title: Line<'static>,
) {
    let block = Block::default().borders(Borders::ALL).title(title);
    let max_buckets = area.width.saturating_sub(10).max(8) as usize;
    // Metric switches and redraws reuse the series; only range/agg/width
    // changes or a reload recompute it.
    let key = (
        app.range,
        app.agg_mode,
        max_buckets,
        app.window_start_ts,
        app.window_end_ts,
        app.samples.len(),
        app.use_utc,
    );
    let mut cache = app.chart_cache.borrow_mut();
    if cache.as_ref().map(|(k, _)| k) != Some(&key) {
        let pts = build_chart_series(
            &app.samples,
            app.range,
            app.agg_mode,
            app.window_start_ts,
            app.window_end_ts,
            max_buckets,
            app.use_utc,
        );
        *cache = Some((key, pts));
    }
    let points = &cache.as_ref().expect("chart cache filled").1;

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
    let x_bounds = [x_min, x_max];
    let x_labels = build_time_x_labels(
        x_min as i64,
        x_max as i64,
        app.range,
        app.use_utc,
        area.width,
    );
    let series_graph = if points.len() == 1 {
        GraphType::Scatter
    } else {
        GraphType::Line
    };
    let series_marker = if points.len() == 1 {
        Marker::Dot
    } else {
        Marker::Braille
    };

    match app.metric {
        ChartMetric::Cpu => {
            let data: Vec<(f64, f64)> =
                points.iter().map(|p| (p.x, p.cpu)).collect();
            render_chart(
                f,
                area,
                block,
                vec![Dataset::default()
                    .name("CPU%")
                    .marker(series_marker)
                    .graph_type(series_graph)
                    .style(Style::default().fg(Color::Cyan))
                    .data(&data)],
                x_bounds,
                x_labels,
                [0.0, 100.0],
                pct_y_labels(area.height),
            );
        }
        ChartMetric::Mem => {
            let mem_data: Vec<(f64, f64)> =
                points.iter().map(|p| (p.x, p.mem)).collect();
            let swap_data: Vec<(f64, f64)> =
                points.iter().map(|p| (p.x, p.swap)).collect();
            render_chart(
                f,
                area,
                block,
                vec![
                    Dataset::default()
                        .name("Mem%")
                        .marker(series_marker)
                        .graph_type(series_graph)
                        .style(Style::default().fg(Color::Green))
                        .data(&mem_data),
                    Dataset::default()
                        .name("Swap%")
                        .marker(series_marker)
                        .graph_type(series_graph)
                        .style(Style::default().fg(Color::Magenta))
                        .data(&swap_data),
                ],
                x_bounds,
                x_labels,
                [0.0, 100.0],
                pct_y_labels(area.height),
            );
        }
        ChartMetric::Disk => {
            let max_bps = points
                .iter()
                .map(|p| p.disk_read_bps.max(p.disk_write_bps))
                .fold(0.0_f64, f64::max);
            let (scale, unit) = bytes_rate_unit_scale(max_bps);
            let r_data: Vec<(f64, f64)> = points
                .iter()
                .map(|p| (p.x, p.disk_read_bps / scale))
                .collect();
            let w_data: Vec<(f64, f64)> = points
                .iter()
                .map(|p| (p.x, p.disk_write_bps / scale))
                .collect();
            let y_max = net_y_max(max_bps / scale);
            render_chart(
                f,
                area,
                block,
                vec![
                    Dataset::default()
                        .name("Read")
                        .marker(series_marker)
                        .graph_type(series_graph)
                        .style(Style::default().fg(Color::Cyan))
                        .data(&r_data),
                    Dataset::default()
                        .name("Write")
                        .marker(series_marker)
                        .graph_type(series_graph)
                        .style(Style::default().fg(Color::Yellow))
                        .data(&w_data),
                ],
                x_bounds,
                x_labels,
                [0.0, y_max],
                net_y_labels(y_max, unit, area.height),
            );
        }
        ChartMetric::Net => {
            let max_bps = points
                .iter()
                .map(|p| p.rx_bps.max(p.tx_bps))
                .fold(0.0_f64, f64::max);
            let (scale, unit) = rate_unit_scale(max_bps);
            let rx_data: Vec<(f64, f64)> =
                points.iter().map(|p| (p.x, p.rx_bps / scale)).collect();
            let tx_data: Vec<(f64, f64)> =
                points.iter().map(|p| (p.x, p.tx_bps / scale)).collect();
            let y_max = net_y_max(max_bps / scale);
            render_chart(
                f,
                area,
                block,
                vec![
                    Dataset::default()
                        .name("RX")
                        .marker(series_marker)
                        .graph_type(series_graph)
                        .style(Style::default().fg(Color::Cyan))
                        .data(&rx_data),
                    Dataset::default()
                        .name("TX")
                        .marker(series_marker)
                        .graph_type(series_graph)
                        .style(Style::default().fg(Color::Yellow))
                        .data(&tx_data),
                ],
                x_bounds,
                x_labels,
                [0.0, y_max],
                net_y_labels(y_max, unit, area.height),
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_chart(
    f: &mut Frame<'_>,
    area: Rect,
    block: Block<'_>,
    datasets: Vec<Dataset<'_>>,
    x_bounds: [f64; 2],
    x_labels: Vec<Span<'static>>,
    y_bounds: [f64; 2],
    y_labels: Vec<Span<'static>>,
) {
    let grid_pts = build_grid_points(
        x_bounds,
        y_bounds,
        x_labels.len(),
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
        .block(block)
        .x_axis(
            Axis::default()
                .style(Style::default().fg(Color::Gray))
                .bounds(x_bounds)
                .labels(x_labels),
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

fn build_live_x_labels(
    start_ts: i64,
    end_ts: i64,
    use_utc: bool,
    width: u16,
) -> Vec<Span<'static>> {
    let count = if width >= 70 { 5 } else { 3 };
    let span = (end_ts - start_ts).max(1) as f64;
    (0..count)
        .map(|i| {
            let ts = start_ts
                + ((i as f64 / (count - 1) as f64) * span).round() as i64;
            Span::raw(format_live_ts(ts, use_utc))
        })
        .collect()
}

fn build_time_x_labels(
    start_ts: i64,
    end_ts: i64,
    range: TimeRange,
    use_utc: bool,
    width: u16,
) -> Vec<Span<'static>> {
    let count = if width >= 100 {
        6
    } else if width >= 70 {
        5
    } else {
        3
    };
    let span = (end_ts - start_ts).max(1) as f64;
    (0..count)
        .map(|i| {
            let ts = start_ts
                + ((i as f64 / (count - 1) as f64) * span).round() as i64;
            Span::raw(format_axis_ts(ts, range, use_utc))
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
            use_utc: true,
            metric: ChartMetric::Cpu,
            agg_mode: AggMode::P95,
            live_mode: false,
            samples,
            summary,
            window_start_ts: now - TimeRange::D7.duration_secs(),
            window_end_ts: now,
            live_points: VecDeque::new(),
            live_prev: None,
            live_extras: LiveExtras {
                root_disk: Some(crate::sampler::RootDiskInfo {
                    used_pct: 8.0,
                    avail_bytes: 41 * 1024 * 1024 * 1024,
                }),
                uptime_secs: Some(90_000.0),
                zram_ratio: Some(3.2),
            },
            last_live_tick: Instant::now(),
            last_extras_tick: Instant::now(),
            reader: None,
            chart_cache: RefCell::new(None),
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
                terminal.draw(|f| draw_ui(f, &app)).unwrap();
            }
        }
    }

    #[test]
    fn test_draw_live_mode_and_key_navigation() {
        let mut app = sample_app();
        app.live_mode = true;
        app.live_points.push_back(LivePoint {
            ts: 1_704_672_000.0,
            cpu: 28.5,
            per_core_cpu: vec![40.0, 17.0],
            steal: 1.0,
            mem: 31.2,
            swap: 2.0,
            load1: 0.42,
            tcp_conns: 33,
            rx_bps: 5_000_000.0,
            tx_bps: 2_500_000.0,
            disk_read_bps: 204_800.0,
            disk_write_bps: 102_400.0,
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
            terminal.draw(|f| draw_ui(f, &app)).unwrap();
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
        app.handle_key(KeyCode::Char('q'), KeyModifiers::NONE);
        assert!(app.should_quit);
    }

    #[test]
    fn test_live_window_scales_with_width() {
        assert_eq!(live_window_secs(40), 60);
        assert_eq!(live_window_secs(80), 120);
        assert_eq!(live_window_secs(120), 240);
        assert_eq!(live_window_secs(185), 360);
        assert_eq!(live_window_secs(600), LIVE_MAX_CAPACITY);
    }

    #[test]
    fn test_missing_db_sets_fatal_error_and_quits() {
        let app = App::new(
            PathBuf::from("/nonexistent/argus_missing_99999.db"),
            Some(TimeRange::D7),
            Some("eth0".to_string()),
            true,
        );
        assert!(app.should_quit);
        let err = app.fatal_error.expect("expected fatal_error");
        assert!(err.contains("not found"));
        assert!(err.contains("Fix:"));
    }
}
