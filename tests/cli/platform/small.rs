use std::path::{Path, PathBuf};

pub(crate) fn resolved_path(path: &Path) -> PathBuf {
    let path = path.canonicalize().unwrap();
    #[cfg(windows)]
    {
        let text = path.to_str().unwrap();
        if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{unc}"));
        }
        if let Some(drive) = text.strip_prefix(r"\\?\") {
            return PathBuf::from(drive);
        }
    }
    path
}

#[cfg(unix)]
pub(crate) use std::os::unix::fs::{symlink as symlink_dir, symlink as symlink_file};
#[cfg(windows)]
pub(crate) use std::os::windows::fs::{symlink_dir, symlink_file};

#[cfg(unix)]
pub(crate) fn file_identity(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).unwrap().ino()
}

#[cfg(windows)]
pub(crate) fn file_identity(path: &Path) -> (u64, [u8; 16]) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::*;
    let file = std::fs::File::open(path).unwrap();
    let mut id = FILE_ID_INFO::default();
    assert_ne!(
        unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileIdInfo,
                (&mut id as *mut FILE_ID_INFO).cast(),
                std::mem::size_of_val(&id) as u32,
            )
        },
        0
    );
    (id.VolumeSerialNumber, id.FileId.Identifier)
}

#[cfg(unix)]
pub(crate) fn force_tcp_reset(client: &tokio::net::TcpStream) {
    use std::os::fd::AsRawFd;
    let linger = libc::linger {
        l_onoff: 1,
        l_linger: 0,
    };
    let result = unsafe {
        libc::setsockopt(
            client.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_LINGER,
            &linger as *const _ as *const libc::c_void,
            std::mem::size_of_val(&linger) as libc::socklen_t,
        )
    };
    assert_eq!(result, 0);
}

#[cfg(windows)]
pub(crate) fn force_tcp_reset(client: &tokio::net::TcpStream) {
    socket2::SockRef::from(client)
        .set_linger(Some(std::time::Duration::ZERO))
        .unwrap();
}

pub(crate) enum FakeGit {
    Slow,
    Grandchild,
    Mark,
    SlowMark,
}

#[cfg(unix)]
pub(crate) fn write_script(path: &Path, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, script).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
pub(crate) fn install_stream_probe(path: &Path) {
    write_script(path, "#!/bin/sh\nfor fd in 0 1 2; do\n  if [ -f /dev/fd/$fd ]; then echo file; else echo other; fi\ndone\n");
}

#[cfg(windows)]
pub(crate) fn install_stream_probe(path: &Path) {
    super::build_fixture(path, "regular_streams");
}

/* a stand-in that does not answer outlives every limit a test sets, so none ends by itself
while a test still watches it */
pub(crate) fn install_fake_git(bin: &Path, fixture: FakeGit) -> String {
    #[cfg(unix)]
    write_script(
        &bin.join("git"),
        match fixture {
            FakeGit::Slow => "#!/bin/sh\nexec /bin/sleep 600\n",
            FakeGit::Grandchild => {
                "#!/bin/sh\n/bin/sleep 600 &\necho $! > \"$AMESH_TEST_GIT_PID\"\nprintf '.git\\n'\n"
            }
            FakeGit::Mark => "#!/bin/sh\necho called >> \"$AMESH_TEST_GIT_MARK\"\nexit 1\n",
            /* the test kills its caller while it runs, so it ends with the sandbox */
            FakeGit::SlowMark => {
                "#!/bin/sh\necho called >> \"$AMESH_TEST_GIT_MARK\"\nwhile [ -e \"$AMESH_TEST_GIT_MARK\" ]; do /bin/sleep 1; done\n"
            }
        },
    );
    #[cfg(windows)]
    super::build_fixture(
        &bin.join("git.exe"),
        match fixture {
            FakeGit::Slow => "git_slow",
            FakeGit::Grandchild => "git_grandchild",
            FakeGit::Mark => "git_mark",
            FakeGit::SlowMark => "git_slow_mark",
        },
    );
    prepend_path(bin)
}

fn prepend_path(bin: &Path) -> String {
    #[cfg(unix)]
    return format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    #[cfg(windows)]
    std::env::join_paths(std::iter::once(bin.to_owned()).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))
    .unwrap()
    .into_string()
    .unwrap()
}

pub(crate) fn install_slow_version_probe(bin: &Path) -> String {
    #[cfg(unix)]
    {
        write_script(&bin.join("opencode"), "#!/bin/sh\nexec /bin/sleep 600\n");
        format!("{}:{}", bin.display(), std::env::var("PATH").unwrap())
    }
    #[cfg(windows)]
    {
        super::build_fixture(&bin.join("opencode.exe"), "slow_version");
        prepend_path(bin)
    }
}

pub(crate) fn legacy_sleeper(root: &Path) -> std::process::Child {
    #[cfg(unix)]
    {
        let _ = root;
        std::process::Command::new("sleep")
            .arg("600")
            .spawn()
            .unwrap()
    }
    #[cfg(windows)]
    {
        let helper = root.join("legacy.exe");
        super::build_fixture(&helper, "sleeper");
        std::process::Command::new(helper).spawn().unwrap()
    }
}
