use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::future::Future;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Child, Command};
use std::time::Duration;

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

/* a stream to a socket file, for a caller on the runtime */
pub(crate) type LocalStream = tokio::net::UnixStream;

/* the same, for a caller that blocks */
pub(crate) type LocalConn = UnixStream;

pub(crate) async fn connect_local(path: &Path) -> io::Result<LocalStream> {
    LocalStream::connect(path).await
}

/* UnixStream has no connect_timeout on rustc 1.98, so the connect runs in a thread bounded
by recv_timeout. Reads and writes get the same limit */
pub(crate) fn connect_local_blocking(path: &str, limit: Duration) -> io::Result<LocalConn> {
    let path = path.to_owned();
    let conn = run_with_timeout(limit, move || UnixStream::connect(path))?;
    conn.set_read_timeout(Some(limit))?;
    conn.set_write_timeout(Some(limit))?;
    Ok(conn)
}

pub(crate) fn run_with_timeout<T: Send + 'static>(
    timeout: Duration,
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(work());
    });
    match rx.recv_timeout(timeout) {
        Ok(result) => result,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            Err(io::Error::new(io::ErrorKind::TimedOut, "connect timed out"))
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            Err(io::Error::other("timeout worker dropped"))
        }
    }
}

/* a child's standard descriptors are set up in the child, so it holds this process's own
only when it is handed them */
pub(crate) fn keep_std_handles_private() {}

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
