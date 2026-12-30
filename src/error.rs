//! Errors from upstreams and from serving a request, and the HTTP status each maps to.
//!
//! The status matters to package clients: Go's module fetcher treats 404 and 410 as "not here,
//! try the next GOPROXY entry" and anything else as a hard failure. An expired token must
//! therefore be a 502, or `go` would silently fall through to `direct` and report a confusing
//! error from somewhere else.

use std::fmt;

#[derive(Debug)]
pub enum UpstreamError {
    /// The upstream says the project, tag or file doesn't exist.
    NotFound(String),
    /// 401/403: the token is missing, expired, revoked or lacks scope.
    Auth { status: u16, detail: String },
    /// Any other non-success status.
    Status { status: u16, detail: String },
    /// Connection, TLS or body read failure.
    Transport(String),
    /// The token source couldn't produce a token.
    Token(String),
    /// The upstream answered with something we couldn't decode.
    Decode(String),
}

impl fmt::Display for UpstreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(what) => write!(f, "not found upstream: {what}"),
            Self::Auth { status, detail } => write!(f, "upstream rejected the token ({status}): {detail}"),
            Self::Status { status, detail } => write!(f, "upstream returned {status}: {detail}"),
            Self::Transport(e) => write!(f, "upstream unreachable: {e}"),
            Self::Token(e) => write!(f, "token unavailable: {e}"),
            Self::Decode(e) => write!(f, "unexpected upstream response: {e}"),
        }
    }
}

impl std::error::Error for UpstreamError {}

#[derive(Debug)]
pub enum ProxyError {
    /// Nothing here for this path; the client should try its next source.
    NotFound(String),
    Upstream(UpstreamError),
    Internal(String),
}

impl ProxyError {
    pub fn status(&self) -> u16 {
        match self {
            Self::NotFound(_) | Self::Upstream(UpstreamError::NotFound(_)) => 404,
            Self::Upstream(_) => 502,
            Self::Internal(_) => 500,
        }
    }
}

impl fmt::Display for ProxyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(m) => write!(f, "{m}"),
            Self::Upstream(e) => write!(f, "{e}"),
            Self::Internal(m) => write!(f, "internal error: {m}"),
        }
    }
}

impl std::error::Error for ProxyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Upstream(e) => Some(e),
            _ => None,
        }
    }
}

impl From<UpstreamError> for ProxyError {
    fn from(e: UpstreamError) -> Self {
        Self::Upstream(e)
    }
}
