//! Logging, the flow view's topology, and trace IDs.
//!
//! Logs are JSON lines in daily files under the log dir (`pkgrelay.<date>.jsonl` for the daemon,
//! `tui.<date>.jsonl` for the TUI), kept for 14 days. `PKGRELAY_LOG` takes an `EnvFilter`
//! directive and defaults to `DEFAULT_FILTER`. The daemon also writes `info` and up to stderr
//! (the journal under systemd) unless it is drawing the flow view in that terminal.
//!
//! Trace IDs: every HTTP request gets one (or keeps the caller's `X-Trace-Id`), every TUI action
//! gets one that travels in the control request, and child processes see it as
//! `PKGRELAY_TRACE_ID`. It is the `trace_id` field on the outermost span, which is what flowmap
//! groups a trace by.

use std::path::Path;

use anyhow::{Context, Result};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{Builder, Rotation};
use tracing_subscriber::{EnvFilter, Layer as _, layer::SubscriberExt as _, util::SubscriberInitExt as _};

const DEFAULT_FILTER: &str = "info,pkgrelay=debug";

/// The variable child processes find the trace ID in.
pub const ENV: &str = "PKGRELAY_TRACE_ID";

tokio::task_local! {
    pub static TRACE: String;
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..8].to_string()
}

pub fn current_trace() -> Option<String> {
    TRACE.try_with(Clone::clone).ok()
}

fn filter() -> EnvFilter {
    EnvFilter::try_from_env("PKGRELAY_LOG").unwrap_or_else(|_| EnvFilter::new(DEFAULT_FILTER))
}

/// The daemon's components, left to right in the direction a package request flows. Each
/// configured upstream is an external node; upstream spans name it with `peer`.
pub fn daemon_topology(upstreams: &[(String, String)]) -> flowmap::Topology {
    let mut t = flowmap::Topology::new("pkgrelay")
        .column("Ingress")
        .node("http", "HTTP server", &["pkgrelay::server"])
        .node("control", "Control socket", &["pkgrelay::control"])
        .node("core", "Startup", &["pkgrelay", "pkgrelay::config", "pkgrelay::telemetry"])
        .column("Ecosystems")
        .node("go", "Go (GOPROXY)", &["pkgrelay::ecosystem::go", "pkgrelay::ecosystem"])
        .column("Sources")
        .node("cache", "Cache", &["pkgrelay::cache"])
        .node("gitlab", "GitLab client", &["pkgrelay::upstream::gitlab"])
        .node("github", "GitHub client", &["pkgrelay::upstream::github", "pkgrelay::upstream"])
        .node("token", "Token sources", &["pkgrelay::token"])
        .column("External");
    for (name, host) in upstreams {
        t = t.node(name.as_str(), format!("{name} ({host})"), &[]);
    }
    t
}

pub fn tui_topology() -> flowmap::Topology {
    flowmap::Topology::new("pkgrelay tui")
        .column("Input")
        .node("ui", "UI loop", &["pkgrelay::tui"])
        .node("core", "Startup", &["pkgrelay", "pkgrelay::config", "pkgrelay::telemetry"])
        .column("Work")
        .node("poll", "Status poller", &["pkgrelay::tui::poll"])
        .node("client", "Control client", &["pkgrelay::control"])
        .column("External")
        .node("daemon", "pkgrelay daemon", &[])
}

/// Start logging into `dir` with files named `<prefix>.<date>.jsonl`, and feed the flow view.
/// Keep the guard alive for as long as logs should be flushed.
pub fn init(dir: &Path, prefix: &str, topology: &flowmap::Topology, stderr: bool) -> Result<(WorkerGuard, flowmap::Flow)> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let appender = Builder::new()
        .rotation(Rotation::DAILY)
        .filename_prefix(prefix)
        .filename_suffix("jsonl")
        .max_log_files(14)
        .build(dir)
        .with_context(|| format!("opening log files in {}", dir.display()))?;
    let (writer, guard) = tracing_appender::non_blocking(appender);
    let (flow_layer, flow) = flowmap::layer(topology);
    let stderr_layer = stderr.then(|| {
        tracing_subscriber::fmt::layer()
            .compact()
            .with_ansi(false)
            .with_writer(std::io::stderr)
            .with_filter(EnvFilter::new("info"))
    });
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .json()
                .with_current_span(true)
                .with_span_list(true)
                .with_writer(writer)
                .with_filter(filter()),
        )
        .with(stderr_layer)
        .with(flow_layer.with_filter(filter()))
        .init();

    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        tracing::error!(%panic, backtrace = %std::backtrace::Backtrace::force_capture(), "panicked");
        previous(panic);
    }));
    Ok((guard, flow))
}
