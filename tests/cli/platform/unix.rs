use super::super::{read_diagnostic_file, Sandbox, STUCK};
use std::fs;
use std::io::Read;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/* a copy this process makes holds a write descriptor that a child forked by another thread
inherits, and an exec of the copy fails with ETXTBSY until those children exec; a child's copy
leaves no descriptor here */
pub(crate) fn stage_executable(from: &Path, to: &Path) -> std::io::Result<()> {
    /* a caller waits for a source that is not there yet. cp reports that as a status like any
    other failure, and asking afterwards whether the source exists mistakes a publish that
    landed in between for a broken copy: so the question is put first, by opening it to read */
    std::fs::File::open(from)?;
    let status = Command::new("cp").arg("--").arg(from).arg(to).status()?;
    if !status.success() {
        return Err(std::io::Error::other(format!(
            "cp {} -> {}: {status}",
            from.display(),
            to.display()
        )));
    }
    /* the mode fs::copy would have set: cp keeps the destination's own, and without the source
    mtime a staged copy reads as its own build to build_of (ino, size, mtime) */
    std::fs::set_permissions(to, std::fs::metadata(from)?.permissions())
}

/* a port no other sandbox in this run gets. bind(0) and every outgoing connection draw from
the ephemeral range, from 32768 on Linux and 49152 on macOS, so a port bind(0) hands out can
be taken again before the hub binds it; these stay below both. Nothing is bound to check
one: macOS marks a new socket close-on-exec only after creating it, so a child another test
spawns in between keeps the listener, and the port with it. A connect holds no port */
pub(crate) fn sandbox_port() -> (u16, PortLease) {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let start = std::process::id() as usize;
    loop {
        let port = 20000 + (start + NEXT.fetch_add(1, Ordering::Relaxed)) % 12000;
        let port = u16::try_from(port).unwrap();
        let Some(lease) = lease_port(port) else {
            continue;
        };
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        if TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_err() {
            return (port, lease);
        }
    }
}

/* a suite running beside this one skips a port whose file it cannot lock, and the lock dies
with its process. Ports belong to the machine, so the files sit in /tmp whatever TMPDIR a
suite runs under. A file goes on drop while still locked, so a suite that opened it just
before is left holding a file no longer at that path, which the inode check turns down */
pub(crate) struct PortLease {
    path: PathBuf,
    _lock: fs::File,
}

impl Drop for PortLease {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn lease_port(port: u16) -> Option<PortLease> {
    use std::os::unix::fs::MetadataExt;
    let path = PathBuf::from(format!("/tmp/amesh-cli-port-{port}"));
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .ok()?;
    file.try_lock().ok()?;
    if fs::metadata(&path).ok()?.ino() == file.metadata().ok()?.ino() {
        Some(PortLease { path, _lock: file })
    } else {
        None
    }
}

/* roots a suite killed before its sandboxes dropped left in /tmp: real directories this user
owns, named exactly amesh-cli-p<port>-<8 hex>, whose port lease is free. Each is dropped as the
sandbox it was, which stops what still runs for it and removes it */
pub(crate) fn sweep_dead_sandboxes() {
    use std::os::unix::fs::MetadataExt;
    static SWEEP: std::sync::Once = std::sync::Once::new();
    SWEEP.call_once(|| {
        let uid = unsafe { libc::geteuid() };
        for entry in fs::read_dir("/tmp").into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some((port, tag)) = name
                .strip_prefix("amesh-cli-p")
                .and_then(|rest| rest.split_once('-'))
            else {
                continue;
            };
            let Ok(port) = port.parse::<u16>() else {
                continue;
            };
            let hex = tag.len() == 8 && tag.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
            let ours = entry
                .metadata()
                .is_ok_and(|meta| meta.is_dir() && meta.uid() == uid);
            if !(hex && ours && name == format!("amesh-cli-p{port}-{tag}")) {
                continue;
            }
            if let Some(lease) = lease_port(port) {
                let (root, bind, tag) =
                    (entry.path(), format!("127.0.0.1:{port}"), tag.to_string());
                drop(Sandbox {
                    root,
                    bind,
                    tag,
                    daemon: None,
                    _port: lease,
                });
            }
        }
    });
}

pub(crate) fn hub_diagnostics(
    child: &mut Child,
    bind: &str,
    log: Option<&Path>,
    started: Instant,
) -> String {
    let mut report = format!(
        "elapsed={:?}, pid={}, status={:?}\nlog: {}\n",
        started.elapsed(),
        child.id(),
        child.try_wait(),
        log.map_or_else(
            || "unavailable: no log file".into(),
            |path| read_diagnostic_file(path, 8192)
        )
    );
    let port = bind.rsplit(':').next().unwrap_or(bind);
    let holders = (|| -> std::io::Result<String> {
        let mut query = Command::new("lsof")
            .args(["-nP", "-t", &format!("-iTCP:{port}"), "-sTCP:LISTEN"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let deadline = Instant::now() + STUCK;
        loop {
            match query.try_wait() {
                Ok(Some(status)) => {
                    let mut bytes = Vec::new();
                    if let Some(stdout) = query.stdout.take() {
                        stdout.take(4096).read_to_end(&mut bytes)?;
                    }
                    return Ok(format!("{status}: {}", String::from_utf8_lossy(&bytes)));
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                result => {
                    let _ = query.kill();
                    let _ = query.wait();
                    return Ok(format!(
                        "unavailable: lsof deadline or wait error: {result:?}"
                    ));
                }
            }
        }
    })();
    let holders = holders.unwrap_or_else(|error| format!("unavailable: {error}"));
    report.push_str(&format!("listeners on {bind}: {holders}\n"));
    if cfg!(target_os = "linux") {
        match fs::read_dir(format!("/proc/{}/task", child.id())) {
            Ok(mut tasks) => {
                for task in tasks.by_ref().take(64) {
                    match task {
                        Ok(task) => {
                            let status = read_diagnostic_file(&task.path().join("status"), 4096);
                            let fields: Vec<_> = status
                                .lines()
                                .filter(|line| {
                                    line.starts_with("Name:")
                                        || line.starts_with("State:")
                                        || line.starts_with("unavailable:")
                                })
                                .collect();
                            report.push_str(&format!(
                                "thread {}: {}, wchan={}\n",
                                task.file_name().to_string_lossy(),
                                fields.join("; "),
                                read_diagnostic_file(&task.path().join("wchan"), 128).trim()
                            ));
                        }
                        Err(error) => report.push_str(&format!("thread unavailable: {error}\n")),
                    }
                }
                if tasks.next().is_some() {
                    report.push_str("threads: [truncated after 64 entries]\n");
                }
            }
            Err(error) => report.push_str(&format!("threads unavailable: {error}\n")),
        }
    } else {
        report.push_str("threads unavailable: Linux /proc only\n");
    }
    report
}

pub(crate) fn listen_pids(bind: &str) -> Vec<String> {
    let port = bind.rsplit(':').next().unwrap();
    let output = Command::new("lsof")
        .args(["-nP", "-t", &format!("-iTCP:{port}"), "-sTCP:LISTEN"])
        .output()
        .unwrap_or_else(|_| panic!("lsof must be available"));
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

/* only listeners started for this sandbox, which all run inside it: a child another test
spawned while a listener here was being created can hold it too (see sandbox_port) */
pub(crate) fn kill_listen(bind: &str, root: &Path) {
    let Ok(root) = root.canonicalize() else {
        return;
    };
    let me = std::process::id().to_string();
    for pid in listen_pids(bind) {
        if pid != me && process_cwd(&pid).is_some_and(|cwd| cwd.starts_with(&root)) {
            let _ = Command::new("kill").args(["-KILL", &pid]).status();
        }
    }
}

fn process_cwd(pid: &str) -> Option<PathBuf> {
    let output = Command::new("lsof")
        .args(["-a", "-p", pid, "-d", "cwd", "-Fn"])
        .output()
        .ok()?;
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix('n'))
        .map(PathBuf::from)
}

fn pattern_alive(pattern: &str) -> bool {
    let output = Command::new("pgrep")
        .args(["-f", pattern])
        .output()
        .expect("pgrep must be available");
    assert!(matches!(output.status.code(), Some(0 | 1)), "pgrep failed");
    output.status.success()
}

/* drainers named after the sandbox folder and those under an id from Sandbox::id, however
they were started: one a failed assertion left running puts the sandbox back when it exits */
fn stop_sandbox_hooks(folder: &str, tag: &str) {
    let patterns = [
        format!("hook ws --peer-id {folder}"),
        format!("hook ws --peer-id [^ ]*-{tag}($| )"),
    ];
    for pattern in &patterns {
        let _ = Command::new("pkill").args(["-f", pattern]).status();
    }
    let alive = || patterns.iter().any(|pattern| pattern_alive(pattern));
    let deadline = Instant::now() + STUCK;
    while alive() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    if alive() {
        eprintln!("sandbox hook still alive after stop: {folder}");
    }
}

/* a hub amesh starts logs to serve.log and a drainer it spawns to hook-ws-<peer>.log, both
in the sandbox, so whoever holds one was started for it; a drainer left running would put
the sandbox back when it exits */
fn runtime_log_paths(root: &PathBuf) -> Vec<PathBuf> {
    let mut out = Vec::new();
    fn walk(dir: &PathBuf, depth: u8, out: &mut Vec<PathBuf>) {
        if depth > 3 {
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, depth + 1, out);
            } else if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name == "serve.log" || name.starts_with("hook-ws-") && name.ends_with(".log")
                })
            {
                out.push(path);
            }
        }
    }
    walk(root, 0, &mut out);
    out
}

pub(crate) fn log_holder_pids(log: &PathBuf) -> Result<Vec<u32>, String> {
    let path = log
        .to_str()
        .ok_or_else(|| format!("serve.log path is not utf-8: {log:?}"))?;
    let output = Command::new("lsof")
        .args(["-t", "--", path])
        .output()
        .map_err(|error| format!("lsof {path}: {error}"))?;
    if !output.status.success() {
        if output.status.code() == Some(1) && output.stdout.is_empty() && output.stderr.is_empty() {
            return Ok(Vec::new());
        }
        return Err(format!(
            "lsof {path} status={:?} stderr={} stdout={}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).trim(),
            String::from_utf8_lossy(&output.stdout).trim()
        ));
    }
    let me = std::process::id();
    Ok(String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .filter_map(|text| text.parse().ok())
        .filter(|pid| *pid != me)
        .collect())
}

fn holder_snapshot(root: &PathBuf) -> Vec<u32> {
    let mut pids = Vec::new();
    for log in runtime_log_paths(root) {
        if let Ok(found) = log_holder_pids(&log) {
            pids.extend(found);
        }
    }
    pids.sort_unstable();
    pids.dedup();
    pids
}

fn stop_log_holders(root: &PathBuf) {
    let deadline = Instant::now() + STUCK;
    loop {
        let mut pids = Vec::new();
        let mut failed = false;
        for log in runtime_log_paths(root) {
            match log_holder_pids(&log) {
                Ok(found) => pids.extend(found),
                Err(error) => {
                    eprintln!("{error}");
                    failed = true;
                }
            }
        }
        pids.sort_unstable();
        pids.dedup();
        if pids.is_empty() && !failed {
            return;
        }
        for pid in &pids {
            let _ = Command::new("kill")
                .args(["-KILL", &pid.to_string()])
                .status();
        }
        if Instant::now() >= deadline {
            if !pids.is_empty() || failed {
                eprintln!(
                    "stop_log_holders incomplete root={} leftover={pids:?} failed={failed}",
                    root.display()
                );
            }
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub(crate) fn hook_ws_alive(peer_id: &str) -> bool {
    let output = Command::new("pgrep")
        .args(["-f", &format!("hook ws --peer-id {peer_id}($| )")])
        .output()
        .expect("pgrep must be available");
    assert!(matches!(output.status.code(), Some(0 | 1)), "pgrep failed");
    output.status.success()
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let folder = self.root.file_name().unwrap().to_string_lossy();
        assert!(folder.starts_with("amesh-cli-"));
        let test = std::thread::current().name().unwrap_or("?").to_string();
        stop_sandbox_hooks(&folder, &self.tag);
        if let Some(child) = self.daemon.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        stop_log_holders(&self.root);
        kill_listen(&self.bind, &self.root);
        if let Err(error) = fs::remove_dir_all(&self.root) {
            eprintln!(
                "sandbox remove first_err test={test} root={} {error}",
                self.root.display()
            );
            stop_log_holders(&self.root);
            kill_listen(&self.bind, &self.root);
            if let Err(error) = fs::remove_dir_all(&self.root) {
                eprintln!("sandbox cleanup {}: {error}", self.root.display());
            }
        }
        if self.root.exists() {
            eprintln!(
                "sandbox drop leftover test={test} root={} holders={:?} listen={:?}",
                self.root.display(),
                holder_snapshot(&self.root),
                listen_pids(&self.bind)
            );
        }
    }
}

/* node:test keeps the Pi harness alive after a top-level assertion fails while the extension
still holds its socket and timers, so a failure would hang the run. The harness runs in its
own process group; once it has printed no step for the limit, or goes on printing for six times
as long, the whole group goes, the hub and helpers it started included, and the run fails with
what it printed */
pub(crate) fn harness_output(command: &mut Command) -> Output {
    use std::os::unix::process::CommandExt;
    let state = command
        .get_envs()
        .find(|(key, _)| *key == "AMESH_STATE")
        .and_then(|(_, value)| value)
        .unwrap();
    let steps = Path::new(state).with_file_name("harness.stdout");
    let child = command
        .process_group(0)
        .stdout(fs::File::create(&steps).unwrap())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let group = format!("-{}", child.id());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    let (limit, step) = (Duration::from_secs(600), Duration::from_millis(20));
    let started = Instant::now();
    let (mut printed, mut since) = (0, started);
    while since.elapsed() < limit && started.elapsed() < limit * 6 {
        if let Ok(output) = rx.recv_timeout(step) {
            let stdout = fs::read(&steps).unwrap();
            let output = output.unwrap();
            return Output { stdout, ..output };
        }
        let now = fs::metadata(&steps).unwrap().len();
        if now != printed {
            (printed, since) = (now, Instant::now());
        }
    }
    let (ran, silent) = (started.elapsed(), since.elapsed());
    let _ = Command::new("kill").args(["-KILL", "--", &group]).status();
    let stderr = rx.recv_timeout(STUCK).map_or_else(
        |_| "a process outside the group still holds its stderr".to_string(),
        |output| String::from_utf8_lossy(&output.unwrap().stderr).into_owned(),
    );
    let stdout = fs::read(&steps).unwrap();
    panic!(
        "harness still running after {ran:?}, silent for {silent:?}; it printed:\n{}\n{stderr}",
        String::from_utf8_lossy(&stdout)
    );
}

fn tui_on_pty(pipe: bool) {
    use super::super::KillChild;
    use std::{
        os::{fd::FromRawFd, unix::process::CommandExt},
        ptr::null_mut,
    };
    let sandbox = Sandbox::new();
    let (mut master, mut slave) = (-1, -1);
    let mut size = libc::winsize {
        ws_row: 33,
        ws_col: 46,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    /* Take ownership of both descriptors and keep the master out of the child. */
    let (mut terminal, tty) = unsafe {
        assert_eq!(
            libc::openpty(
                &mut master,
                &mut slave,
                null_mut(),
                null_mut(),
                &raw mut size
            ),
            0
        );
        let pair = (fs::File::from_raw_fd(master), fs::File::from_raw_fd(slave));
        for fd in [master, slave] {
            assert_eq!(libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC), 0);
        }
        pair
    };
    let mut cmd = sandbox.command();
    if !pipe {
        cmd.stdin(tty.try_clone().unwrap());
    }
    cmd.args(["tui", "--all"])
        .stdout(tty.try_clone().unwrap())
        .stderr(tty);
    /* With piped input, raw mode uses the controlling terminal. */
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() < 0 || (pipe && libc::ioctl(1, libc::TIOCSCTTY as _, 0) < 0) {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut guard = KillChild(Some(cmd.spawn().unwrap()));
    drop(cmd);
    let child = guard.0.as_mut().unwrap();
    drop(child.stdin.take());
    let deadline = Instant::now() + STUCK;
    let mut output = Vec::new();
    let mut buf = [0; 4096];
    let mut poll = libc::pollfd {
        fd: master,
        events: libc::POLLIN,
        revents: 0,
    };
    /* On macOS a session leader can wait in exit until the master reads
    even the error message printed after leaving the alternate screen. */
    while Instant::now() < deadline {
        if unsafe { libc::poll(&mut poll, 1, 50) } > 0 {
            let Ok(n @ 1..) = terminal.read(&mut buf) else {
                break;
            };
            output.extend_from_slice(&buf[..n]);
            if !pipe && output.windows(8).any(|s| s == b"\x1b[?1049h") {
                break;
            }
        } else if child.try_wait().unwrap().is_some() {
            break;
        }
    }
    drop(terminal);
    let text = String::from_utf8_lossy(&output);
    assert!(
        text.contains("\x1b[?1049h"),
        "no alternate screen: {text:?}"
    );
    if pipe {
        assert!(
            text.contains("\x1b[?1049l"),
            "stdin closed but the live terminal was not restored: {text:?}"
        );
    }
    while child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "tui did not exit");
        std::thread::sleep(Duration::from_millis(10));
    }
    if !pipe {
        assert_eq!(child.wait().unwrap().code(), Some(0));
    }
}

#[test]
fn tui_exits_cleanly_when_the_terminal_closes() {
    tui_on_pty(false);
}

#[test]
fn tui_restores_a_live_terminal_when_only_stdin_closes() {
    tui_on_pty(true);
}
