use std::fs;
use std::path::{Path, PathBuf};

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
        .arg("5")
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
