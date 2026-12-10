#[cfg(job_launcher)]
fn main() {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::process::Command;
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenJobObjectW(access: u32, inherit: i32, name: *const u16) -> *mut c_void;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        fn GetCurrentProcess() -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }
    let mut args = std::env::args_os().skip(1);
    let name: Vec<_> = args.next().unwrap().encode_wide().chain(Some(0)).collect();
    unsafe {
        let job = OpenJobObjectW(1, 0, name.as_ptr());
        assert!(!job.is_null());
        assert_ne!(AssignProcessToJobObject(job, GetCurrentProcess()), 0);
        CloseHandle(job);
    }
    let status = Command::new(args.next().unwrap())
        .args(args)
        .status()
        .unwrap();
    std::process::exit(status.code().unwrap_or(1));
}

#[cfg(regular_streams)]
fn main() {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(which: u32) -> *mut c_void;
        fn GetFileType(handle: *mut c_void) -> u32;
    }
    for which in [-10i32, -11, -12] {
        let kind = unsafe { GetFileType(GetStdHandle(which as u32)) };
        println!("{}", if kind == 1 { "file" } else { "other" });
    }
}

#[cfg(any(git_slow, git_grandchild, git_mark, git_delayed_mark))]
fn main() {
    use std::{env, fs, io::Write, process::Command, thread, time::Duration};
    if env::args().nth(1).as_deref() == Some("--fixture-child") || cfg!(git_slow) {
        thread::sleep(Duration::from_secs(4));
    } else if cfg!(git_grandchild) {
        let child = Command::new(env::current_exe().unwrap())
            .arg("--fixture-child")
            .spawn()
            .unwrap();
        fs::write(
            env::var_os("AMESH_TEST_GIT_PID").unwrap(),
            child.id().to_string(),
        )
        .unwrap();
        println!(".git");
    } else if cfg!(git_mark) {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(env::var_os("AMESH_TEST_GIT_MARK").unwrap())
            .unwrap();
        writeln!(file, "called").unwrap();
        std::process::exit(1);
    } else {
        fs::write(env::var_os("AMESH_TEST_GIT_MARK").unwrap(), b"started\n").unwrap();
        thread::sleep(Duration::from_millis(1800));
        println!(".git");
    }
}

#[cfg(slow_version)]
fn main() {
    std::thread::sleep(std::time::Duration::from_secs(120));
}

#[cfg(park_parent)]
fn main() {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut args = std::env::args_os().skip(1);
    let program = args.next().unwrap();
    let peer = args.next().unwrap();
    let seconds = args.next().unwrap().to_str().unwrap().parse().unwrap();
    let child = Command::new(program)
        .args(["hook", "ws", "--peer-id"])
        .arg(peer)
        .args(["--backend", "codex"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    println!("{}", child.id());
    std::io::stdout().flush().unwrap();
    std::thread::sleep(std::time::Duration::from_secs(seconds));
}

#[cfg(sleep_30)]
fn main() {
    std::thread::sleep(std::time::Duration::from_secs(30));
}
