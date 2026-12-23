use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::future::Future;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Child, Command};
use std::time::Duration;

pub(crate) fn tcp_connect_timeout(
    addr: &std::net::SocketAddr,
    timeout: Duration,
) -> io::Result<std::net::TcpStream> {
    std::net::TcpStream::connect_timeout(addr, timeout)
}

pub(crate) fn http_agent(config: ureq::config::Config) -> ureq::Agent {
    config.into()
}

/* the user's home directory, as the environment names it */
pub(crate) fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/* whether one of the PATH directories holds a program of this name */
pub(crate) fn on_path(binary: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|path| path.join(binary).is_file()))
}

/* a log opened for appending, emptied first once it has grown past the cap */
pub(crate) fn open_capped_append(path: &Path, cap: u64) -> io::Result<File> {
    let file = OpenOptions::new().create(true).append(true).open(path)?;
    if file.metadata()?.len() > cap {
        file.set_len(0)?;
    }
    Ok(file)
}

/* how this process names itself to a child it starts, for the child's watch_starter */
pub(crate) fn starter_token() -> String {
    std::process::id().to_string()
}

/* a stream to the socket file a local host listens on */
pub(crate) type LocalStream = tokio::net::UnixStream;

pub(crate) const LOCAL_SOCKET_PATH_LIMIT: usize = std::mem::size_of::<libc::sockaddr_un>()
    - std::mem::offset_of!(libc::sockaddr_un, sun_path)
    - 1;

pub(crate) async fn connect_local(path: &Path) -> io::Result<LocalStream> {
    LocalStream::connect(path).await
}

/* one whole message to a local host, sent once the kernel has taken all of it. `limit`
bounds connecting and each wait for a write to make progress, so the whole send may take
longer than `limit` while every write makes progress within it */
pub(crate) async fn send_local(path: &Path, message: Vec<u8>, limit: Duration) -> io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let timed_out = |_| io::Error::new(io::ErrorKind::TimedOut, "the local host took too long");
    let mut conn = tokio::time::timeout(limit, connect_local(path))
        .await
        .map_err(timed_out)??;
    let mut remaining = message.as_slice();
    while !remaining.is_empty() {
        let written = tokio::time::timeout(limit, conn.write(remaining))
            .await
            .map_err(timed_out)??;
        if written == 0 {
            return Err(io::Error::from(io::ErrorKind::WriteZero));
        }
        remaining = &remaining[written..];
    }
    Ok(())
}

/* whether anything is at the name a local endpoint goes by */
pub(crate) fn local_endpoint_exists(path: &Path) -> bool {
    path.exists()
}

/* whether a listener still answers at the name: a host killed outright leaves its socket file
behind, so only a refused or nameless connection says it is gone; anything else, a busy or
slow listener or a denied one, counts as still there */
pub(crate) async fn local_endpoint_alive(path: &Path) -> bool {
    match tokio::time::timeout(Duration::from_millis(500), connect_local(path)).await {
        Ok(Err(error)) => !matches!(
            error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
        ),
        _ => true,
    }
}

/* Claude Code's inbox socket here takes an auth line without insisting on one */
pub(crate) const INBOX_REQUIRES_AUTH: bool = false;

/* Claude Code here runs a hook's command line through the shell; versions before args support
ignore an args list and would start amesh with no words */
pub(crate) const CLAUDE_HOOK_USES_ARGS: bool = false;

/* One word of the line a host hands the shell here to run a hook, sh or the user's login
shell, quoted so that it reads back as the same text; a POSIX shell can quote any text */
pub(crate) fn shell_word(text: &str) -> Option<String> {
    Some(format!("'{}'", text.replace('\'', "'\"'\"'")))
}

pub(crate) fn shell_arg_word(text: &str) -> Option<String> {
    shell_word(text)
}

/* a PowerShell invocation is a separate syntax used by the Windows hooks */
pub(crate) fn codex_program(_: &str) -> Option<(String, &str)> {
    None
}

/* a file name here is its bytes: a case-sensitive volume holds AMESH beside amesh */
pub(crate) const FILE_NAMES_IGNORE_CASE: bool = false;

/* the account's home as hosts using the dirs crate (Codex) find it: $HOME first */
pub(crate) fn account_home_dir() -> Option<PathBuf> {
    home_dir()
}

/* a canonical path here carries no device prefix to drop */
pub(crate) fn unprefixed(path: PathBuf) -> PathBuf {
    path
}

/* a child's standard descriptors are set up in the child, so it holds this process's own
only when it is handed them */
pub(crate) fn keep_std_handles_private() {}

/* spawn_detached's setsid already takes the hub out of its starter's session */
pub(crate) fn leave_starters_tree() {}

pub(crate) fn warn_codex_hub_lifetime() {}

/* Starts the command so that it outlives this process and leaves its session. Some is the
child, to watch and to reap; None would mean the start went through another process and no
handle on the new one came back, which Unix never needs. Either way an error is a start that
failed, and only /health tells that the program came up */
pub(crate) fn spawn_detached(command: &mut Command) -> io::Result<Option<Child>> {
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn().map(Some)
}

/* whether this platform can put another program in a running process's place */
pub(crate) const REPLACES_PROCESS: bool = true;

/* Puts the program at the path in this process's place, with one argument, and returns only
when that failed. A bare execv: execvp hands a file it cannot load to the shell, which then
replaces the caller, and std's exec resets SIGPIPE for the whole process before it tries */
pub(crate) fn replace_process(path: &Path, argument: &str) -> io::Error {
    match (
        CString::new(path.as_os_str().as_bytes()),
        CString::new(argument),
    ) {
        (Ok(program), Ok(argument)) => {
            let args = [program.as_ptr(), argument.as_ptr(), std::ptr::null()];
            unsafe { libc::execv(program.as_ptr(), args.as_ptr()) };
            io::Error::last_os_error()
        }
        (Err(error), _) | (_, Err(error)) => io::Error::new(io::ErrorKind::InvalidInput, error),
    }
}

/* which file a path names, by device and inode: cargo install renames a new file over it
and keeps the build's mtime, while a rewrite in place keeps the inode and goes unnoticed */
#[derive(PartialEq, Eq)]
pub(crate) struct FileId(u64, u64);

pub(crate) fn file_identity(path: &Path) -> Option<FileId> {
    fs::metadata(path)
        .ok()
        .map(|meta| FileId(meta.dev(), meta.ino()))
}

/* size and mtime join the inode the restart watches, so a rewrite in place, which keeps
the inode, still reads as another build. The device is left out: macOS numbers a volume
anew on each boot, and a label rendered into the Pi extension would read stale after it */
pub(crate) fn build_of(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    Some(format!(
        "{}:{}:{}.{:09}",
        meta.ino(),
        meta.size(),
        meta.mtime(),
        meta.mtime_nsec()
    ))
}

/* whether the open file is still the one the path names */
pub(crate) fn same_file(file: &File, path: &Path) -> io::Result<bool> {
    let held = file.metadata()?;
    Ok(fs::metadata(path).is_ok_and(|now| now.dev() == held.dev() && now.ino() == held.ino()))
}

pub(crate) fn pid_confirmed_dead(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // A positive PID queries one process; signal zero sends nothing.
    pid > 0
        && unsafe { libc::kill(pid, 0) } == -1
        && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

pub(crate) fn token_may_be_alive(token: &str) -> bool {
    token
        .parse::<u32>()
        .is_ok_and(|pid| pid > 0 && !pid_confirmed_dead(pid))
}

/* The process that started this one. Unix gives an orphan to another parent, so the starter
is gone once this process has a parent other than the one it started with */
pub(crate) struct Starter(u32);

/* The starter its token names, or else this process's parent now. None would mean that the
platform cannot watch a starter at all: a starter already gone is one whose gone() is true */
pub(crate) fn watch_starter(named: Option<&str>) -> Option<Starter> {
    Some(Starter(
        named
            .and_then(|pid| pid.parse().ok())
            .unwrap_or_else(std::os::unix::process::parent_id),
    ))
}

impl Starter {
    pub(crate) fn gone(&self) -> bool {
        std::os::unix::process::parent_id() != self.0
    }
}

/* the parent's process id, a number to show; whether the parent is still there is Starter's
question */
pub(crate) fn parent_id() -> Option<u32> {
    Some(std::os::unix::process::parent_id())
}

/* a closed pty shows POLLHUP on stdin, a tty revoked with its session POLLNVAL */
pub(crate) fn stdin_hung_up() -> bool {
    let mut stdin = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    let ready = unsafe { libc::poll(&mut stdin, 1, 0) };
    ready > 0 && stdin.revents & (libc::POLLHUP | libc::POLLNVAL | libc::POLLERR) != 0
}

/* SIGTERM, SIGHUP and SIGINT, each as a wait that ends when the signal first arrives; one
the runtime cannot watch is left out. Called inside a runtime */
pub(crate) fn stop_requests() -> Vec<Pin<Box<dyn Future<Output = ()> + Send>>> {
    use tokio::signal::unix::{signal, SignalKind};
    [
        SignalKind::terminate(),
        SignalKind::hangup(),
        SignalKind::interrupt(),
    ]
    .into_iter()
    .filter_map(|kind| signal(kind).ok())
    .map(|mut signals| {
        Box::pin(async move {
            signals.recv().await;
        }) as Pin<Box<dyn Future<Output = ()> + Send>>
    })
    .collect()
}

/* tm_gmtoff is a c_long, already i64 on 64-bit targets but i32 on 32-bit ones, so the cast
stays; some Clippy versions flag it as unnecessary on 64-bit targets */
#[cfg(not(test))]
#[allow(clippy::unnecessary_cast)]
pub(crate) fn utc_offset(t: u64) -> i64 {
    let time = t as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&time, &mut tm) }.is_null() {
        return 0;
    }
    tm.tm_gmtoff as i64
}

/* a file created with these options is its owner's alone to read and write */
pub(crate) fn private(options: &mut OpenOptions) {
    options.mode(0o600);
}

pub(crate) const ASKS_BACKGROUND: bool = true;
