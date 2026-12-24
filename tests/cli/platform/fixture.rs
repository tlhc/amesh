#[cfg(any(job_launcher, node_script))]
fn main() {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::process::Command;

    #[repr(C)]
    struct BasicLimits {
        process_time: i64,
        job_time: i64,
        flags: u32,
        min_working_set: usize,
        max_working_set: usize,
        active_process_limit: u32,
        affinity: usize,
        priority: u32,
        scheduling: u32,
    }
    #[repr(C)]
    struct ExtendedLimits {
        basic: BasicLimits,
        io_counters: [u64; 6],
        memory_limits: [usize; 4],
    }
    const ASSIGN_PROCESS: u32 = 1;
    const KILL_ON_JOB_CLOSE: u32 = 0x2000;
    const EXTENDED_LIMIT_INFORMATION: i32 = 9;

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenJobObjectW(access: u32, inherit: i32, name: *const u16) -> *mut c_void;
        fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            job: *mut c_void,
            class: i32,
            info: *const c_void,
            length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        fn GetCurrentProcess() -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }
    let mut args = std::env::args_os().skip(1).peekable();
    let (job, mut command) = if cfg!(job_launcher) {
        let name: Vec<_> = args.next().unwrap().encode_wide().chain(Some(0)).collect();
        let job = unsafe { OpenJobObjectW(ASSIGN_PROCESS, 0, name.as_ptr()) };
        (job, Command::new(args.next().unwrap()))
    } else {
        /* Windows cannot exec over this native wrapper; its descendants must go
        when the wrapper is killed, just as the Unix shell's exec target would. */
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        assert!(!job.is_null());
        let mut limits: ExtendedLimits = unsafe { std::mem::zeroed() };
        limits.basic.flags = KILL_ON_JOB_CLOSE;
        assert_ne!(
            unsafe {
                SetInformationJobObject(
                    job,
                    EXTENDED_LIMIT_INFORMATION,
                    (&limits as *const ExtendedLimits).cast(),
                    std::mem::size_of_val(&limits) as u32,
                )
            },
            0
        );
        let mut command = Command::new(std::env::var_os("AMESH_TEST_NODE").unwrap());
        if args.peek().is_some_and(|arg| arg == "--amesh-lane") {
            args.next();
        } else {
            command.arg(std::env::current_exe().unwrap().with_extension("cjs"));
        }
        (job, command)
    };
    unsafe {
        assert!(!job.is_null());
        assert_ne!(AssignProcessToJobObject(job, GetCurrentProcess()), 0);
        if cfg!(job_launcher) {
            /* Parent retains the named job; an unnamed wrapper's job dies with this process. */
            CloseHandle(job);
        }
    }
    let status = command.args(args).status().unwrap();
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
        thread::sleep(Duration::from_secs(120));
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
