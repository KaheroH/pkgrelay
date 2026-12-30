//! Background work for the TUI: the once-a-second status poll and one-off control actions.
//! Results come back to the UI loop as `Event`s.

use std::path::PathBuf;
use std::time::Duration;

use tokio::sync::mpsc::UnboundedSender;
use tracing::{Instrument as _, info, info_span, warn};

use super::Event;
use crate::control::{self, Command, Request, Response};

pub fn spawn_status_poller(socket: PathBuf, tx: UnboundedSender<Event>) {
    tokio::spawn(async move {
        let mut was_ok = None;
        loop {
            // Polls get their own trace IDs but log at trace level; only transitions are logged
            // above that, so an idle TUI doesn't fill the log.
            let req = Request { trace_id: crate::telemetry::new_id(), cmd: Command::Status };
            let res = control::call(&socket, &req).await;
            let ok = matches!(res, Ok(Response::Status(_)));
            if was_ok != Some(ok) {
                if ok {
                    info!(socket = %socket.display(), "daemon reachable");
                } else {
                    warn!(socket = %socket.display(), error = ?res.as_ref().err().map(ToString::to_string), "daemon unreachable");
                }
                was_ok = Some(ok);
            }
            let ev = match res {
                Ok(Response::Status(s)) => Event::Status(Ok(s)),
                Ok(Response::Error { message }) => Event::Status(Err(message)),
                Ok(Response::Done { message }) => Event::Status(Err(format!("unexpected reply: {message}"))),
                Err(e) => Event::Status(Err(format!("{e:#}"))),
            };
            if tx.send(ev).is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    });
}

/// Run one user action under its own trace ID and report the outcome.
pub fn spawn_action(socket: PathBuf, cmd: Command, tx: UnboundedSender<Event>) {
    let trace_id = crate::telemetry::new_id();
    let span = info_span!("action", trace_id = %trace_id, cmd = cmd.name());
    tokio::spawn(
        async move {
            info!("sending action to daemon");
            let label = cmd.name();
            let req = Request { trace_id: trace_id.clone(), cmd };
            let text = match control::call(&socket, &req).await {
                Ok(Response::Done { message }) => format!("{label}: {message}"),
                Ok(Response::Error { message }) => format!("{label} failed: {message}"),
                Ok(Response::Status(_)) => format!("{label}: unexpected status reply"),
                Err(e) => format!("{label} failed: {e:#}"),
            };
            info!(result = %text, "action finished");
            let _ = tx.send(Event::ActionDone(format!("[{trace_id}] {text}")));
        }
        .instrument(span),
    );
}
