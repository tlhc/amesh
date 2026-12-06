#![cfg(windows)]

#[path = "../src/sys/windows/tcp.rs"]
mod tcp;

use std::io::{self, BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

fn config(connect: Duration) -> ureq::config::Config {
    ureq::Agent::config_builder()
        .proxy(None)
        .timeout_global(Some(Duration::from_secs(5)))
        .timeout_connect(Some(connect))
        .build()
}

#[test]
fn closed_loopback_connect_diagnostic() {
    assert!(
        tcp::fast_loopback_supported(),
        "Windows 10 build 16299 or later is required for this acceptance check"
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let started = Instant::now();
    let baseline = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).unwrap_err();
    println!(
        "baseline TCP: {baseline:?}, elapsed {:?}",
        started.elapsed()
    );

    let baseline_agent: ureq::Agent = config(Duration::from_secs(2)).into();
    let started = Instant::now();
    let baseline = baseline_agent
        .get(format!("http://{addr}/health"))
        .call()
        .unwrap_err();
    println!(
        "baseline ureq: {baseline:?}, elapsed {:?}",
        started.elapsed()
    );

    let started = Instant::now();
    let patched = tcp::tcp_connect_timeout(&addr, Duration::from_secs(5)).unwrap_err();
    let elapsed = started.elapsed();
    println!("patched TCP: {patched:?}, elapsed {elapsed:?}");
    let agent = tcp::http_agent(config(Duration::from_secs(2)));
    let started = Instant::now();
    let patched_http = agent
        .get(format!("http://{addr}/health"))
        .call()
        .unwrap_err();
    let http_elapsed = started.elapsed();
    println!("patched ureq: {patched_http:?}, elapsed {http_elapsed:?}");

    assert_eq!(patched.kind(), io::ErrorKind::ConnectionRefused);
    assert!(
        matches!(patched_http, ureq::Error::Io(error) if error.kind() == io::ErrorKind::ConnectionRefused)
    );
    assert!(elapsed < Duration::from_millis(500), "{elapsed:?}");
    assert!(
        http_elapsed < Duration::from_millis(500),
        "{http_elapsed:?}"
    );
}

#[test]
fn loopback_http_reuses_the_socket_and_preserves_read_timeout() {
    assert!(
        tcp::fast_loopback_supported(),
        "Windows 10 build 16299 or later is required for this acceptance check"
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (ready, release) = std::sync::mpsc::channel();
    let (accepted, accepted_at) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        use std::io::Read;
        let (mut probe, _) = listener.accept().unwrap();
        probe
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(
            probe.read(&mut [0u8]).unwrap(),
            0,
            "the probe writes no HTTP bytes"
        );
        let (stream, _) = listener.accept().unwrap();
        accepted.send(Instant::now()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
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
                ready.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    });
    let budget = Duration::from_millis(200);
    let margin = Duration::from_millis(150);
    let agent = tcp::http_agent(config(budget));
    let url = format!("http://{addr}/health");
    let connect_started = Instant::now();
    for _ in 0..2 {
        let mut response = agent.get(&url).call().unwrap();
        assert_eq!(response.body_mut().read_to_string().unwrap(), "{}");
    }
    let connection_elapsed = accepted_at
        .recv_timeout(Duration::from_secs(1))
        .unwrap()
        .duration_since(connect_started);
    println!(
        "new connection including probe and accept: {connection_elapsed:?}, budget {budget:?}"
    );
    assert!(
        connection_elapsed <= budget + margin,
        "{connection_elapsed:?}"
    );
    use ureq::RequestExt;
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
    release.recv_timeout(Duration::from_secs(1)).unwrap();
    server.join().unwrap();
    assert!(matches!(error, ureq::Error::Timeout(_)), "{error:?}");
    assert!(
        elapsed >= budget - Duration::from_millis(50) && elapsed <= budget + margin,
        "{elapsed:?}"
    );
}
