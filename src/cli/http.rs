use std::error::Error;
use std::fmt;
use std::io::{self, Read};
use std::net::SocketAddr;
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::Value;
use ureq::{AsSendBody, RequestExt};

use super::{bind_addr, Result, HUB_CONNECT_FAILED, HUB_RESPONSE_INCOMPLETE, HUB_WAIT_CAP_SECS};

#[derive(Debug)]
pub(crate) enum HubError {
    Unreachable(String),
    Incomplete(String),
    Status {
        code: u16,
        request: String,
        body: String,
    },
}

impl fmt::Display for HubError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreachable(detail) => write!(f, "{HUB_CONNECT_FAILED} {detail}; run `amesh doctor`"),
            Self::Incomplete(detail) => write!(f, "{HUB_RESPONSE_INCOMPLETE} {detail}; outcome unknown, the hub may have applied the request; check state before retrying anything with side effects"),
            Self::Status {code, request, body} => write!(f, "{request}: HTTP {code} {body}"),
        }
    }
}

impl Error for HubError {}

pub(super) fn request_timeout(path: &str, body: Option<&Value>) -> Duration {
    let limit = |secs| Duration::from_secs(super::env_secs("AMESH_REQUEST_SECS", secs));
    /* activity is only shown: each report gets a one-second HTTP request budget */
    if path == "/activity" {
        return limit(1);
    }
    let wait = if path.starts_with("/asks/") && path.ends_with("/wait") {
        body.map(|b| &b["timeout_seconds"])
    } else if path == "/mcp"
        && body.and_then(|b| b["params"]["name"].as_str()) == Some("amesh_wait")
    {
        body.map(|b| &b["params"]["arguments"]["timeout_seconds"])
    } else {
        return limit(5);
    };
    /* a wait gets ten seconds over the hub budget it asked for */
    Duration::from_secs(
        wait.and_then(Value::as_u64)
            .unwrap_or(45)
            .min(HUB_WAIT_CAP_SECS)
            + 10,
    )
}

fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        crate::sys::http_agent(
            ureq::Agent::config_builder()
                .proxy(None)
                .max_redirects(0)
                .http_status_as_error(false)
                .build(),
        )
    })
}

pub(crate) fn request(method: &str, path: &str, body: Option<Value>) -> Result<Value> {
    let timeout = request_timeout(path, body.as_ref());
    let token = std::env::var("AMESH_TOKEN").ok().filter(|v| !v.is_empty());
    send(
        bind_addr()?,
        method,
        path,
        body,
        token.as_deref(),
        timeout,
        Duration::from_secs(super::env_secs("AMESH_REQUEST_SECS", 2)),
    )
}

/* An answer to /health comes from whatever holds the port, which need not be a hub. The pi
extension gives up on one at the same length. */
pub(super) const HEALTH_ANSWER_CAP: u64 = 4096;

pub(super) fn health_is_amesh_within(budget: Duration) -> bool {
    bind_addr().is_ok_and(|bind| health_is_amesh_at(bind, budget))
}

pub(crate) fn health_is_amesh_at(bind: SocketAddr, budget: Duration) -> bool {
    let timeout = budget.min(Duration::from_millis(300));
    !timeout.is_zero()
        && send(
            bind,
            "GET",
            "/health",
            None,
            None,
            timeout,
            timeout.min(Duration::from_millis(200)),
        )
        .is_ok_and(|v| v["ok"] == true && v["name"] == "amesh")
}

pub(super) fn send(
    bind: SocketAddr,
    method: &str,
    path: &str,
    body: Option<Value>,
    token: Option<&str>,
    timeout: Duration,
    connect: Duration,
) -> Result<Value> {
    let mut builder = ureq::http::Request::builder()
        .method(method)
        .uri(format!("http://{bind}{path}"))
        .header("Content-Type", "application/json");
    if let Some(token) = token {
        if token.contains(['\r', '\n']) {
            return Err("AMESH_TOKEN contains a line break".into());
        }
        builder = builder.header("Authorization", format!("Bearer {token}"));
    }
    let mut bytes = body.as_ref().map(serde_json::to_vec).transpose()?;
    let mut empty = ();
    let payload = match &mut bytes {
        Some(data) => data.as_body(),
        None => empty.as_body(),
    };
    let context = |err: &dyn Error| format!("at {bind}: {method} {path}: {err}");
    let mut response = builder
        .body(payload)?
        .with_agent(agent())
        .configure()
        .timeout_global(Some(timeout))
        .timeout_connect(Some(connect))
        .run()
        .map_err(|err| match &err {
            ureq::Error::ConnectionFailed | ureq::Error::HostNotFound => {
                HubError::Unreachable(context(&err))
            }
            ureq::Error::Io(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::NetworkUnreachable
                        | io::ErrorKind::HostUnreachable
                ) =>
            {
                HubError::Unreachable(context(&err))
            }
            _ => HubError::Incomplete(context(&err)),
        })?;
    let code = response.status().as_u16();
    let cap = if path == "/health" {
        HEALTH_ANSWER_CAP
    } else {
        u64::MAX
    };
    let mut bytes = Vec::new();
    response
        .body_mut()
        .with_config()
        .limit(cap)
        .reader()
        .read_to_end(&mut bytes)
        .map_err(|err| HubError::Incomplete(context(&err)))?;
    if code >= 400 {
        return Err(HubError::Status {
            code,
            request: format!("{method} {path}"),
            body: String::from_utf8_lossy(&bytes).trim().to_owned(),
        }
        .into());
    }
    Ok(serde_json::from_slice(&bytes)?)
}
