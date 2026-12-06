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

fn serving_marker_case(test_name: &str, case: &str) {
    use std::process::{Child, Command, Stdio};
    const CHILD: &str = "AMESH_SERVING_MARKER_CHILD";
    if std::env::var_os(CHILD).is_some() {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(serve())
            .unwrap();
        return;
    }

    struct ServingChild(Child);
    impl Drop for ServingChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let root = std::env::temp_dir().join(format!(
        "amesh-serving-marker-{}",
        uuid::Uuid::new_v4().simple()
    ));
    fs::create_dir_all(&root).unwrap();
    let real = root.join("real.db");
    let marker = root.join("real.db.pid");
    let state = real.clone();
    #[cfg(unix)]
    let state = if case == "symlink" {
        let alias = root.join("alias.db");
        fs::write(&real, []).unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        alias
    } else {
        state
    };
    if case == "lock" {
        fs::create_dir(root.join("real.db.lock")).unwrap();
    } else if case == "write" {
        fs::create_dir(&marker).unwrap();
    }
    let (held, address) = held_port();
    drop(held);
    let filter = format!(
        "{}::{test_name}",
        module_path!().split_once("::").unwrap().1
    );
    let start = |address: SocketAddr, stderr: &str| {
        ServingChild(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &filter, "--nocapture"])
                .env(CHILD, "1")
                .env("AMESH_BIND", address.to_string())
                .env("AMESH_STATE", &state)
                .env_remove("AMESH_TOKEN")
                .env("HOME", &root)
                .env("USERPROFILE", &root)
                .env("OPENCODE_CONFIG_DIR", root.join("opencode"))
                .env("XDG_CONFIG_HOME", root.join("config"))
                .stdout(Stdio::null())
                .stderr(Stdio::from(fs::File::create(root.join(stderr)).unwrap()))
                .spawn()
                .unwrap(),
        )
    };
    let mut child = start(address, "stderr");
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut healthy = false;
    while Instant::now() < deadline && child.0.try_wait().unwrap().is_none() {
        if crate::cli::health_is_amesh_at(address, Duration::from_millis(300)) {
            healthy = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    let pid = child.0.id().to_string();
    let token = fs::read_to_string(&marker).unwrap_or_default();
    let marker_exists = marker.exists();
    let marker_is_dir = marker.is_dir();
    let alias_marker = root.join("alias.db.pid").exists();
    let token_is_live = token
        .lines()
        .next()
        .is_some_and(crate::sys::token_may_be_alive);
    let second = if case == "second" && healthy {
        let (held, other_address) = held_port();
        assert_ne!(address, other_address);
        drop(held);
        let mut other = start(other_address, "second.stderr");
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            let status = other.0.try_wait().unwrap();
            if status.is_some() || Instant::now() >= deadline {
                break status;
            }
            std::thread::sleep(Duration::from_millis(30));
        };
        let after = fs::read_to_string(&marker).unwrap_or_default();
        drop(other);
        let stderr = fs::read_to_string(root.join("second.stderr")).unwrap_or_default();
        Some((status, after, stderr))
    } else {
        None
    };
    drop(child);
    let stderr = fs::read_to_string(root.join("stderr")).unwrap_or_default();
    let _ = fs::remove_dir_all(&root);
    assert!(
        healthy && stderr.contains(&format!("amesh http://{address} state ")),
        "{stderr}"
    );
    if let Some((status, after, stderr)) = second {
        assert_eq!(after, token, "the second hub must not replace the marker");
        assert!(
            status.is_some_and(|status| !status.success())
                && stderr.contains("in use by another hub"),
            "{status:?}: {stderr}"
        );
    }
    match case {
        "lock" => assert!(!marker_exists, "no lock, no marker"),
        "write" => assert!(marker_is_dir, "an unwritable marker did not stop the hub"),
        _ => {
            assert_eq!(
                token.trim().split(':').next(),
                Some(pid.as_str()),
                "{token}"
            );
            assert!(token_is_live, "{token}");
            assert!(!alias_marker, "marker belongs beside the actual state file");
        }
    }
}

#[test]
fn serving_hub_writes_its_process_marker() {
    serving_marker_case("serving_hub_writes_its_process_marker", "normal");
}

#[cfg(unix)]
#[test]
fn serving_hub_marker_follows_the_state_symlink() {
    serving_marker_case("serving_hub_marker_follows_the_state_symlink", "symlink");
}

#[test]
fn serving_hub_without_state_lock_does_not_publish_marker() {
    serving_marker_case(
        "serving_hub_without_state_lock_does_not_publish_marker",
        "lock",
    );
}

#[test]
fn serving_hub_stays_healthy_if_the_marker_cannot_be_written() {
    serving_marker_case(
        "serving_hub_stays_healthy_if_the_marker_cannot_be_written",
        "write",
    );
}

#[test]
fn a_second_serving_hub_cannot_replace_the_state_marker() {
    serving_marker_case(
        "a_second_serving_hub_cannot_replace_the_state_marker",
        "second",
    );
}
