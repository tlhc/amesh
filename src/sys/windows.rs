/* Windows. The hub, the CLI and the TUI run here, and both local hosts are reached from here:
Claude Code's inbox pipe and the Codex App Server socket. */
use std::fs::{File, OpenOptions};
use std::future::Future;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{
    AsRawHandle, AsSocket, BorrowedSocket, FromRawHandle, OwnedHandle, RawHandle,
};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{
    SetHandleInformation, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, ERROR_IO_PENDING,
    ERROR_OPERATION_ABORTED, ERROR_PIPE_BUSY, ERROR_SEM_TIMEOUT, FILETIME, HANDLE,
    HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    FileIdInfo, GetFileInformationByHandleEx, GetShortPathNameW, WriteFile, FILE_APPEND_DATA,
    FILE_FLAG_OVERLAPPED, FILE_ID_INFO, FILE_READ_ATTRIBUTES, FILE_WRITE_DATA,
    SECURITY_IDENTIFICATION, SYNCHRONIZE,
};
use windows_sys::Win32::System::Console::{
    GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Pipes::WaitNamedPipeW;
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, GetProcessTimes, OpenProcess, WaitForSingleObject,
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

mod tcp;
pub(crate) use tcp::{tcp_connect_timeout, LoopbackConnector as HttpConnector};

/* the user's profile directory: USERPROFILE, else the one Windows keeps for the account */
pub(crate) fn home_dir() -> Option<PathBuf> {
    std::env::home_dir()
}

/* whether one of the PATH directories holds the program, under its own name or with one of
the extensions PATHEXT lists */
pub(crate) fn on_path(binary: &str) -> bool {
    let extensions = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|dir| {
            dir.join(binary).is_file()
                || extensions
                    .split(';')
                    .filter(|extension| !extension.is_empty())
                    .any(|extension| dir.join(format!("{binary}{extension}")).is_file())
        })
    })
}

/* A log opened for appending, emptied first once it has grown past the cap. A handle opened
for appending may not cut its file, so a second handle does it, once both are seen to name
the same file */
pub(crate) fn open_capped_append(path: &Path, cap: u64) -> io::Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .access_mode(FILE_APPEND_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE)
        .open(path)?;
    if file.metadata()?.len() > cap {
        let cutter = OpenOptions::new()
            .write(true)
            .access_mode(FILE_WRITE_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE)
            .open(path)?;
        if id_of(&cutter)? == id_of(&file)? {
            cutter.set_len(0)?;
        }
    }
    Ok(file)
}

/* The pid and the time the process started, so that a child can tell its starter from a
process that was given the same pid after the starter ended */
pub(crate) fn starter_token() -> String {
    let pid = std::process::id();
    match started_at(unsafe { GetCurrentProcess() }) {
        Some(started) => format!("{pid}:{started}"),
        None => pid.to_string(),
    }
}

/* A child started here receives every inheritable handle this process holds, whatever its
standard handles are set to, and the standard handles a host passes down arrive inheritable:
a hub started by `amesh mcp` would hold the host's pipes open after mcp exits. A child meant
to share a standard handle still gets one, as std hands it its own inheritable copy */
pub(crate) fn keep_std_handles_private() {
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        let handle = unsafe { GetStdHandle(which) };
        if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
            unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
        }
    }
}

/* set on a program spawn_detached starts; leave_starters_tree acts on it */
const RELAUNCH: &str = "AMESH_RELAUNCH_DETACHED";

/* The hub must outlive the host that started it, and a host may end the whole process tree it
started, as Claude Code does with an MCP server that has not exited 300 ms after its input
closed. A tree is followed through parent processes, so the program started here starts
itself once more and exits: the hub's parent is then gone and no tree reaches it. No handle
on the hub comes back; its health answer tells that it is up */
pub(crate) fn spawn_detached(command: &mut Command) -> io::Result<Option<Child>> {
    command.env(RELAUNCH, "1");
    spawn_away(command)?;
    Ok(None)
}

/* in a program spawn_detached started: start the same program again, out of reach of the
tree that holds this one, and end this one. A failed start keeps this process as the hub */
pub(crate) fn leave_starters_tree() {
    if std::env::var_os(RELAUNCH).is_none() {
        return;
    }
    let relaunched = std::env::current_exe().and_then(|exe| {
        spawn_away(
            Command::new(exe)
                .args(std::env::args_os().skip(1))
                .env_remove(RELAUNCH)
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit()),
        )
    });
    match relaunched {
        Ok(limited) => {
            if limited {
                eprintln!("amesh: the job that started this process keeps its children; the hub may end with it. {HUB_BACKGROUND_HINT}");
            }
            std::process::exit(0);
        }
        Err(error) => eprintln!("amesh: staying in the starter's process tree: {error}"),
    }
}

const HUB_BACKGROUND_HINT: &str = "To keep the hub running after the host exits, run `amesh serve --background` once in a terminal before opening the host. The hub then runs in the background until Windows restarts.";

pub(crate) fn warn_codex_hub_lifetime() {
    eprintln!("amesh: a hub started by Codex on Windows may end with Codex. {HUB_BACKGROUND_HINT}");
}

/* Out of the starter's console and, where its job allows, out of the job, so that closing the
window or the job leaves the program running. A job that keeps its processes refuses the
second part; the program then still leaves the console */
fn spawn_away(command: &mut Command) -> io::Result<bool> {
    command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB);
    match command.spawn() {
        Err(error) if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {
            command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
            command.spawn()?;
            Ok(true)
        }
        result => result.map(|_| false),
    }
}

/* a stream to a local host: the Codex App Server socket. Claude Code's inbox takes whole
messages through send_local instead */
pub(crate) type LocalStream = tokio_util::compat::Compat<async_io::Async<UnixSocket>>;

fn is_pipe(path: &Path) -> bool {
    path.as_os_str()
        .to_string_lossy()
        .to_ascii_lowercase()
        .starts_with(r"\\.\pipe\")
}

pub(crate) const LOCAL_SOCKET_PATH_LIMIT: usize = std::mem::size_of::<
    windows_sys::Win32::Networking::WinSock::SOCKADDR_UN,
>() - std::mem::offset_of!(
    windows_sys::Win32::Networking::WinSock::SOCKADDR_UN,
    sun_path
) - 1;

/* tokio has no AF_UNIX here, so async-io drives the socket and tokio-util hands it to tokio */
pub(crate) async fn connect_local(path: &Path) -> io::Result<LocalStream> {
    use tokio_util::compat::FuturesAsyncReadCompatExt;
    let address = socket2::SockAddr::unix(path)?;
    let socket = tokio::task::spawn_blocking(move || {
        let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
        socket.connect_timeout(&address, Duration::from_secs(2))?;
        Ok::<_, io::Error>(socket)
    })
    .await
    .map_err(io::Error::other)??;
    Ok(async_io::Async::new(UnixSocket(socket))?.compat())
}

/* One whole message to Claude Code's inbox pipe, sent once Windows has finished the write.
tokio reports an overlapped pipe write as done when it is only queued, and a failure after
that goes unseen once the pipe is closed. At the limit a write still running is cancelled,
and the cancellation is waited for, which can take a little longer, so nothing keeps
writing behind the caller. Only a pipe is opened: a plain file there would take the write */
pub(crate) async fn send_local(path: &Path, message: Vec<u8>, limit: Duration) -> io::Result<()> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || send_pipe(&path, &message, limit))
        .await
        .map_err(io::Error::other)?
}

fn send_pipe(path: &Path, message: &[u8], limit: Duration) -> io::Result<()> {
    if !is_pipe(path) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the inbox is not a named pipe",
        ));
    }
    let deadline = Instant::now() + limit;
    let left = || {
        let left = deadline
            .saturating_duration_since(Instant::now())
            .as_millis();
        u32::try_from(left).unwrap_or(u32::MAX)
    };
    let too_long = || io::Error::new(io::ErrorKind::TimedOut, "the inbox pipe took too long");
    let name: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    /* a pipe whose every instance is taken opens another soon after */
    let pipe = loop {
        match OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_OVERLAPPED)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(path)
        {
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                let wait = left();
                if wait == 0 {
                    return Err(too_long());
                }
                if unsafe { WaitNamedPipeW(name.as_ptr(), wait) } == 0 {
                    let error = io::Error::last_os_error();
                    if error.raw_os_error() == Some(ERROR_SEM_TIMEOUT as i32) {
                        return Err(too_long());
                    }
                    return Err(error);
                }
            }
            result => break result?,
        }
    };
    let length =
        u32::try_from(message.len()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    if event.is_null() {
        return Err(io::Error::last_os_error());
    }
    let event = unsafe { OwnedHandle::from_raw_handle(event) };
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    overlapped.hEvent = event.as_raw_handle();
    let handle = pipe.as_raw_handle();
    let done = unsafe {
        WriteFile(
            handle,
            message.as_ptr(),
            length,
            std::ptr::null_mut(),
            &mut overlapped,
        )
    };
    if done == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
            return Err(error);
        }
        if unsafe { WaitForSingleObject(overlapped.hEvent, left()) } != WAIT_OBJECT_0 {
            unsafe { CancelIoEx(handle, &overlapped) };
        }
    }
    let mut written = 0;
    if unsafe { GetOverlappedResult(handle, &overlapped, &mut written, 1) } == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_OPERATION_ABORTED as i32) {
            return Err(too_long());
        }
        return Err(error);
    }
    if written != length {
        return Err(io::Error::from(io::ErrorKind::WriteZero));
    }
    Ok(())
}

/* async-io drives a socket only through a type that promises to keep it open */
pub(crate) struct UnixSocket(socket2::Socket);

impl io::Read for UnixSocket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        io::Read::read(&mut &self.0, buf)
    }
}

impl io::Write for UnixSocket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        io::Write::write(&mut &self.0, buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        io::Write::flush(&mut &self.0)
    }
}

impl AsSocket for UnixSocket {
    fn as_socket(&self) -> BorrowedSocket<'_> {
        self.0.as_socket()
    }
}

/* SAFETY: the reads and writes above only borrow the socket, so none of them drops it */
unsafe impl async_io::IoSafe for UnixSocket {}

/* whether anything is at the name a local endpoint goes by. Opening a pipe takes one of its
instances from the server, so a pipe is asked instead whether it has any, free or busy */
pub(crate) fn local_endpoint_exists(path: &Path) -> bool {
    if !is_pipe(path) {
        return path.exists();
    }
    let name: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let free = unsafe { WaitNamedPipeW(name.as_ptr(), 1) } != 0;
    free || io::Error::last_os_error().raw_os_error() == Some(ERROR_SEM_TIMEOUT as i32)
}

/* a pipe disappears with its server, so its existence is already whether anyone serves it */
pub(crate) async fn local_endpoint_alive(path: &Path) -> bool {
    local_endpoint_exists(path)
}

/* Claude Code takes nothing on its inbox pipe here before a valid auth line */
pub(crate) const INBOX_REQUIRES_AUTH: bool = true;

pub(crate) const CLAUDE_HOOK_USES_ARGS: bool = true;

/* some volumes no longer make short names; the caller checks whether the returned
spelling can actually be used without quoting */
pub(crate) fn short_path(path: &str) -> Option<String> {
    let wide: Vec<u16> = std::ffi::OsStr::new(path)
        .encode_wide()
        .chain(Some(0))
        .collect();
    let size = unsafe { GetShortPathNameW(wide.as_ptr(), std::ptr::null_mut(), 0) };
    if size == 0 {
        return None;
    }
    let mut short = vec![0u16; size as usize];
    let written = unsafe { GetShortPathNameW(wide.as_ptr(), short.as_mut_ptr(), size) };
    if written == 0 || written >= size {
        return None;
    }
    String::from_utf16(&short[..written as usize]).ok()
}

/* the shell's command spelling and its arguments are distinct: peer ids are already
safe bare words */
pub(crate) fn shell_word(text: &str) -> Option<String> {
    super::windows_program_word(text, short_path)
}

pub(crate) fn shell_arg_word(text: &str) -> Option<String> {
    super::windows_bare_word(text).then(|| text.into())
}

pub(crate) fn codex_program(line: &str) -> Option<(String, &str)> {
    super::powershell_program(line)
}

/* Windows matches file names without regard to case */
pub(crate) const FILE_NAMES_IGNORE_CASE: bool = true;

/* The account's profile directory as Windows keeps it, the Profile known folder, whatever
USERPROFILE says: where Codex, through the dirs crate, finds its own directory */
pub(crate) fn account_home_dir() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{FOLDERID_Profile, SHGetKnownFolderPath, KF_FLAG_DEFAULT};
    let mut path = std::ptr::null_mut();
    let found = unsafe {
        SHGetKnownFolderPath(
            &FOLDERID_Profile,
            KF_FLAG_DEFAULT as u32,
            std::ptr::null_mut(),
            &mut path,
        )
    } == 0;
    let home = (found && !path.is_null()).then(|| {
        let length = (0..)
            .take_while(|&at| unsafe { *path.add(at) } != 0)
            .count();
        PathBuf::from(std::ffi::OsString::from_wide(unsafe {
            std::slice::from_raw_parts(path, length)
        }))
    });
    /* the buffer is the caller's to free whether the call succeeded or not */
    unsafe { CoTaskMemFree(path.cast()) };
    home
}

/* A canonical path as other programs spell it, without the device prefix canonicalize puts on
it here: \\?\UNC\server\share and \\.\UNC\server\share become \\server\share, and \\?\ or \\.\
goes from a path on a drive; any other device path stays as it is. The rule Codex names its
files by (0.172.0, utils/absolute-path normalize_windows_device_path) */
pub(crate) fn unprefixed(path: PathBuf) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path;
    };
    let on_drive = |rest: &str| {
        let bytes = rest.as_bytes();
        bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/')
    };
    if let Some(share) = text
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| text.strip_prefix(r"\\.\UNC\"))
    {
        return PathBuf::from(format!(r"\\{share}"));
    }
    match text
        .strip_prefix(r"\\?\")
        .or_else(|| text.strip_prefix(r"\\.\"))
    {
        Some(rest) if on_drive(rest) => PathBuf::from(rest),
        _ => path,
    }
}

/* a running program's file cannot be replaced here, so a new build takes a stop and a start */
pub(crate) const REPLACES_PROCESS: bool = false;

pub(crate) fn replace_process(_: &Path, _: &str) -> io::Error {
    io::Error::from(io::ErrorKind::Unsupported)
}

/* which file a handle names: the volume serial number and the 128-bit file id */
#[derive(PartialEq, Eq)]
pub(crate) struct FileId(u64, u128);

fn id_of(file: &File) -> io::Result<FileId> {
    let mut info = FILE_ID_INFO::default();
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle() as HANDLE,
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(FileId(
        info.VolumeSerialNumber,
        u128::from_le_bytes(info.FileId.Identifier),
    ))
}

pub(crate) fn file_identity(path: &Path) -> Option<FileId> {
    File::open(path).ok().and_then(|file| id_of(&file).ok())
}

/* the file id, size and time of the file at the path, all read through one handle so that a
file put in its place halfway cannot mix two files into one label */
pub(crate) fn build_of(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let FileId(volume, id) = id_of(&file).ok()?;
    let meta = file.metadata().ok()?;
    let time = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some(format!(
        "{volume:x}-{id:x}:{}:{}.{:09}",
        meta.len(),
        time.as_secs(),
        time.subsec_nanos()
    ))
}

/* whether the open file is still the one the path names; a path that cannot be read for
another reason than being gone is an error, never a change of file */
pub(crate) fn same_file(file: &File, path: &Path) -> io::Result<bool> {
    let held = id_of(file)?;
    match File::open(path) {
        Ok(now) => Ok(id_of(&now)? == held),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/* a process this one may open and wait on, or None and the reason Windows gave */
fn open_process(pid: u32) -> Result<OwnedHandle, Option<i32>> {
    let handle = unsafe {
        OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            pid,
        )
    };
    if handle.is_null() {
        return Err(io::Error::last_os_error().raw_os_error());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(handle as RawHandle) })
}

fn has_ended(process: &OwnedHandle) -> bool {
    unsafe { WaitForSingleObject(process.as_raw_handle() as HANDLE, 0) == WAIT_OBJECT_0 }
}

/* when a process started, in 100 ns ticks since 1601 */
fn started_at(process: HANDLE) -> Option<u64> {
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let ok = unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) };
    (ok != 0).then(|| ticks(created))
}

fn ticks(time: FILETIME) -> u64 {
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

/* the parent a process was started by; Windows keeps the number after that parent ends */
fn parent_of(pid: u32) -> Option<u32> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return None;
    }
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot as RawHandle) };
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut more = unsafe { Process32FirstW(snapshot.as_raw_handle() as HANDLE, &mut entry) };
    while more != 0 {
        if entry.th32ProcessID == pid {
            return Some(entry.th32ParentProcessID);
        }
        more = unsafe { Process32NextW(snapshot.as_raw_handle() as HANDLE, &mut entry) };
    }
    None
}

/* A process with no such pid is dead. One that is there may still have ended: its record
stays while a handle is open, and waiting on it tells. Pid 0 is the idle process, which
Windows refuses to open with the same error as a missing pid */
pub(crate) fn pid_confirmed_dead(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    match open_process(pid) {
        Ok(process) => has_ended(&process),
        Err(code) => code == Some(ERROR_INVALID_PARAMETER as i32),
    }
}

fn parse_process_token(token: &str) -> Option<(u32, Option<u64>)> {
    let (pid, started) = match token.split_once(':') {
        Some((pid, started)) => (pid, Some(started.parse::<u64>().ok()?)),
        None => (token, None),
    };
    let pid = pid.parse::<u32>().ok()?;
    (pid > 0).then_some((pid, started))
}

/* None means the process could not be inspected; Gone means it was absent or replaced. */
fn inspect_process(pid: u32, started: Option<u64>) -> Option<Starter> {
    let process = match open_process(pid) {
        Ok(process) => process,
        Err(code) if code == Some(ERROR_INVALID_PARAMETER as i32) => return Some(Starter::Gone),
        Err(_) => return None,
    };
    if started.is_some_and(|expected| {
        started_at(process.as_raw_handle() as HANDLE).is_some_and(|actual| actual != expected)
    }) {
        Some(Starter::Gone)
    } else {
        Some(Starter::Running(process))
    }
}

pub(crate) fn token_may_be_alive(token: &str) -> bool {
    let Some((pid, started)) = parse_process_token(token) else {
        return false;
    };
    inspect_process(pid, started).is_none_or(|process| !process.gone())
}

/* The process that started this one. Windows gives an orphan no other parent, so it is
watched through a handle opened when this process starts; the open handle also keeps its
pid from going to another process */
pub(crate) enum Starter {
    Running(OwnedHandle),
    Gone,
}

/* The starter its token names, or else this process's parent. None: Windows did not let this
process watch it. A starter already gone, or a pid now held by a later process, is Gone */
pub(crate) fn watch_starter(named: Option<&str>) -> Option<Starter> {
    let named = named.and_then(|token| {
        /* older starter tokens with an unreadable time still name their PID */
        parse_process_token(token)
            .or_else(|| Some((token.split(':').next()?.parse::<u32>().ok()?, None)))
    });
    let (pid, started) = match named {
        Some(named) => named,
        None => (parent_of(std::process::id())?, None),
    };
    let process = inspect_process(pid, started)?;
    if started.is_none() {
        if let Starter::Running(handle) = &process {
            /* a parent cannot have started after its child */
            if started_at(handle.as_raw_handle() as HANDLE).is_some_and(|now| {
                started_at(unsafe { GetCurrentProcess() }).is_some_and(|mine| now > mine)
            }) {
                return Some(Starter::Gone);
            }
        }
    }
    Some(process)
}

impl Starter {
    pub(crate) fn gone(&self) -> bool {
        match self {
            Self::Running(process) => has_ended(process),
            Self::Gone => true,
        }
    }
}

/* the parent's process id, a number to show; whether the parent is still there is Starter's
question */
pub(crate) fn parent_id() -> Option<u32> {
    parent_of(std::process::id())
}

/* a closed console window arrives as a stop request, so nothing is read from stdin here */
pub(crate) fn stdin_hung_up() -> bool {
    false
}

/* Ctrl+C, Ctrl+Break and the console window closing, each as a wait that ends when it first
arrives; one the runtime cannot watch is left out. Called inside a runtime */
pub(crate) fn stop_requests() -> Vec<Pin<Box<dyn Future<Output = ()> + Send>>> {
    use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close};
    let mut waits: Vec<Pin<Box<dyn Future<Output = ()> + Send>>> = Vec::new();
    if let Ok(mut signals) = ctrl_c() {
        waits.push(Box::pin(async move {
            signals.recv().await;
        }));
    }
    if let Ok(mut signals) = ctrl_break() {
        waits.push(Box::pin(async move {
            signals.recv().await;
        }));
    }
    if let Ok(mut signals) = ctrl_close() {
        waits.push(Box::pin(async move {
            signals.recv().await;
        }));
    }
    waits
}

/* the offset of local time from UTC at that moment, daylight saving included */
#[cfg(not(test))]
pub(crate) fn utc_offset(t: u64) -> i64 {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::Time::{
        FileTimeToSystemTime, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTime,
    };
    /* seconds from 1601 to 1970, and 100 ns ticks per second */
    const EPOCH_GAP: u64 = 11_644_473_600;
    const PER_SECOND: u64 = 10_000_000;
    let Some(utc_ticks) = t
        .checked_add(EPOCH_GAP)
        .and_then(|s| s.checked_mul(PER_SECOND))
    else {
        return 0;
    };
    let utc_time = FILETIME {
        dwLowDateTime: utc_ticks as u32,
        dwHighDateTime: (utc_ticks >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    let mut local_time = FILETIME::default();
    let ok = unsafe {
        FileTimeToSystemTime(&utc_time, &mut utc) != 0
            && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) != 0
            && SystemTimeToFileTime(&local, &mut local_time) != 0
    };
    if !ok {
        return 0;
    }
    (ticks(local_time) as i64 - utc_ticks as i64) / PER_SECOND as i64
}

/* files under the profile already carry the owner's ACL */
pub(crate) fn private(_: &mut OpenOptions) {}

/* The event stream for a background reply has not been verified on Windows. */
pub(crate) const ASKS_BACKGROUND: bool = false;
