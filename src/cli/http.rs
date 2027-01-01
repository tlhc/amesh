use std::cell::Cell;
use std::error::Error;
use std::fmt;
use std::io::Read;
use std::net::SocketAddr;
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::Value;
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{Buffers, ConnectionDetails, Connector, NextTimeout, Transport};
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
            Self::Unreachable(detail) => write!(f, "{HUB_CONNECT_FAILED} {detail}; start it there with `amesh serve --background`"),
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

thread_local! {
    /* whether anything of this thread's request has gone to a socket: whatever fails before that, a
    refusal or a limit that ran out, nothing was sent */
    static SENT: Cell<bool> = const { Cell::new(false) };
}

/* the connector and every connection it opens, so that a kept one marks its next request as well */
#[derive(Debug)]
struct Marking<T>(T);

impl<C: Connector> Connector for Marking<C> {
    type Out = Marking<C::Out>;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<()>,
    ) -> std::result::Result<Option<Self::Out>, ureq::Error> {
        Ok(self.0.connect(details, chained)?.map(Marking))
    }
}

impl<T: Transport> Transport for Marking<T> {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.0.buffers()
    }

    fn transmit_output(
        &mut self,
        amount: usize,
        timeout: NextTimeout,
    ) -> std::result::Result<(), ureq::Error> {
        SENT.set(true);
        self.0.transmit_output(amount, timeout)
    }

    fn await_input(&mut self, timeout: NextTimeout) -> std::result::Result<bool, ureq::Error> {
        self.0.await_input(timeout)
    }

    fn is_open(&mut self) -> bool {
        self.0.is_open()
    }
}

fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::with_parts(
            ureq::Agent::config_builder()
                .proxy(None)
                .max_redirects(0)
                .http_status_as_error(false)
                .build(),
            Marking(crate::sys::HttpConnector::default()),
            DefaultResolver::default(),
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
    SENT.set(false);
    let mut response = builder
        .body(payload)?
        .with_agent(agent())
        .configure()
        .timeout_global(Some(timeout))
        .timeout_connect(Some(connect))
        .run()
        .map_err(|err| {
            if SENT.get() {
                HubError::Incomplete(context(&err))
            } else {
                HubError::Unreachable(context(&err))
            }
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
    serde_json::from_slice(&bytes).map_err(|err| {
        let at = context(&err);
        /* a write may have been applied all the same; as text, so that `peer wait` does not ask
        whatever holds the port again and again */
        match method {
            "GET" => format!("no amesh hub answers {at}"),
            _ => HubError::Incomplete(at).to_string(),
        }
        .into()
    })
}
