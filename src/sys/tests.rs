use std::fs;
use std::path::{Path, PathBuf};

/* The words that give a line away when it reaches for one platform: a call or a type of its
own, or a switch between platforms. This looks for these words and nothing else: a comment
that carries one is reported too, and a name broken over two lines is not. */
fn platform_named(line: &str) -> Option<&'static str> {
    const CALLS: [&str; 9] = [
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
