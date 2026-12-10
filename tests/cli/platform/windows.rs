use super::super::Sandbox;
use socket2::{Domain, Socket, Type};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::MetadataExt;
use std::os::windows::io::{AsRawHandle, AsRawSocket, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use windows_sys::Wdk::System::Threading::{
    NtQueryInformationProcess, ProcessCommandLineInformation,
};
use windows_sys::Win32::{
    Foundation::*,
    NetworkManagement::IpHelper::*,
    Networking::WinSock::*,
    Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT,
    System::{Diagnostics::ToolHelp::*, JobObjects::*, Threading::*},
    UI::Shell::CommandLineToArgvW,
};

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(Some(0)).collect()
}

fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }
}

fn started(handle: HANDLE) -> io::Result<u64> {
    let (mut birth, mut exit, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    if unsafe { GetProcessTimes(handle, &mut birth, &mut exit, &mut kernel, &mut user) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(u64::from(birth.dwHighDateTime) << 32 | u64::from(birth.dwLowDateTime))
}

fn parent_dir() -> PathBuf {
    std::env::temp_dir().join("amx-cli")
}

fn lease_dir() -> PathBuf {
    parent_dir().join("ports")
}

fn unlinked_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| {
        meta.is_dir() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
    })
}

pub(crate) struct PortLease {
    _lock: fs::File,
}

fn lease_port(port: u16) -> Option<PortLease> {
    let parent = parent_dir();
    fs::create_dir_all(&parent).unwrap();
    assert!(unlinked_dir(&parent));
    let dir = lease_dir();
    fs::create_dir_all(&dir).unwrap();
    assert!(
        unlinked_dir(&dir),
        "lease directory is a reparse point: {dir:?}"
    );
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(port.to_string()))
        .ok()?;
    file.try_lock().ok()?;
    Some(PortLease { _lock: file })
}

pub(crate) fn sandbox_port() -> (u16, PortLease) {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    for _ in 0..12000 {
        let port =
            20000 + (std::process::id() as usize + NEXT.fetch_add(1, Ordering::Relaxed)) % 12000;
        let port = port as u16;
        let Some(lease) = lease_port(port) else {
            continue;
        };
        let socket = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        let exclusive = 1i32;
        let result = unsafe {
            setsockopt(
                socket.as_raw_socket() as SOCKET,
                SOL_SOCKET,
                SO_EXCLUSIVEADDRUSE,
                (&exclusive as *const i32).cast(),
                std::mem::size_of_val(&exclusive) as i32,
            )
        };
        assert_eq!(
            result,
            0,
            "SO_EXCLUSIVEADDRUSE: {}",
            io::Error::last_os_error()
        );
        if socket
            .bind(&std::net::SocketAddr::from(([127, 0, 0, 1], port)).into())
            .is_ok()
        {
            return (port, lease);
        }
    }
    panic!("no free sandbox port");
}

pub(crate) fn sandbox_root(port: u16, tag: &str) -> PathBuf {
    let parent = parent_dir();
    fs::create_dir_all(&parent).unwrap();
    assert!(unlinked_dir(&parent));
    let root = parent.join(format!("{port}-{tag}"));
    fs::create_dir(&root).unwrap();
    let birth = started(unsafe { GetCurrentProcess() }).unwrap();
    fs::write(
        root.join("owner"),
        format!("{}:{birth}", std::process::id()),
    )
    .unwrap();
    root
}

fn owner_gone(root: &Path) -> Option<bool> {
    if !unlinked_dir(root) {
        return None;
    }
    let owner = root.join("owner");
    let metadata = fs::symlink_metadata(&owner).ok()?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return None;
    }
    let raw = fs::read_to_string(owner).ok()?;
    let (pid, birth) = raw.split_once(':')?;
    let pid = pid.parse::<u32>().ok()?;
    let birth = birth.parse::<u64>().ok()?;
    if pid == 0 || birth == 0 {
        return None;
    }
    match owned(unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    }) {
        Ok(process) => {
            let handle = process.as_raw_handle();
            Some(
                started(handle).ok()? != birth
                    || unsafe { WaitForSingleObject(handle, 0) } == WAIT_OBJECT_0,
            )
        }
        Err(error) if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) => Some(true),
        Err(_) => None,
    }
}

pub(crate) fn sweep_dead_sandboxes() {
    static SWEEP: std::sync::Once = std::sync::Once::new();
    SWEEP.call_once(|| {
        let parent = parent_dir();
        if !unlinked_dir(&parent) {
            return;
        }
        for item in fs::read_dir(parent).into_iter().flatten().flatten() {
            let name = item.file_name();
            let Some((port, tag)) = name.to_str().and_then(|name| name.split_once('-')) else {
                continue;
            };
            let Ok(port) = port.parse::<u16>() else {
                continue;
            };
            if !(20000..32000).contains(&port)
                || name.to_str() != Some(&format!("{port}-{tag}"))
                || tag.len() != 8
                || !tag
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                continue;
            }
            if owner_gone(&item.path()) != Some(true) {
                continue;
            }
            let Some(lease) = lease_port(port) else {
                continue;
            };
            if owner_gone(&item.path()) != Some(true) {
                continue;
            }
            drop(Sandbox {
                root: item.path(),
                bind: format!("127.0.0.1:{port}"),
                tag: tag.to_string(),
                daemon: None,
                _port: lease,
            });
        }
    });
}

fn process_ids() -> io::Result<Vec<u32>> {
    let snapshot = owned(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) })?;
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut pids = Vec::new();
    let mut more = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) };
    while more != 0 {
        pids.push(entry.th32ProcessID);
        more = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(ERROR_NO_MORE_FILES as i32) {
        return Err(error);
    }
    Ok(pids)
}

fn image_path(handle: HANDLE) -> io::Result<PathBuf> {
    let mut path = vec![0u16; 32768];
    let mut len = path.len() as u32;
    if unsafe {
        QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, path.as_mut_ptr(), &mut len)
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(PathBuf::from(OsString::from_wide(&path[..len as usize])))
}

fn owns_image(root: &Path, image: &Path) -> bool {
    if !unlinked_dir(root) {
        return false;
    }
    let Ok(root) = root.canonicalize() else {
        return false;
    };
    let image = match image.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let Some(parent) = image.parent().and_then(|dir| dir.canonicalize().ok()) else {
                return false;
            };
            let Some(name) = image.file_name() else {
                return false;
            };
            parent.join(name)
        }
        Err(_) => return false,
    };
    let mut parts = image.components();
    root.components().all(|part| {
        parts.next().is_some_and(|other| {
            part.as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(&other.as_os_str().to_string_lossy())
        })
    }) && parts.next().is_some()
}

fn owned_process(root: &Path, pid: u32) -> Option<OwnedHandle> {
    let process = owned(unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE,
            0,
            pid,
        )
    })
    .ok()?;
    let handle = process.as_raw_handle();
    let image = image_path(handle).ok()?;
    let root_created = fs::metadata(root).ok()?.creation_time();
    (started(handle).ok()? >= root_created && owns_image(root, &image)).then_some(process)
}

fn stop(process: &OwnedHandle) -> io::Result<()> {
    let handle = process.as_raw_handle();
    if unsafe { WaitForSingleObject(handle, 0) } == WAIT_OBJECT_0 {
        return Ok(());
    }
    if unsafe { TerminateProcess(handle, 1) } == 0
        && unsafe { WaitForSingleObject(handle, 0) } != WAIT_OBJECT_0
    {
        return Err(io::Error::last_os_error());
    }
    if unsafe { WaitForSingleObject(handle, 5000) } != WAIT_OBJECT_0 {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "owned process did not exit",
        ));
    }
    Ok(())
}

fn tcp_pids(port: u16) -> io::Result<Vec<String>> {
    let mut bytes = 0u32;
    let mut buffer: Vec<u32> = Vec::new();
    loop {
        let result = unsafe {
            GetExtendedTcpTable(
                if buffer.is_empty() {
                    std::ptr::null_mut()
                } else {
                    buffer.as_mut_ptr().cast()
                },
                &mut bytes,
                0,
                AF_INET as u32,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if result == ERROR_INSUFFICIENT_BUFFER {
            buffer.resize((bytes as usize).div_ceil(4), 0);
            continue;
        }
        if result != NO_ERROR {
            return Err(io::Error::from_raw_os_error(result as i32));
        }
        let count = *buffer.first().ok_or(io::ErrorKind::InvalidData)? as usize;
        let row_bytes = std::mem::size_of::<MIB_TCPROW_OWNER_PID>();
        if count > (buffer.len() * 4 - 4) / row_bytes {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let rows = unsafe {
            std::slice::from_raw_parts(buffer.as_ptr().add(1).cast::<MIB_TCPROW_OWNER_PID>(), count)
        };
        return Ok(rows
            .iter()
            .filter(|row| {
                u16::from_be(row.dwLocalPort as u16) == port
                    && (row.dwLocalAddr == 0
                        || row.dwLocalAddr == u32::from_ne_bytes([127, 0, 0, 1]))
            })
            .map(|row| row.dwOwningPid.to_string())
            .collect());
    }
}

pub(crate) fn listen_pids(bind: &str) -> Vec<String> {
    tcp_pids(bind.parse::<std::net::SocketAddr>().unwrap().port()).unwrap()
}

pub(crate) fn kill_listen(bind: &str, root: &Path) {
    for pid in listen_pids(bind) {
        if let Some(process) = pid.parse().ok().and_then(|pid| owned_process(root, pid)) {
            stop(&process).unwrap();
        }
    }
}

pub(crate) fn hub_diagnostics(
    child: &mut Child,
    bind: &str,
    log: Option<&Path>,
    started: Instant,
) -> String {
    format!(
        "elapsed={:?}, pid={}, status={:?}, listeners={:?}, log={}",
        started.elapsed(),
        child.id(),
        child.try_wait(),
        listen_pids(bind),
        log.map_or_else(
            || "unavailable".into(),
            |path| super::super::read_diagnostic_file(path, 8192)
        )
    )
}

fn argv(command: &str) -> Vec<String> {
    let mut argc = 0;
    let pointer = unsafe { CommandLineToArgvW(wide(OsStr::new(command)).as_ptr(), &mut argc) };
    if pointer.is_null() {
        return Vec::new();
    }
    let result = (0..argc as usize)
        .map(|i| unsafe {
            let word = *pointer.add(i);
            let len = (0..).find(|n| *word.add(*n) == 0).unwrap();
            String::from_utf16_lossy(std::slice::from_raw_parts(word, len))
        })
        .collect();
    unsafe {
        LocalFree(pointer.cast());
    }
    result
}

/* The returned UNICODE_STRING points inside the supplied buffer. */
fn command_line(process: &OwnedHandle) -> Option<String> {
    let handle = process.as_raw_handle();
    let mut bytes = 0u32;
    let status = unsafe {
        NtQueryInformationProcess(
            handle,
            ProcessCommandLineInformation,
            std::ptr::null_mut(),
            0,
            &mut bytes,
        )
    };
    if !matches!(
        status,
        STATUS_INFO_LENGTH_MISMATCH | STATUS_BUFFER_TOO_SMALL | STATUS_BUFFER_OVERFLOW
    ) || bytes < std::mem::size_of::<UNICODE_STRING>() as u32
    {
        if unsafe { WaitForSingleObject(handle, 0) } == WAIT_OBJECT_0 {
            return None;
        }
        panic!("cannot size owned process command line: NTSTATUS {status:#x}");
    }
    let mut storage = vec![0usize; (bytes as usize).div_ceil(std::mem::size_of::<usize>())];
    let status = unsafe {
        NtQueryInformationProcess(
            handle,
            ProcessCommandLineInformation,
            storage.as_mut_ptr().cast(),
            bytes,
            &mut bytes,
        )
    };
    if status < 0 {
        if unsafe { WaitForSingleObject(handle, 0) } == WAIT_OBJECT_0 {
            return None;
        }
        panic!("cannot read owned process command line: NTSTATUS {status:#x}");
    }
    let text = unsafe { &*storage.as_ptr().cast::<UNICODE_STRING>() };
    let begin = storage.as_ptr() as usize;
    let end = begin + storage.len() * std::mem::size_of::<usize>();
    let address = text.Buffer as usize;
    let length = usize::from(text.Length);
    if length == 0 {
        return Some(String::new());
    }
    assert!(
        address >= begin
            && address.is_multiple_of(2)
            && length.is_multiple_of(2)
            && address.checked_add(length).is_some_and(|last| last <= end),
        "invalid process command line buffer"
    );
    Some(String::from_utf16_lossy(unsafe {
        std::slice::from_raw_parts(text.Buffer, length / 2)
    }))
}

pub(crate) fn hook_ws_pid(peer_id: &str) -> Option<String> {
    let parent = parent_dir();
    process_ids().unwrap().into_iter().find_map(|pid| {
        let process = owned_process(&parent, pid)?;
        let words = argv(&command_line(&process)?);
        (unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } == WAIT_TIMEOUT
            && words.get(1..3).is_some_and(|args| args == ["hook", "ws"])
            && words
                .windows(2)
                .any(|pair| pair[0] == "--peer-id" && pair[1] == peer_id))
        .then(|| pid.to_string())
    })
}

pub(crate) fn hook_ws_alive(peer_id: &str) -> bool {
    hook_ws_pid(peer_id).is_some()
}

fn clean_root(root: &Path) -> io::Result<()> {
    if !unlinked_dir(root) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "sandbox root missing or reparse point",
        ));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let processes: Vec<_> = process_ids()?
            .into_iter()
            .filter_map(|pid| owned_process(root, pid))
            .collect();
        if processes.is_empty() {
            break;
        }
        for process in &processes {
            stop(process)?;
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "sandbox process cleanup deadline",
            ));
        }
    }
    fs::remove_dir_all(root)
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        if let Some(child) = self.daemon.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Err(error) = clean_root(&self.root) {
            let detail = format!(
                "sandbox cleanup {:?}: {error}; listeners {:?}",
                self.root,
                tcp_pids(self.bind.parse::<std::net::SocketAddr>().unwrap().port())
            );
            if std::thread::panicking() {
                eprintln!("{detail}");
            } else {
                panic!("{detail}");
            }
        }
    }
}

pub(crate) fn build_fixture(path: &Path, mode: &str) {
    let output = Command::new("rustc")
        .args(["--edition=2021", "--cfg", mode])
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/cli/platform/fixture.rs"
        ))
        .arg("-o")
        .arg(path)
        .output()
        .unwrap();
    assert!(output.status.success(), "fixture rustc: {:?}", output);
}

pub(crate) fn harness_output(command: &mut Command) -> Output {
    let name = format!("Local\\amesh-cli-{}", uuid::Uuid::new_v4());
    let job =
        owned(unsafe { CreateJobObjectW(std::ptr::null(), wide(OsStr::new(&name)).as_ptr()) })
            .unwrap();
    let mut limit = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limit.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    assert_ne!(
        unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&limit as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&limit) as u32,
            )
        },
        0
    );
    let state = command
        .get_envs()
        .find(|(key, _)| *key == "AMESH_STATE")
        .and_then(|(_, value)| value)
        .unwrap();
    let helper = Path::new(state)
        .parent()
        .unwrap()
        .join("harness-launch.exe");
    build_fixture(&helper, "job_launcher");
    let mut launcher = Command::new(helper);
    launcher
        .arg(name)
        .arg(command.get_program())
        .args(command.get_args());
    for (key, value) in command.get_envs() {
        if let Some(value) = value {
            launcher.env(key, value);
        } else {
            launcher.env_remove(key);
        }
    }
    if let Some(dir) = command.get_current_dir() {
        launcher.current_dir(dir);
    }
    let child = launcher
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output().unwrap());
    });
    rx.recv_timeout(Duration::from_secs(600))
        .unwrap_or_else(|_| {
            unsafe {
                TerminateJobObject(job.as_raw_handle(), 1);
            }
            panic!(
                "harness still running after 600s: {:?}",
                rx.recv_timeout(Duration::from_secs(10))
            );
        })
}
