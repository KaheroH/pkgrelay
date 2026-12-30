//! `pkgrelay tui`: a client of the daemon's control socket.
//!
//! Three views share one cursor and zoom left to right: upstreams (row 0 is every upstream) ›
//! that scope's recent requests › the selected request. Below 120 columns only the focused view
//! is drawn, and ←/→ step along the same zoom. `F` swaps in the flow view of the TUI's own
//! telemetry (the daemon's is `pkgrelay serve --flow`).
//!
//! Keys: ←/→ (h/i or h/l) focus, ↑/↓ (e/n or k/j) move, `c` check upstreams, `r` reload tokens,
//! `p` purge the selected request's package from the cache, `P` purge the whole cache, `F` flow,
//! `q` quit.

mod poll;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use chrono::{Local, Utc};
use flowmap::palette as pal;
use ratatui::Frame;
use ratatui::crossterm::event::{self, Event as TermEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Cell, List, ListItem, ListState, Paragraph, Row, Table, TableState, Wrap};
use tokio::sync::mpsc;
use tracing::{debug, info, instrument};

use crate::control::{Command, RequestRecord, Status, UpstreamStatus};

pub enum Event {
    Key(KeyEvent),
    Resize,
    Status(Result<Box<Status>, String>),
    ActionDone(String),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Pane {
    Upstreams,
    Requests,
    Detail,
}

impl Pane {
    fn left(self) -> Self {
        match self {
            Self::Upstreams | Self::Requests => Self::Upstreams,
            Self::Detail => Self::Requests,
        }
    }
    fn right(self) -> Self {
        match self {
            Self::Upstreams => Self::Requests,
            Self::Requests | Self::Detail => Self::Detail,
        }
    }
}

struct App {
    socket: PathBuf,
    status: Option<Box<Status>>,
    conn_error: Option<String>,
    message: Option<String>,
    focus: Pane,
    /// 0 = every upstream, n = upstreams[n-1].
    upstream_idx: usize,
    upstream_state: ListState,
    /// The selected request, kept by identity so new rows don't move the cursor.
    selected_req: Option<(chrono::DateTime<Utc>, String)>,
    req_state: TableState,
    flow: Option<flowmap::FlowView>,
    flow_open: bool,
}

const WIDE: u16 = 120;

impl App {
    fn upstreams(&self) -> &[UpstreamStatus] {
        self.status.as_ref().map_or(&[], |s| s.upstreams.as_slice())
    }

    fn scope(&self) -> Option<&str> {
        (self.upstream_idx > 0)
            .then(|| self.upstreams().get(self.upstream_idx - 1).map(|u| u.name.as_str()))
            .flatten()
    }

    fn requests(&self) -> Vec<&RequestRecord> {
        let Some(s) = &self.status else { return Vec::new() };
        let scope = self.scope();
        s.recent
            .iter()
            .filter(|r| scope.is_none_or(|u| r.upstream.as_deref() == Some(u)))
            .collect()
    }

    fn selected_index(&self, reqs: &[&RequestRecord]) -> Option<usize> {
        if reqs.is_empty() {
            return None;
        }
        let i = self
            .selected_req
            .as_ref()
            .and_then(|(at, tid)| reqs.iter().position(|r| r.at == *at && &r.trace_id == tid))
            .unwrap_or(0);
        Some(i)
    }

    fn move_request(&mut self, delta: isize) {
        let reqs = self.requests();
        let Some(cur) = self.selected_index(&reqs) else { return };
        let next = (cur as isize + delta).clamp(0, reqs.len() as isize - 1) as usize;
        let r = reqs[next];
        self.selected_req = Some((r.at, r.trace_id.clone()));
    }

    fn move_upstream(&mut self, delta: isize) {
        let max = self.upstreams().len();
        self.upstream_idx = (self.upstream_idx as isize + delta).clamp(0, max as isize) as usize;
        self.selected_req = None;
    }

    fn selected_request(&self) -> Option<RequestRecord> {
        let reqs = self.requests();
        self.selected_index(&reqs).map(|i| reqs[i].clone())
    }
}

#[instrument(skip(flow), fields(socket = %socket.display()))]
pub async fn run(socket: PathBuf, flow: flowmap::Flow) -> Result<()> {
    let (tx, mut rx) = mpsc::unbounded_channel::<Event>();
    // Terminal input on its own thread: crossterm's read blocks.
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            loop {
                match event::poll(Duration::from_millis(200)) {
                    Ok(true) => match event::read() {
                        Ok(TermEvent::Key(k)) if k.kind == KeyEventKind::Press => {
                            if tx.send(Event::Key(k)).is_err() {
                                return;
                            }
                        }
                        Ok(TermEvent::Resize(..)) => {
                            if tx.send(Event::Resize).is_err() {
                                return;
                            }
                        }
                        Ok(_) => {}
                        Err(_) => return,
                    },
                    Ok(false) => {}
                    Err(_) => return,
                }
            }
        });
    }
    poll::spawn_status_poller(socket.clone(), tx.clone());

    let mut app = App {
        socket,
        status: None,
        conn_error: None,
        message: None,
        focus: Pane::Requests,
        upstream_idx: 0,
        upstream_state: ListState::default(),
        selected_req: None,
        req_state: TableState::default(),
        flow: Some(flowmap::FlowView::new(flow)),
        flow_open: false,
    };
    info!("tui started");
    let mut terminal = ratatui::init();
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    let result: Result<()> = async {
        loop {
            terminal.draw(|f| draw(f, &mut app))?;
            let ev = tokio::select! {
                ev = rx.recv() => ev,
                _ = tick.tick() => continue, // redraw so the flow view and uptime stay live
            };
            match ev {
                None => return Ok(()),
                Some(Event::Key(k)) => {
                    if handle_key(&mut app, k, &tx) {
                        return Ok(());
                    }
                }
                Some(Event::Resize) => {}
                Some(Event::Status(Ok(s))) => {
                    app.status = Some(s);
                    app.conn_error = None;
                    app.upstream_idx = app.upstream_idx.min(app.upstreams().len());
                }
                Some(Event::Status(Err(e))) => app.conn_error = Some(e),
                Some(Event::ActionDone(m)) => app.message = Some(m),
            }
        }
    }
    .await;
    ratatui::restore();
    info!("tui stopped");
    result
}

/// Returns true to quit.
fn handle_key(app: &mut App, key: KeyEvent, tx: &mpsc::UnboundedSender<Event>) -> bool {
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        return true;
    }
    if app.flow_open {
        let used = app.flow.as_mut().is_some_and(|v| v.handle_key(key));
        if !used && matches!(key.code, KeyCode::Esc | KeyCode::Char('F') | KeyCode::Char('q')) {
            app.flow_open = false;
        }
        return false;
    }
    let trace = crate::telemetry::new_id();
    let _span = tracing::info_span!("key", trace_id = %trace, key = ?key.code).entered();
    match key.code {
        KeyCode::Char('q') => return true,
        KeyCode::Char('F') => app.flow_open = true,
        KeyCode::Left | KeyCode::Char('h') => app.focus = app.focus.left(),
        KeyCode::Right | KeyCode::Char('i') | KeyCode::Char('l') => app.focus = app.focus.right(),
        KeyCode::Up | KeyCode::Char('e') | KeyCode::Char('k') => match app.focus {
            Pane::Upstreams => app.move_upstream(-1),
            _ => app.move_request(-1),
        },
        KeyCode::Down | KeyCode::Char('n') | KeyCode::Char('j') => match app.focus {
            Pane::Upstreams => app.move_upstream(1),
            _ => app.move_request(1),
        },
        KeyCode::PageUp => app.move_request(-20),
        KeyCode::PageDown => app.move_request(20),
        KeyCode::Char('g') => app.selected_req = None,
        KeyCode::Char('c') => {
            app.message = Some("checking upstreams…".into());
            poll::spawn_action(app.socket.clone(), Command::CheckUpstreams, tx.clone());
        }
        KeyCode::Char('r') => {
            app.message = Some("reloading tokens…".into());
            poll::spawn_action(app.socket.clone(), Command::ReloadTokens, tx.clone());
        }
        KeyCode::Char('p') => match app.selected_request() {
            Some(r) if r.ecosystem.is_some() && !r.package.is_empty() => {
                let eco = r.ecosystem.clone().unwrap_or_default();
                let key_prefix = cache_prefix(&eco, &r.package);
                debug!(%eco, %key_prefix, "purging the selected package because p was pressed on it");
                app.message = Some(format!("purging {} …", r.package));
                poll::spawn_action(
                    app.socket.clone(),
                    Command::PurgeCache { ecosystem: Some(eco), key_prefix: Some(key_prefix) },
                    tx.clone(),
                );
            }
            _ => app.message = Some("select a request with a package to purge it".into()),
        },
        KeyCode::Char('P') => {
            app.message = Some("purging the whole cache…".into());
            poll::spawn_action(app.socket.clone(), Command::PurgeCache { ecosystem: None, key_prefix: None }, tx.clone());
        }
        _ => {}
    }
    false
}

/// The cache key prefix a package is stored under. Go keys are the case-encoded module path.
fn cache_prefix(ecosystem: &str, package: &str) -> String {
    match ecosystem {
        "go" => package
            .chars()
            .flat_map(|c| if c.is_ascii_uppercase() { vec!['!', c.to_ascii_lowercase()] } else { vec![c] })
            .collect(),
        _ => package.to_string(),
    }
}

fn block(title: &str, focused: bool) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(if focused { pal::ACCENT } else { pal::MUTED }))
        .title(Span::styled(format!(" {title} "), Style::new().fg(if focused { pal::FG_BRIGHT } else { pal::SUBTLE })))
        .style(Style::new().bg(pal::BG).fg(pal::FG))
}

fn draw(f: &mut Frame, app: &mut App) {
    let area = f.area();
    f.render_widget(Block::new().style(Style::new().bg(pal::BG)), area);
    if app.flow_open
        && let Some(v) = app.flow.as_mut()
    {
        v.render(f, area);
        return;
    }
    let [header, body, footer] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(5), Constraint::Length(1)]).areas(area);
    draw_header(f, header, app);
    draw_footer(f, footer, app);

    if area.width >= WIDE {
        let [a, b, c] =
            Layout::horizontal([Constraint::Percentage(28), Constraint::Percentage(44), Constraint::Percentage(28)])
                .areas(body);
        draw_upstreams(f, a, app);
        draw_requests(f, b, app);
        draw_detail(f, c, app);
    } else {
        match app.focus {
            Pane::Upstreams => draw_upstreams(f, body, app),
            Pane::Requests => draw_requests(f, body, app),
            Pane::Detail => draw_detail(f, body, app),
        }
    }
}

fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{n} B") } else { format!("{v:.1} {}", UNITS[u]) }
}

fn draw_header(f: &mut Frame, area: Rect, app: &App) {
    let mut spans = vec![Span::styled(" pkgrelay ", Style::new().fg(pal::BG).bg(pal::HIGHLIGHT).add_modifier(Modifier::BOLD))];
    match (&app.status, &app.conn_error) {
        (_, Some(e)) => spans.push(Span::styled(format!(" daemon unreachable: {e} "), Style::new().fg(pal::ERROR))),
        (Some(s), None) => {
            let up = Utc::now() - s.started_at;
            let mounts: Vec<String> = s.ecosystems.iter().map(|e| format!("{}→{}{}", e.name, s.listen, e.mount)).collect();
            spans.push(Span::styled(
                format!(
                    " v{}  up {}h{:02}m  {}  cache {} files {} ",
                    s.version,
                    up.num_hours(),
                    up.num_minutes() % 60,
                    mounts.join(" "),
                    s.cache.entries,
                    human_bytes(s.cache.bytes)
                ),
                Style::new().fg(pal::SUBTLE),
            ));
        }
        (None, None) => spans.push(Span::styled(" connecting… ", Style::new().fg(pal::SUBTLE))),
    }
    if let Some(m) = &app.message {
        spans.push(Span::styled(format!(" {m}"), Style::new().fg(pal::INFO)));
    }
    f.render_widget(Paragraph::new(Line::from(spans)).style(Style::new().bg(pal::SURFACE)), area);
}

fn draw_footer(f: &mut Frame, area: Rect, app: &App) {
    let keys = [
        ("←→", "focus"),
        ("↑↓", "move"),
        ("g", "newest"),
        ("c", "check"),
        ("r", "reload tokens"),
        ("p", "purge pkg"),
        ("P", "purge all"),
        ("F", "flow"),
        ("q", "quit"),
    ];
    let mut spans = Vec::new();
    for (k, d) in keys {
        spans.push(Span::styled(format!(" {k} "), Style::new().fg(pal::ACCENT)));
        spans.push(Span::styled(format!("{d} "), Style::new().fg(pal::MUTED)));
    }
    spans.push(Span::styled(format!("  {}", app.socket.display()), Style::new().fg(pal::MUTED)));
    f.render_widget(Paragraph::new(Line::from(spans)).style(Style::new().bg(pal::SURFACE)), area);
}

fn health_mark(u: &UpstreamStatus) -> Span<'static> {
    match (u.health.checked_at, u.health.ok) {
        (None, _) => Span::styled("○", Style::new().fg(pal::MUTED)),
        (Some(_), true) => Span::styled("●", Style::new().fg(pal::OK)),
        (Some(_), false) => Span::styled("●", Style::new().fg(pal::ERROR)),
    }
}

fn expiry_span(expires: Option<&str>) -> Span<'static> {
    let Some(d) = expires else { return Span::styled("no expiry", Style::new().fg(pal::MUTED)) };
    let today = Local::now().date_naive();
    match chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d") {
        Ok(date) if date < today => Span::styled(format!("expired {d}"), Style::new().fg(pal::ERROR)),
        Ok(date) if (date - today).num_days() <= 14 => {
            Span::styled(format!("expires {d} ({}d)", (date - today).num_days()), Style::new().fg(pal::WARN))
        }
        _ => Span::styled(format!("expires {d}"), Style::new().fg(pal::SUBTLE)),
    }
}

fn draw_upstreams(f: &mut Frame, area: Rect, app: &mut App) {
    let focused = app.focus == Pane::Upstreams;
    let ups = app.upstreams().to_vec();
    let [list_area, detail_area] = Layout::vertical([Constraint::Min(4), Constraint::Length(9)]).areas(area);

    let (tot_req, tot_err) = ups.iter().fold((0, 0), |(a, b), u| (a + u.requests, b + u.errors));
    let mut items = vec![ListItem::new(Line::from(vec![
        Span::styled("  all upstreams", Style::new().fg(pal::FG)),
        Span::styled(format!("  {tot_req} req  {tot_err} err"), Style::new().fg(pal::MUTED)),
    ]))];
    for u in &ups {
        items.push(ListItem::new(Line::from(vec![
            health_mark(u),
            Span::raw(" "),
            Span::styled(u.name.clone(), Style::new().fg(pal::FG_BRIGHT)),
            Span::styled(format!(" {} ", u.kind), Style::new().fg(pal::MUTED)),
            Span::styled(format!(" {} req", u.requests), Style::new().fg(pal::SUBTLE)),
            Span::styled(
                format!("  {} err", u.errors),
                Style::new().fg(if u.errors > 0 { pal::ERROR } else { pal::MUTED }),
            ),
        ])));
    }
    app.upstream_state.select(Some(app.upstream_idx));
    let list = List::new(items)
        .block(block("Upstreams", focused))
        .highlight_style(Style::new().bg(pal::SELECTION).add_modifier(Modifier::BOLD));
    f.render_stateful_widget(list, list_area, &mut app.upstream_state);

    let lines: Vec<Line> = match app.upstream_idx.checked_sub(1).and_then(|i| ups.get(i)) {
        None => vec![
            Line::from(Span::styled(format!("{} upstreams", ups.len()), Style::new().fg(pal::SUBTLE))),
            Line::from(Span::styled(
                format!("{} healthy", ups.iter().filter(|u| u.health.ok).count()),
                Style::new().fg(pal::OK),
            )),
            Line::from(Span::styled(
                format!("{} failing", ups.iter().filter(|u| u.health.checked_at.is_some() && !u.health.ok).count()),
                Style::new().fg(pal::ERROR),
            )),
        ],
        Some(u) => {
            let kv = |k: &str, v: String| {
                Line::from(vec![Span::styled(format!("{k:<9}"), Style::new().fg(pal::MUTED)), Span::raw(v)])
            };
            vec![
                kv("host", u.host.clone()),
                kv("token", u.token_source.clone()),
                kv("identity", u.health.identity.clone().unwrap_or_else(|| "-".into())),
                Line::from(vec![
                    Span::styled(format!("{:<9}", "expiry"), Style::new().fg(pal::MUTED)),
                    expiry_span(u.health.token_expires.as_deref()),
                ]),
                kv(
                    "checked",
                    u.health
                        .checked_at
                        .map_or_else(|| "never".into(), |t| t.with_timezone(&Local).format("%H:%M:%S").to_string()),
                ),
                kv("detail", u.health.detail.clone()),
            ]
        }
    };
    f.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: true }).block(block("Upstream", false)),
        detail_area,
    );
}

fn draw_requests(f: &mut Frame, area: Rect, app: &mut App) {
    let focused = app.focus == Pane::Requests;
    let title = match app.scope() {
        Some(u) => format!("Requests · {u}"),
        None => "Requests · all".to_string(),
    };
    let reqs = app.requests();
    let sel = app.selected_index(&reqs);
    let rows: Vec<Row> = reqs
        .iter()
        .map(|r| {
            let st = Style::new().fg(match r.status {
                200..=299 => pal::OK,
                404 => pal::WARN,
                _ => pal::ERROR,
            });
            let cache = match r.cache {
                Some(crate::ecosystem::CacheOutcome::Hit) => "hit",
                Some(crate::ecosystem::CacheOutcome::Miss) => "miss",
                Some(crate::ecosystem::CacheOutcome::Bypass) => "live",
                None => "-",
            };
            let what = if r.package.is_empty() { r.path.clone() } else { format!("{} {}", r.package, r.file) };
            Row::new(vec![
                Cell::from(r.at.with_timezone(&Local).format("%H:%M:%S").to_string()).style(Style::new().fg(pal::MUTED)),
                Cell::from(r.status.to_string()).style(st),
                Cell::from(cache).style(Style::new().fg(pal::SUBTLE)),
                Cell::from(format!("{}ms", r.duration_ms)).style(Style::new().fg(pal::SUBTLE)),
                Cell::from(what),
            ])
        })
        .collect();
    let count = rows.len();
    let table = Table::new(
        rows,
        [Constraint::Length(8), Constraint::Length(3), Constraint::Length(4), Constraint::Length(7), Constraint::Min(10)],
    )
    .header(Row::new(vec!["time", "st", "cache", "took", "package / file"]).style(Style::new().fg(pal::MUTED)))
    .block(block(&format!("{title} ({count})"), focused))
    .row_highlight_style(Style::new().bg(pal::SELECTION).add_modifier(Modifier::BOLD));
    app.req_state.select(sel);
    f.render_stateful_widget(table, area, &mut app.req_state);
}

fn draw_detail(f: &mut Frame, area: Rect, app: &App) {
    let focused = app.focus == Pane::Detail;
    let Some(r) = app.selected_request() else {
        f.render_widget(
            Paragraph::new(Span::styled("no requests yet", Style::new().fg(pal::MUTED))).block(block("Request", focused)),
            area,
        );
        return;
    };
    let kv = |k: &str, v: String| Line::from(vec![Span::styled(format!("{k:<10}"), Style::new().fg(pal::MUTED)), Span::raw(v)]);
    let mut lines = vec![
        kv("time", r.at.with_timezone(&Local).format("%Y-%m-%d %H:%M:%S%.3f").to_string()),
        kv("trace", r.trace_id.clone()),
        kv("status", r.status.to_string()),
        kv("path", r.path.clone()),
        kv("ecosystem", r.ecosystem.clone().unwrap_or_else(|| "-".into())),
        kv("package", if r.package.is_empty() { "-".into() } else { r.package.clone() }),
        kv("file", if r.file.is_empty() { "-".into() } else { r.file.clone() }),
        kv("upstream", r.upstream.clone().unwrap_or_else(|| "-".into())),
        kv("cache", r.cache.map_or_else(|| "-".into(), |c| format!("{c:?}").to_lowercase())),
        kv("took", format!("{} ms", r.duration_ms)),
        kv("size", human_bytes(r.bytes)),
    ];
    if let Some(e) = &r.error {
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled("error", Style::new().fg(pal::ERROR))));
        lines.push(Line::from(Span::styled(e.clone(), Style::new().fg(pal::FG_BRIGHT))));
    }
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }).block(block("Request", focused)), area);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_cache_prefix_is_case_encoded() {
        assert_eq!(cache_prefix("go", "github.com/BurntSushi/toml"), "github.com/!burnt!sushi/toml");
    }
}
