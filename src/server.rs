//! The daemon: package protocols over HTTP, the control socket, and background health checks.

use std::collections::{BTreeMap, VecDeque};
use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use tokio::io::{AsyncBufReadExt, AsyncReadExt as _, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, UnixListener, UnixStream};
use tokio::task::JoinSet;
use tracing::{Instrument as _, debug, error, field, info, info_span, instrument, warn};

use crate::cache::Cache;
use crate::config::Config;
use crate::control::{self, Command, EcosystemInfo, RequestRecord, Status, UpstreamStatus};
use crate::ecosystem::{Ecosystem, Note, go::Go};
use crate::telemetry;
use crate::upstream::{self, Health, Upstreams};

const RECENT_CAP: usize = 1000;
const STATUS_RECENT: usize = 500;

pub struct AppState {
    started_at: DateTime<Utc>,
    listen: String,
    log_dir: PathBuf,
    ecosystems: Vec<Arc<dyn Ecosystem>>,
    upstreams: Upstreams,
    cache: Arc<Cache>,
    recent: Mutex<VecDeque<RequestRecord>>,
    health: RwLock<BTreeMap<String, Health>>,
    /// Per upstream: (requests, errors) since start.
    counts: Mutex<BTreeMap<String, (u64, u64)>>,
}

pub async fn run(config_path: &Path, flow_view: bool) -> Result<()> {
    let config = Config::load(config_path)?;
    let log_dir = config.log_dir();
    let topo_upstreams: Vec<(String, String)> = config
        .upstreams
        .iter()
        .map(|u| (u.name.clone(), u.host().unwrap_or_default()))
        .collect();
    let (_guard, flow) = telemetry::init(&log_dir, "pkgrelay", &telemetry::daemon_topology(&topo_upstreams), !flow_view)?;
    info!(config = %config_path.display(), log_dir = %log_dir.display(), version = env!("CARGO_PKG_VERSION"), "starting");

    let upstreams = upstream::build(&config.upstreams)?;
    let cache = Arc::new(Cache::open(config.cache_dir()).context("opening cache")?);
    let mut ecosystems: Vec<Arc<dyn Ecosystem>> = Vec::new();
    if let Some(go) = &config.go {
        ecosystems.push(Arc::new(Go::new(go, upstreams.clone(), cache.clone())));
        info!(mount = %go.mount, routes = go.routes.len(), modules = go.modules.len(), "go ecosystem enabled");
    }
    if ecosystems.is_empty() {
        warn!("no ecosystem is configured; every package request will 404");
    }

    let state = Arc::new(AppState {
        started_at: Utc::now(),
        listen: config.listen.clone(),
        log_dir,
        ecosystems,
        upstreams,
        cache,
        recent: Mutex::new(VecDeque::with_capacity(RECENT_CAP)),
        health: RwLock::new(BTreeMap::new()),
        counts: Mutex::new(BTreeMap::new()),
    });

    let tcp = TcpListener::bind(&config.listen)
        .await
        .with_context(|| format!("binding {}", config.listen))?;
    let socket = config.socket();
    let unix = bind_socket(&socket)?;
    info!(listen = %config.listen, socket = %socket.display(), "listening");

    let app = axum::Router::new().fallback(http_handler).with_state(state.clone());
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let mut tasks = JoinSet::new();
    {
        let mut rx = stop_rx.clone();
        tasks.spawn(async move {
            let shutdown = async move {
                let _ = rx.wait_for(|s| *s).await;
            };
            if let Err(e) = axum::serve(tcp, app).with_graceful_shutdown(shutdown).await {
                error!(error = %e, "http server stopped");
            }
        });
    }
    tasks.spawn(control_loop(state.clone(), unix, stop_rx.clone()));
    tasks.spawn(health_loop(state.clone(), Duration::from_secs(config.health_interval_secs.max(30)), stop_rx));

    if flow_view {
        let viewer = tokio::task::spawn_blocking(move || run_flow_view(flow));
        tokio::select! {
            r = viewer => { r.context("flow view task")??; info!("flow view closed; shutting down"); }
            () = shutdown_signal() => info!("signal received; shutting down"),
        }
    } else {
        shutdown_signal().await;
        info!("signal received; shutting down");
    }
    let _ = stop_tx.send(true);
    while tasks.join_next().await.is_some() {}
    let _ = std::fs::remove_file(&socket);
    info!("stopped");
    Ok(())
}

async fn shutdown_signal() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

/// Bind the control socket, replacing a stale socket file but never any other kind of file.
fn bind_socket(path: &Path) -> Result<UnixListener> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_socket() {
            debug!(socket = %path.display(), "removing stale socket from a previous run");
            std::fs::remove_file(path)?;
        } else {
            anyhow::bail!("{} exists and is not a socket", path.display());
        }
    }
    let l = UnixListener::bind(path).with_context(|| format!("binding {}", path.display()))?;
    // Group members (the NixOS module's `tuiUsers`) may connect; others may not.
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660))?;
    Ok(l)
}

fn valid_trace_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

async fn http_handler(State(st): State<Arc<AppState>>, req: Request) -> Response {
    let trace_id = req
        .headers()
        .get("x-trace-id")
        .and_then(|v| v.to_str().ok())
        .filter(|s| valid_trace_id(s))
        .map_or_else(telemetry::new_id, str::to_string);
    let path = req.uri().path().to_string();
    let method = req.method().clone();
    let span = info_span!("request", trace_id = %trace_id, %method, %path, status = field::Empty, ecosystem = field::Empty);
    let tid = trace_id.clone();
    telemetry::TRACE
        .scope(tid, serve(st, method, path, trace_id).instrument(span))
        .await
}

async fn serve(st: Arc<AppState>, method: Method, path: String, trace_id: String) -> Response {
    let started = Instant::now();
    let mut note = Note::default();
    let eco = st
        .ecosystems
        .iter()
        .filter(|e| path == e.mount() || path.starts_with(&format!("{}/", e.mount())))
        .max_by_key(|e| e.mount().len())
        .cloned();
    let span = tracing::Span::current();
    let result = match (&method, &eco) {
        (m, _) if *m != Method::GET && *m != Method::HEAD => Err((405, "only GET and HEAD are served".to_string())),
        (_, None) => Err((404, format!("no ecosystem is mounted at {path}"))),
        (_, Some(e)) => {
            span.record("ecosystem", e.name());
            let rest = path[e.mount().len()..].trim_start_matches('/');
            e.handle(rest, &mut note).await.map_err(|err| (err.status(), err.to_string()))
        }
    };
    let duration_ms = started.elapsed().as_millis() as u64;
    let (status, bytes, error, response) = match result {
        Ok(served) => {
            let len = served.body.len() as u64;
            let mut resp = Response::new(if method == Method::HEAD { Body::empty() } else { Body::from(served.body) });
            resp.headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static(served.content_type));
            info!(status = 200, duration_ms, bytes = len, cache = ?note.cache, upstream = ?note.upstream, package = %note.package, file = %note.file, "served");
            (200, len, None, resp)
        }
        Err((status, msg)) => {
            let consequence = if status == 404 {
                "clients try their next source"
            } else {
                "clients stop with this error"
            };
            warn!(status, duration_ms, error = %msg, upstream = ?note.upstream, package = %note.package, file = %note.file, "request failed; {consequence}");
            let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            (status, 0, Some(msg.clone()), (code, format!("{msg}\n")).into_response())
        }
    };
    span.record("status", status);
    st.record(RequestRecord {
        at: Utc::now(),
        trace_id,
        ecosystem: eco.map(|e| e.name().to_string()),
        path,
        package: note.package,
        file: note.file,
        upstream: note.upstream,
        cache: note.cache,
        status,
        duration_ms,
        bytes,
        error,
    });
    response
}

impl AppState {
    fn record(&self, rec: RequestRecord) {
        if let Some(u) = &rec.upstream {
            let mut counts = self.counts.lock().expect("counts lock");
            let c = counts.entry(u.clone()).or_default();
            c.0 += 1;
            if rec.status >= 400 && rec.status != 404 {
                c.1 += 1;
            }
        }
        let mut recent = self.recent.lock().expect("recent lock");
        if recent.len() == RECENT_CAP {
            recent.pop_back();
        }
        recent.push_front(rec);
    }

    fn status(&self) -> Status {
        let health = self.health.read().expect("health lock").clone();
        let counts = self.counts.lock().expect("counts lock").clone();
        Status {
            version: env!("CARGO_PKG_VERSION").to_string(),
            started_at: self.started_at,
            listen: self.listen.clone(),
            cache_dir: self.cache.root().display().to_string(),
            log_dir: self.log_dir.display().to_string(),
            ecosystems: self
                .ecosystems
                .iter()
                .map(|e| EcosystemInfo { name: e.name().to_string(), mount: e.mount().to_string() })
                .collect(),
            upstreams: self
                .upstreams
                .values()
                .map(|u| {
                    let (requests, errors) = counts.get(u.name()).copied().unwrap_or_default();
                    UpstreamStatus {
                        name: u.name().to_string(),
                        kind: u.kind().to_string(),
                        host: u.host().to_string(),
                        token_source: u.token_source(),
                        health: health.get(u.name()).cloned().unwrap_or_default(),
                        requests,
                        errors,
                    }
                })
                .collect(),
            cache: self.cache.stats(),
            recent: self.recent.lock().expect("recent lock").iter().take(STATUS_RECENT).cloned().collect(),
        }
    }
}

#[instrument(skip(st))]
async fn check_upstreams(st: &Arc<AppState>) -> String {
    let mut set = JoinSet::new();
    for u in st.upstreams.values() {
        let u = u.clone();
        set.spawn(async move { (u.name().to_string(), u.health().await) }.in_current_span());
    }
    let mut parts = Vec::new();
    while let Some(Ok((name, h))) = set.join_next().await {
        parts.push(format!("{name}: {}", if h.ok { "ok" } else { "failing" }));
        st.health.write().expect("health lock").insert(name, h);
    }
    parts.sort();
    parts.join(", ")
}

async fn health_loop(st: Arc<AppState>, every: Duration, mut stop: tokio::sync::watch::Receiver<bool>) {
    loop {
        let trace_id = telemetry::new_id();
        let summary = check_upstreams(&st)
            .instrument(info_span!("health_check", trace_id = %trace_id, scheduled = true))
            .await;
        info!(%summary, next_in_secs = every.as_secs(), "scheduled health check done");
        tokio::select! {
            () = tokio::time::sleep(every) => {}
            _ = stop.wait_for(|s| *s) => return,
        }
    }
}

async fn control_loop(st: Arc<AppState>, listener: UnixListener, mut stop: tokio::sync::watch::Receiver<bool>) {
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => { tokio::spawn(handle_control(st.clone(), stream)); }
                Err(e) => warn!(error = %e, "control accept failed"),
            },
            _ = stop.wait_for(|s| *s) => return,
        }
    }
}

async fn handle_control(st: Arc<AppState>, stream: UnixStream) {
    let (r, mut w) = stream.into_split();
    let mut line = String::new();
    // A request is a few hundred bytes; cap it so a stray client can't make us buffer forever.
    let read = BufReader::new(r.take(64 * 1024)).read_line(&mut line).await;
    let resp = match read.map_err(|e| e.to_string()).and_then(|_| {
        serde_json::from_str::<control::Request>(&line).map_err(|e| format!("bad control request: {e}"))
    }) {
        Ok(req) => {
            let trace_id = if valid_trace_id(&req.trace_id) { req.trace_id.clone() } else { telemetry::new_id() };
            let span = info_span!("control", trace_id = %trace_id, cmd = req.cmd.name());
            telemetry::TRACE
                .scope(trace_id, execute(&st, req.cmd).instrument(span))
                .await
        }
        Err(message) => {
            warn!(%message, "rejected control request");
            control::Response::Error { message }
        }
    };
    let mut out = serde_json::to_string(&resp).unwrap_or_else(|e| format!(r#"{{"result":"error","message":"{e}"}}"#));
    out.push('\n');
    if let Err(e) = w.write_all(out.as_bytes()).await {
        debug!(error = %e, "control client went away before the response");
    }
}

async fn execute(st: &Arc<AppState>, cmd: Command) -> control::Response {
    match cmd {
        Command::Status => control::Response::Status(Box::new(st.status())),
        Command::CheckUpstreams => {
            let summary = check_upstreams(st).await;
            info!(%summary, "on-demand health check done");
            control::Response::Done { message: format!("checked: {summary}") }
        }
        Command::ReloadTokens => {
            let mut parts = Vec::new();
            for u in st.upstreams.values() {
                match u.reload_token().await {
                    Ok(()) => parts.push(format!("{}: reloaded", u.name())),
                    Err(e) => parts.push(format!("{}: {e}", u.name())),
                }
            }
            let summary = check_upstreams(st).await;
            info!(reload = %parts.join("; "), health = %summary, "tokens reloaded");
            control::Response::Done { message: format!("{} | health {summary}", parts.join("; ")) }
        }
        Command::PurgeCache { ecosystem, key_prefix } => {
            match st.cache.purge(ecosystem.as_deref(), key_prefix.as_deref()) {
                Ok(removed) => control::Response::Done {
                    message: format!("purged {} files, {} bytes", removed.entries, removed.bytes),
                },
                Err(message) => control::Response::Error { message },
            }
        }
    }
}

/// Draw the daemon's own flow view in this terminal until `q` or Ctrl-C.
fn run_flow_view(flow: flowmap::Flow) -> Result<()> {
    use ratatui::crossterm::event::{self, Event, KeyCode, KeyModifiers};
    let mut terminal = ratatui::init();
    let mut view = flowmap::FlowView::new(flow);
    let result = (|| -> Result<()> {
        loop {
            terminal.draw(|f| view.render(f, f.area()))?;
            if event::poll(Duration::from_millis(250))?
                && let Event::Key(key) = event::read()?
            {
                let ctrl_c = key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c');
                if ctrl_c {
                    return Ok(());
                }
                if !view.handle_key(key) && matches!(key.code, KeyCode::Char('q') | KeyCode::Esc) {
                    return Ok(());
                }
            }
        }
    })();
    ratatui::restore();
    result
}
