use super::*;
use std::net::TcpListener as Held;

/* a port taken by something that accepts connections and never answers, as the listener of
a hub that has just been replaced does for a moment */
fn held_port() -> (Held, SocketAddr) {
    let held = Held::bind("127.0.0.1:0").unwrap();
    let address = held.local_addr().unwrap();
    (held, address)
}

#[tokio::test]
async fn a_port_nobody_answers_on_is_waited_for() {
    let (held, address) = held_port();
    /* the port is let go only once the hub has asked who is on it, and it asks only after it
    has been refused the port */
    let release = std::thread::spawn(move || {
        let asked = held.accept();
        drop(held);
        drop(asked);
    });
    let taken = take_port(address, Duration::from_secs(20)).await;
    /* ends the accept above when the hub never asked, so the test fails instead of hanging */
    let _ = std::net::TcpStream::connect(address);
    release.join().unwrap();
    let listener = taken.expect("the port came free and the hub did not take it");
    assert_eq!(listener.local_addr().unwrap(), address);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_port_another_hub_answers_on_is_left_to_it() {
    let (router, _state) = test_app();
    let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = other.local_addr().unwrap();
    let serving = tokio::spawn(async move { axum::serve(other, router).await });
    let started = Instant::now();
    let refused = take_port(address, Duration::from_secs(20)).await;
    let waited = started.elapsed();
    serving.abort();
    assert_eq!(
        refused.err(),
        Some(format!(
            "{address} already in use. Daemon already running? Try: amesh status"
        ))
    );
    assert!(
        waited < Duration::from_secs(10),
        "a second hub waited {waited:?} for a port a running hub answers on"
    );
}

#[tokio::test]
async fn a_port_still_held_after_the_wait_is_reported_in_use() {
    let (_held, address) = held_port();
    let started = Instant::now();
    let asking = take_port(address, Duration::from_millis(400));
    let refused = tokio::time::timeout(Duration::from_secs(20), asking)
        .await
        .expect("the hub never gave up on a port that stayed taken");
    assert!(
        started.elapsed() >= Duration::from_millis(400),
        "the hub gave up on the port before its wait was over"
    );
    assert!(refused.is_err_and(|error| error.contains("already in use")));
}
