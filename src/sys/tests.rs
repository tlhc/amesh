use std::fs;
use std::path::{Path, PathBuf};

#[cfg(windows)]
#[test]
fn path_text_rejects_an_unpaired_surrogate() {
    use std::os::windows::ffi::OsStringExt;
    let path = PathBuf::from(std::ffi::OsString::from_wide(&[0xd800]));
    let error = super::path_text(&path, "state path").unwrap_err();
    assert!(
        error.contains("state path") && error.contains("UTF-8"),
        "{error}"
    );
}

/* The words that give a line away when it reaches for one platform: a call or a type of its
own, a call whose result differs between platforms (a canonical path, a rename over a file,
a program started by a name written out), or a switch between platforms. This looks for these
words and nothing else: a comment that carries one is reported too, a name broken over two
lines is not, and a program named through a variable is not either. */
fn platform_named(line: &str) -> Option<&'static str> {
    const CALLS: [&str; 12] = [
        "canonicalize(",
        "fs::rename",
        "Command::new(\"",
        "libc::",
        "use libc",
        "unix::",
        "windows::",
        "windows_sys",
        "winapi",
        "UnixStream",
        "UnixListener",
        "UnixDatagram",
    ];
    const SWITCHES: [&str; 5] = [
        "unix",
        "windows",
        "target_os",
        "target_family",
        "target_env",
    ];
    CALLS
        .into_iter()
        .find(|name| line.contains(name))
        .or_else(|| {
            line.contains("cfg")
                .then(|| SWITCHES.into_iter().find(|name| line.contains(name)))
                .flatten()
        })
}

/* the program's own sources: tests may still lean on one platform, and this module is where
the platform belongs */
fn product_sources(dir: &Path, own: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        /* a leading dot is somebody's bookkeeping, such as the ._ files macOS leaves beside
        a copy, and never a source of the program */
        if name.starts_with('.') {
            continue;
        }
        if path.is_dir() {
            if name != "tests" && path != own {
                product_sources(&path, own, found);
            }
        } else if name.ends_with(".rs") && name != "tests.rs" {
            found.push(path);
        }
    }
}

#[test]
fn the_platform_is_named_only_in_sys() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    product_sources(&root, &root.join("sys"), &mut files);
    files.sort();
    assert!(files.len() > 10, "the walk found the sources: {files:?}");
    let mut named = Vec::new();
    for file in files {
        let text =
            fs::read_to_string(&file).unwrap_or_else(|error| panic!("{}: {error}", file.display()));
        for (index, line) in text.lines().enumerate() {
            if let Some(name) = platform_named(line) {
                let place = file.strip_prefix(&root).unwrap().display();
                named.push(format!("{place}:{}: {name}", index + 1));
            }
        }
    }
    assert!(
        named.is_empty(),
        "{} lines outside src/sys name a platform:\n{}",
        named.len(),
        named.join("\n")
    );
}

/* a hub started in the background has to outlive the terminal of the agent that started it */
#[cfg(unix)]
#[test]
fn a_detached_child_leads_a_session_of_its_own() {
    use std::process::{Command, Stdio};
    let mut command = Command::new("sleep");
    command
        .arg("120")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = super::spawn_detached(&mut command)
        .unwrap()
        .expect("Unix hands back the child");
    let pid = libc::pid_t::try_from(child.id()).unwrap();
    let session = unsafe { libc::getsid(pid) };
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(session, pid, "the child leads a session of its own");
}

#[test]
fn open_capped_append_truncates_over_cap() {
    use std::io::Write;
    let dir = std::env::temp_dir().join(format!("amesh-logcap-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("serve.log");
    let cap = super::open_capped_append;
    fs::write(&path, vec![b'x'; 9]).unwrap();
    let mut file = cap(&path, 8).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().len(), 0);
    file.write_all(b"after\n").unwrap();
    file.flush().unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"after\n");
    fs::write(&path, b"keep").unwrap();
    let _ = cap(&path, 8).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"keep");
    let _ = fs::remove_dir_all(&dir);
}

/* a canonical path loses the device prefix the way Codex drops it: from a share and from a path
on a drive, and from nothing else */
#[cfg(windows)]
#[test]
fn a_canonical_path_loses_its_device_prefix_as_codex_spells_it() {
    for (canonical, plain) in [
        (r"\\?\C:\Users\me\.codex", r"C:\Users\me\.codex"),
        (r"\\.\D:/work", r"D:/work"),
        (r"\\?\UNC\server\share\.codex", r"\\server\share\.codex"),
        (r"\\.\UNC\server\share", r"\\server\share"),
        (r"\\?\Volume{0d8f}\x", r"\\?\Volume{0d8f}\x"),
        (r"\\?\C:", r"\\?\C:"),
        (r"C:\Users\me", r"C:\Users\me"),
    ] {
        assert_eq!(
            super::unprefixed(PathBuf::from(canonical)),
            PathBuf::from(plain),
            "{canonical}"
        );
    }
}

#[test]
fn the_own_process_token_may_be_alive() {
    assert!(super::token_may_be_alive(&super::starter_token()));
}

#[test]
fn a_pid_only_token_may_be_alive() {
    assert!(super::token_may_be_alive(&std::process::id().to_string()));
}

#[test]
fn invalid_process_tokens_are_not_presence_evidence() {
    for token in ["", "0", "-1", "not a pid", "42:bad", "42:", "42:1:2"] {
        assert!(!super::token_may_be_alive(token), "{token}");
    }
}

#[test]
fn an_exited_process_token_is_not_presence_evidence() {
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("--help")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let token = child.id().to_string();
    child.wait().unwrap();
    assert!(!super::token_may_be_alive(&token), "{token}");
}

#[cfg(windows)]
#[test]
fn a_process_token_with_the_wrong_creation_time_is_not_alive() {
    let token = super::starter_token();
    let (pid, started) = token
        .split_once(':')
        .expect("Windows process creation time");
    let started = started.parse::<u64>().unwrap();
    assert!(!super::token_may_be_alive(&format!(
        "{pid}:{}",
        started + 1
    )));
}

#[cfg(windows)]
#[test]
fn a_later_nonparent_process_token_may_be_alive() {
    use std::io::{BufRead, BufReader, Read};
    use std::process::{Command, Stdio};
    const CHILD: &str = "AMESH_LATER_TOKEN_CHILD";
    if std::env::var_os(CHILD).is_some() {
        println!("process-token:{}", super::starter_token());
        let _ = std::io::stdin().read(&mut [0u8]);
        return;
    }
    let filter = format!(
        "{}::a_later_nonparent_process_token_may_be_alive",
        module_path!().split_once("::").unwrap().1
    );
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &filter, "--nocapture"])
        .env(CHILD, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let token = loop {
        let mut line = String::new();
        assert!(
            output.read_line(&mut line).unwrap() > 0,
            "the child reports its token"
        );
        if let Some((_, token)) = line.trim_end().split_once("process-token:") {
            break token.to_string();
        }
    };
    assert!(super::token_may_be_alive(&token), "{token}");
    let pid = child.id().to_string();
    assert!(
        super::token_may_be_alive(&pid),
        "a pid-only later process is not a parent"
    );
    assert!(
        super::watch_starter(Some(&pid)).is_some_and(|starter| starter.gone()),
        "the legacy parent-age inference remains specific to watch_starter"
    );
    assert!(
        super::watch_starter(Some(&format!("{pid}:bad"))).is_some_and(|starter| starter.gone()),
        "the legacy fallback for a malformed starter time still applies"
    );
    drop(child.stdin.take());
    let mut rest = String::new();
    output.read_to_string(&mut rest).unwrap();
    assert!(child.wait().unwrap().success(), "{rest}");
    assert!(!super::token_may_be_alive(&token), "{token}");
}

#[cfg(unix)]
#[tokio::test]
async fn local_send_allows_progress_beyond_the_timeout() {
    use std::time::{Duration, Instant};
    use tokio::io::AsyncReadExt;

    let message = vec![b'x'; 2 * 1024 * 1024];
    let limit = Duration::from_millis(500);
    let deadline = Instant::now() + crate::STUCK;
    /* a machine that stops for a moment uses the limit up, and such a send is tried again: if
    progress did not start the limit anew, none would ever succeed */
    loop {
        let path = PathBuf::from(format!(
            "/tmp/amesh-send-{}.sock",
            uuid::Uuid::new_v4().simple()
        ));
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let reader = tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut received = Vec::new();
            let mut buf = [0; 16 * 1024];
            loop {
                let read = conn.read_exact(&mut buf).await;
                match read {
                    Ok(_) => received.extend_from_slice(&buf),
                    Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => break,
                    Err(error) => panic!("{error}"),
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            received
        });
        let started = Instant::now();
        let result = super::send_local(&path, message.clone(), limit).await;
        let elapsed = started.elapsed();
        fs::remove_file(path).unwrap();
        let Err(error) = result else {
            assert!(elapsed > limit, "the sender was held up past the limit");
            assert_eq!(reader.await.unwrap(), message);
            break;
        };
        reader.abort();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(Instant::now() < deadline, "{error}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn local_send_times_out_when_the_reader_stalls() {
    use std::time::Duration;

    let path = PathBuf::from(format!(
        "/tmp/amesh-send-{}.sock",
        uuid::Uuid::new_v4().simple()
    ));
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let limit = Duration::from_millis(300);
    let send = super::send_local(&path, vec![b'x'; 1024 * 1024], limit);
    let receive = async {
        let (conn, _) = listener.accept().await.unwrap();
        conn
    };
    let (result, _conn) = tokio::time::timeout(crate::STUCK, async { tokio::join!(send, receive) })
        .await
        .unwrap();
    fs::remove_file(path).unwrap();
    assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
}
