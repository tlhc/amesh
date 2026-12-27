#![cfg(windows)]

#[path = "../src/sys/windows/tcp.rs"]
mod tcp;

use std::io::{self, BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use ureq::unversioned::resolver::DefaultResolver;

/* only a hang lasts this long, so the limit never measures the machine */
const STUCK: Duration = Duration::from_secs(120);

fn config() -> ureq::config::Config {
    ureq::Agent::config_builder()
        .proxy(None)
        .timeout_global(Some(STUCK))
        .timeout_connect(Some(STUCK))
        .build()
}

fn patched_agent() -> ureq::Agent {
    ureq::Agent::with_parts(
        config(),
        tcp::LoopbackConnector::default(),
        DefaultResolver::default(),
    )
}

/* without the patch every refusal takes about two seconds, so one quick refusal is proof;
a slow one may only mean a busy machine */
fn refused_quickly(what: &str, connect: impl Fn() -> io::ErrorKind) -> bool {
    let quick = Duration::from_millis(500);
    (0..10).any(|_| {
        let started = Instant::now();
        assert_eq!(connect(), io::ErrorKind::ConnectionRefused, "{what}");
        let elapsed = started.elapsed();
        println!("{what}: refused after {elapsed:?}");
        elapsed < quick
    })
}

#[test]
fn closed_loopback_connect_diagnostic() {
    assert!(
        tcp::fast_loopback_supported(),
        "Windows 10 build 16299 or later is required for this acceptance check"
    );
    /* nothing listens on port 1 */
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 1));
    let started = Instant::now();
    let baseline = TcpStream::connect_timeout(&addr, STUCK).unwrap_err();
    println!(
        "baseline TCP: {baseline:?}, elapsed {:?}",
        started.elapsed()
    );

    let baseline_agent: ureq::Agent = config().into();
    let started = Instant::now();
    let baseline = baseline_agent
        .get(format!("http://{addr}/health"))
        .call()
        .unwrap_err();
    println!(
        "baseline ureq: {baseline:?}, elapsed {:?}",
        started.elapsed()
    );

    assert!(refused_quickly("patched TCP", || {
        tcp::tcp_connect_timeout(&addr, STUCK).unwrap_err().kind()
    }));
    let agent = patched_agent();
    let url = format!("http://{addr}/health");
    assert!(refused_quickly("patched ureq", || {
        match agent.get(&url).call().unwrap_err() {
            ureq::Error::Io(error) => error.kind(),
            error => panic!("{error:?}"),
        }
    }));
}

#[test]
fn loopback_http_reuses_the_socket_and_preserves_read_timeout() {
    assert!(
        tcp::fast_loopback_supported(),
        "Windows 10 build 16299 or later is required for this acceptance check"
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (asked, unanswered) = std::sync::mpsc::channel();
    let (gave_up, hold) = std::sync::mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        use std::io::Read;
        let (mut probe, _) = listener.accept().unwrap();
        probe.set_read_timeout(Some(STUCK)).unwrap();
        assert_eq!(
            probe.read(&mut [0u8]).unwrap(),
            0,
            "the probe writes no HTTP bytes"
        );
        let (stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(STUCK)).unwrap();
        let mut stream = BufReader::new(stream);
        for answered in [true, true, false] {
            let mut line = String::new();
            loop {
                line.clear();
                assert!(stream.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
            }
            if answered {
                stream
                    .get_mut()
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                    .unwrap();
            } else {
                asked.send(()).unwrap();
                let _ = hold.recv_timeout(STUCK);
            }
        }
    });
    let agent = patched_agent();
    let url = format!("http://{addr}/health");
    for _ in 0..2 {
        let mut response = agent.get(&url).call().unwrap();
        assert_eq!(response.body_mut().read_to_string().unwrap(), "{}");
    }
    use ureq::RequestExt;
    let budget = Duration::from_secs(1);
    let request = ureq::http::Request::get(&url).body(()).unwrap();
    let requested = Instant::now();
    let error = request
        .with_agent(&agent)
        .configure()
        .timeout_global(Some(budget))
        .run()
        .unwrap_err();
    let elapsed = requested.elapsed();
    println!("pooled request timeout: {elapsed:?}, budget {budget:?}");
    unanswered.recv_timeout(STUCK).unwrap();
    drop(gave_up);
    server.join().unwrap();
    assert!(matches!(error, ureq::Error::Timeout(_)), "{error:?}");
    assert!(
        elapsed >= budget - Duration::from_millis(50) && elapsed < STUCK,
        "the request's own limit ends it, not the agent's: {elapsed:?}"
    );
}
