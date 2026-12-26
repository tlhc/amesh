use super::super::{Sandbox, STUCK};
use socket2::{Domain, Socket, Type};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, AsRawSocket, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use windows_sys::Wdk::System::Threading::{
    NtQueryInformationProcess, ProcessCommandLineInformation,
};
use windows_sys::Win32::{
    Foundation::*,
    NetworkManagement::IpHelper::*,
    Networking::WinSock::*,
    Storage::FileSystem::{
        DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    },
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

/* a sandbox root is this, a separator and its port: short, because the Codex socket path
under it has to fit the 107 bytes of an AF_UNIX address */
fn parent_dir() -> PathBuf {
    std::env::temp_dir().join("amx")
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

/* Windows has no fork, so no child inherits a descriptor of ours */
pub(crate) fn stage_executable(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::copy(from, to).map(drop)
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
        /* a root no sweep could remove keeps its port */
        if parent_dir().join(port.to_string()).exists() {
            continue;
        }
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

pub(crate) fn sandbox_root(port: u16) -> PathBuf {
    let parent = parent_dir();
    fs::create_dir_all(&parent).unwrap();
    assert!(unlinked_dir(&parent));
    let root = parent.join(port.to_string());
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
        /* what older runs left behind is worth a few seconds in all, however much it is */
        let patience = Duration::from_secs(5);
        let deadline = Instant::now() + patience;
        for item in fs::read_dir(parent).into_iter().flatten().flatten() {
            if Instant::now() >= deadline {
                break;
            }
            let name = item.file_name();
            let Some(port) = name.to_str().and_then(|name| name.parse::<u16>().ok()) else {
                continue;
            };
            if !(20000..32000).contains(&port) || name.to_str() != Some(&port.to_string()) {
                continue;
            }
            if owner_gone(&item.path()) != Some(true) {
                continue;
            }
            let Some(_lease) = lease_port(port) else {
                continue;
            };
            if owner_gone(&item.path()) == Some(true) {
                sweep_stale_root(&item.path(), deadline);
            }
        }
    });
}

fn sweep_stale_root(root: &Path, deadline: Instant) {
    if let Err(error) = clean_root(root, deadline, |_| {}) {
        eprintln!("stale sandbox {root:?}: {error}");
    }
}

#[test]
fn windows_stale_sweep_tolerates_a_locked_root() {
    let sandbox = Sandbox::new();
    let root = sandbox.root.join("stale");
    let held = held_directory(&root);
    sweep_stale_root(&root, Instant::now());
    assert!(root.exists());
    drop(held);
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
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    })
    .ok()?;
    let handle = process.as_raw_handle();
    let image = image_path(handle).ok()?;
    let root_created = fs::metadata(root).ok()?.creation_time();
    (started(handle).ok()? >= root_created
        && owns_image(root, &image)
        && unsafe { WaitForSingleObject(handle, 0) } == WAIT_TIMEOUT)
        .then_some(process)
}

const STUCK_MS: u32 = STUCK.as_millis() as u32;

fn stop(process: &OwnedHandle, deadline: Instant) -> io::Result<()> {
    let left = || {
        deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u32
    };
    let query = process.as_raw_handle();
    if unsafe { WaitForSingleObject(query, 0) } == WAIT_OBJECT_0 {
        return Ok(());
    }
    /* The verified query handle stays open, so the PID cannot identify a different process. */
    let pid = unsafe { GetProcessId(query) };
    let exited_after_error = |error: &io::Error| {
        let wait = if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
            left()
        } else {
            0
        };
        (unsafe { WaitForSingleObject(query, wait) }) == WAIT_OBJECT_0
    };
    let control =
        match owned(unsafe { OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid) }) {
            Ok(handle) => handle,
            Err(error) if exited_after_error(&error) => return Ok(()),
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("owned process {pid} cannot be opened for control: {error}"),
                ))
            }
        };
    let handle = control.as_raw_handle();
    if unsafe { TerminateProcess(handle, 1) } == 0 {
        let error = io::Error::last_os_error();
        if !exited_after_error(&error) {
            return Err(error);
        }
    }
    if unsafe { WaitForSingleObject(handle, left()) } != WAIT_OBJECT_0 {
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
            stop(&process, Instant::now() + STUCK).unwrap();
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
    if status == STATUS_PROCESS_IS_TERMINATING {
        return None;
    }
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
    if status == STATUS_PROCESS_IS_TERMINATING {
        return None;
    }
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

#[test]
fn windows_query_finds_and_reaps_a_live_owned_child() {
    let sandbox = Sandbox::new();
    let other = sandbox.root.join("other");
    fs::create_dir(&other).unwrap();
    let helper = sandbox.root.join("owned.exe");
    build_fixture(&helper, "sleeper");
    let peer = sandbox.id("owned-probe");
    let mut child = super::super::KillChild(Some(
        Command::new(helper)
            .args(["hook", "ws", "--peer-id", peer])
            .spawn()
            .unwrap(),
    ));
    let pid = child.0.as_ref().unwrap().id();
    let query = owned_process(&sandbox.root, pid).expect("live child is owned");
    assert_eq!(hook_ws_pid(peer), Some(pid.to_string()));
    assert!(owned_process(&other, pid).is_none());
    stop(&query, Instant::now() + STUCK).unwrap();
    assert_eq!(
        unsafe { WaitForSingleObject(query.as_raw_handle(), STUCK_MS) },
        WAIT_OBJECT_0,
        "owned live child did not exit after stop"
    );
    child.0.as_mut().unwrap().wait().unwrap();
    assert!(!hook_ws_alive(peer));
}

fn delete_blocked(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(code) if code == ERROR_SHARING_VIOLATION as i32 || code == ERROR_ACCESS_DENIED as i32)
}

fn cleanup_diagnostics(root: &Path) -> String {
    /* Probe DELETE access without altering the remaining paths. */
    let mut paths = vec![root.to_owned()];
    let mut blocked = Vec::new();
    let mut remaining = Vec::new();
    while let Some(path) = paths.pop() {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        remaining.push(path.clone());
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            continue;
        }
        if meta.is_dir() {
            paths.extend(
                fs::read_dir(&path)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|entry| entry.path()),
            );
        }
        if let Err(error) = fs::OpenOptions::new()
            .access_mode(DELETE)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&path)
        {
            if delete_blocked(&error) {
                blocked.push((path, error.raw_os_error()));
            }
        }
    }
    let owned_now = process_ids().map(|pids| {
        pids.into_iter()
            .filter_map(|pid| {
                let process = owned_process(root, pid)?;
                let handle = process.as_raw_handle();
                Some((pid, started(handle).ok(), image_path(handle).ok()))
            })
            .collect::<Vec<_>>()
    });
    format!(
        "delete blockers {blocked:?}; remaining {remaining:?}; verified owned live {owned_now:?}"
    )
}

#[test]
fn windows_cleanup_names_a_file_held_without_delete_sharing() {
    let sandbox = Sandbox::new();
    let path = sandbox.root.join("locked");
    let file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(&path)
        .unwrap();
    let detail = cleanup_diagnostics(&sandbox.root);
    assert!(
        detail
            .split_once("; remaining ")
            .unwrap()
            .0
            .contains("locked"),
        "{detail}"
    );
    drop(file);
}

fn held_directory(path: &Path) -> fs::File {
    fs::create_dir(path).unwrap();
    fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .unwrap()
}

#[test]
fn windows_cleanup_retries_a_transient_root_sharing_violation() {
    let sandbox = Sandbox::new();
    let root = sandbox.root.join("held-root");
    let mut held = Some(held_directory(&root));
    let detail = cleanup_diagnostics(&root);
    assert!(
        detail
            .split_once("; remaining ")
            .unwrap()
            .0
            .contains("held-root"),
        "{detail}"
    );
    let mut retries = 0;
    let result = clean_root(&root, Instant::now() + STUCK, |event| {
        if matches!(event, CleanupEvent::Retrying(code) if code == ERROR_SHARING_VIOLATION as i32) {
            retries += 1;
            drop(held.take());
        }
    });
    assert!(retries > 0, "expected a sharing violation before release");
    result.expect("a temporary root sharing violation must clear inside the cleanup deadline");
    assert!(!root.exists());
}

#[test]
fn windows_cleanup_fails_on_a_persistent_root_sharing_violation() {
    let sandbox = Sandbox::new();
    let root = sandbox.root.join("held-root");
    let held = held_directory(&root);
    let patience = Duration::from_millis(150);
    let error = clean_root(&root, Instant::now() + patience, |_| {}).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(ERROR_SHARING_VIOLATION as i32));
    assert!(
        root.exists(),
        "a held directory must not be reported as removed"
    );
    drop(held);
}

#[test]
fn windows_cleanup_rescans_for_a_late_owned_process() {
    let sandbox = Sandbox::new();
    let source = sandbox.root.join("late-source.exe");
    build_fixture(&source, "sleeper");
    let root = sandbox.root.join("held-root");
    let mut held = Some(held_directory(&root));
    let mut child = super::super::KillChild(None);
    let result = clean_root(&root, Instant::now() + STUCK, |event| {
        if !matches!(event, CleanupEvent::Retrying(_)) {
            return;
        }
        let Some(holder) = held.take() else { return };
        /* runs on each failed removal; taking the holder makes it act once */
        let executable = root.join("late.exe");
        fs::copy(&source, &executable).unwrap();
        child.0 = Some(Command::new(executable).current_dir(&root).spawn().unwrap());
        assert!(
            owned_process(&root, child.0.as_ref().unwrap().id()).is_some(),
            "late child must be live and owned before releasing the directory"
        );
        drop(holder);
    });
    result.expect("cleanup must rescan and stop the late owned process");
    assert!(
        child
            .0
            .as_mut()
            .expect("sharing violation barrier must run")
            .try_wait()
            .unwrap()
            .is_some(),
        "late owned child must have exited"
    );
    assert!(!root.exists());
}

#[test]
fn windows_cleanup_retries_access_denied_from_a_late_image() {
    let sandbox = Sandbox::new();
    let root = sandbox.root.join("late-image");
    fs::create_dir(&root).unwrap();
    let executable = root.join("late.exe");
    build_fixture(&executable, "sleeper");
    let mut child = super::super::KillChild(None);
    let mut denied = false;
    let result = clean_root(&root, Instant::now() + STUCK, |event| {
        match event {
            CleanupEvent::BeforeRemove if child.0.is_none() => {
                /* A live image appears after the empty scan, with cwd outside this root. */
                child.0 = Some(
                    Command::new(&executable)
                        .current_dir(&sandbox.root)
                        .spawn()
                        .unwrap(),
                );
                assert!(owned_process(&root, child.0.as_ref().unwrap().id()).is_some());
            }
            CleanupEvent::Retrying(code) => {
                assert_eq!(code, ERROR_ACCESS_DENIED as i32);
                denied = true;
            }
            _ => {}
        }
    });
    result.expect("access denied from a late image must clear after rescan");
    assert!(denied, "fixture must exercise error 5");
    assert!(child.0.as_mut().unwrap().try_wait().unwrap().is_some());
    assert!(!root.exists());
}

enum CleanupEvent {
    BeforeRemove,
    Retrying(i32),
}

fn clean_root(
    root: &Path,
    deadline: Instant,
    mut observe: impl FnMut(CleanupEvent),
) -> io::Result<()> {
    if !unlinked_dir(root) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "sandbox root missing or reparse point",
        ));
    }
    loop {
        let processes: Vec<_> = process_ids()?
            .into_iter()
            .filter_map(|pid| owned_process(root, pid))
            .collect();
        if processes.is_empty() {
            observe(CleanupEvent::BeforeRemove);
            match fs::remove_dir_all(root) {
                Err(error) if delete_blocked(&error) && Instant::now() < deadline => {
                    /* A late or terminating process can still hold the directory after the scan. */
                    observe(CleanupEvent::Retrying(error.raw_os_error().unwrap()));
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }
                result => return result,
            }
        }
        for process in &processes {
            stop(process, deadline)?;
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "sandbox process cleanup deadline",
            ));
        }
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        if let Some(child) = self.daemon.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Err(error) = clean_root(&self.root, Instant::now() + STUCK, |_| {}) {
            let blockers = if delete_blocked(&error) {
                cleanup_diagnostics(&self.root)
            } else {
                String::new()
            };
            let detail = format!(
                "sandbox cleanup {:?}: {error}; listeners {:?}; {blockers}",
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

#[test]
fn windows_node_fixture_forwards_streams_and_reaps_its_child() {
    use std::io::{BufRead, Write};
    use std::process::Stdio;
    let sandbox = Sandbox::new();
    let helper = sandbox.root.join("node-probe.exe");
    let node = Command::new("node")
        .args(["-p", "process.execPath"])
        .output()
        .unwrap();
    assert!(node.status.success());
    let node = PathBuf::from(String::from_utf8(node.stdout).unwrap().trim());
    build_fixture(&helper, "node_script");
    let script = helper.with_extension("cjs");
    fs::write(&script, "process.stdout.write(process.argv[2] + ':' + require('fs').readFileSync(0, 'utf8')); process.exit(7)").unwrap();
    let mut child = Command::new(&helper)
        .arg("with space")
        .env("AMESH_TEST_NODE", &node)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"stdin").unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(output.stdout, b"with space:stdin");

    fs::write(
        &script,
        "console.log(process.pid); setInterval(() => {}, 1000)",
    )
    .unwrap();
    let mut child = super::super::KillChild(Some(
        Command::new(&helper)
            .env("AMESH_TEST_NODE", &node)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    let mut line = String::new();
    std::io::BufReader::new(child.0.as_mut().unwrap().stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let pid = line.trim().parse().unwrap();
    let query = owned(unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    })
    .unwrap();
    assert_eq!(
        image_path(query.as_raw_handle())
            .unwrap()
            .canonicalize()
            .unwrap(),
        node.canonicalize().unwrap()
    );
    child.stop();
    let gone = unsafe { WaitForSingleObject(query.as_raw_handle(), STUCK_MS) } == WAIT_OBJECT_0;
    if !gone {
        stop(&query, Instant::now() + STUCK).unwrap();
    }
    assert!(
        gone,
        "the fixture's Node child must die with the native wrapper"
    );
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
    let root = Path::new(state).parent().unwrap();
    let helper = root.join("harness-launch.exe");
    build_fixture(&helper, "job_launcher");
    let node_fixture = root.join("node-fixture.exe");
    build_fixture(&node_fixture, "node_script");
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
    launcher.env("AMESH_TEST_NODE_FIXTURE", node_fixture);
    /* Regular-file streams let us observe launcher exit even if a descendant still
    holds a standard handle. Terminate and drain the contained job before reading. */
    let stdout = root.join("harness.stdout");
    let stderr = root.join("harness.stderr");
    let mut child = launcher
        .stdout(fs::File::create(&stdout).unwrap())
        .stderr(fs::File::create(&stderr).unwrap())
        .spawn()
        .unwrap();
    let limit = Duration::from_secs(600);
    let started = Instant::now();
    let (mut printed, mut since) = (0, started);
    let (status, timed_out) = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break (status, false);
        }
        let now = fs::metadata(&stdout).unwrap().len();
        if now != printed {
            (printed, since) = (now, Instant::now());
        }
        if since.elapsed() >= limit || started.elapsed() >= limit * 6 {
            unsafe {
                TerminateJobObject(job.as_raw_handle(), 1);
            }
            let _ = child.kill();
            break (child.wait().unwrap(), true);
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_ne!(unsafe { TerminateJobObject(job.as_raw_handle(), 1) }, 0);
    let deadline = Instant::now() + STUCK;
    loop {
        let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        assert_ne!(
            unsafe {
                QueryInformationJobObject(
                    job.as_raw_handle(),
                    JobObjectBasicAccountingInformation,
                    (&mut accounting as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                    std::mem::size_of_val(&accounting) as u32,
                    std::ptr::null_mut(),
                )
            },
            0
        );
        if accounting.ActiveProcesses == 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "contained harness job did not exit"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let output = Output {
        status,
        stdout: fs::read(stdout).unwrap(),
        stderr: fs::read(stderr).unwrap(),
    };
    assert!(
        !timed_out,
        "harness still running after {:?}, silent for {:?}: {output:?}",
        started.elapsed(),
        since.elapsed()
    );
    output
}
