use std::io;
use std::net::{SocketAddr, TcpStream};
use std::os::windows::io::AsRawSocket;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, Socket, Type};
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{
    time::Duration as UreqDuration, ConnectionDetails, Connector, DefaultConnector, Transport,
};
use ureq::Error;
use windows_sys::Wdk::System::SystemServices::RtlGetVersion;
use windows_sys::Win32::Networking::WinSock::{
    WSAIoctl, SIO_TCP_INITIAL_RTO, TCP_INITIAL_RTO_DEFAULT_RTT,
    TCP_INITIAL_RTO_NO_SYN_RETRANSMISSIONS, TCP_INITIAL_RTO_PARAMETERS,
};
use windows_sys::Win32::System::SystemInformation::OSVERSIONINFOW;

pub(crate) fn fast_loopback_supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        let mut version = OSVERSIONINFOW {
            dwOSVersionInfoSize: std::mem::size_of::<OSVERSIONINFOW>() as u32,
            ..Default::default()
        };
        (unsafe { RtlGetVersion(&mut version) == 0 })
            && (version.dwMajorVersion > 10
                || (version.dwMajorVersion == 10 && version.dwBuildNumber >= 16299))
    })
}

fn fast_socket(addr: &SocketAddr) -> io::Result<Option<Socket>> {
    if !addr.ip().is_loopback() || !fast_loopback_supported() {
        return Ok(None);
    }
    let socket = Socket::new(
        Domain::for_address(*addr),
        Type::STREAM,
        Some(Protocol::TCP),
    )?;
    let rto = TCP_INITIAL_RTO_PARAMETERS {
        Rtt: TCP_INITIAL_RTO_DEFAULT_RTT as u16,
        MaxSynRetransmissions: TCP_INITIAL_RTO_NO_SYN_RETRANSMISSIONS as u8,
    };
    let mut returned = 0;
    /* earlier Windows builds may interpret 0xfe as a large retry count */
    let applied = unsafe {
        WSAIoctl(
            socket.as_raw_socket() as usize,
            SIO_TCP_INITIAL_RTO,
            (&rto as *const TCP_INITIAL_RTO_PARAMETERS).cast(),
            std::mem::size_of_val(&rto) as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
            None,
        ) == 0
    };
    Ok(applied.then_some(socket))
}

pub(crate) fn tcp_connect_timeout(addr: &SocketAddr, timeout: Duration) -> io::Result<TcpStream> {
    if let Some(socket) = fast_socket(addr)? {
        socket.connect_timeout(&(*addr).into(), timeout)?;
        Ok(socket.into())
    } else {
        TcpStream::connect_timeout(addr, timeout)
    }
}

#[derive(Debug, Default)]
struct LoopbackConnector(DefaultConnector);

impl Connector for LoopbackConnector {
    type Out = Box<dyn Transport>;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<()>,
    ) -> Result<Option<Self::Out>, Error> {
        if chained.is_some()
            || details.addrs.len() != 1
            || details.config.proxy().is_some()
            || details.needs_tls()
        {
            return self.0.connect(details, chained);
        }
        let addr = details.addrs[0];
        let started = Instant::now();
        let Ok(Some(socket)) = fast_socket(&addr) else {
            return self.0.connect(details, chained);
        };
        let mut timeout = details.timeout;
        let result = match timeout.not_zero() {
            Some(budget) => {
                socket.connect_timeout(&addr.into(), (*budget).max(Duration::from_millis(10)))
            }
            None => socket.connect(&addr.into()),
        };
        drop(socket);
        if let Err(error) = result {
            if error.kind() == io::ErrorKind::ConnectionRefused {
                return Err(error.into());
            }
        }
        if let UreqDuration::Exact(budget) = timeout.after {
            let remaining = budget.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(Error::Timeout(timeout.reason));
            }
            timeout.after = UreqDuration::Exact(remaining);
        }
        /* ureq retains ownership of the actual HTTP connection, including its pool */
        self.0.connect(
            &ConnectionDetails {
                uri: details.uri,
                addrs: details.addrs.clone(),
                config: details.config,
                request_level: details.request_level,
                resolver: details.resolver,
                now: (details.current_time)(),
                timeout,
                current_time: details.current_time.clone(),
                run_connector: details.run_connector.clone(),
                register_shutdown: details.register_shutdown.clone(),
            },
            chained,
        )
    }
}

pub(crate) fn http_agent(config: ureq::config::Config) -> ureq::Agent {
    ureq::Agent::with_parts(
        config,
        LoopbackConnector::default(),
        DefaultResolver::default(),
    )
}
