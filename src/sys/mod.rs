/* Everything that names the operating system lives below this module. Each platform file
offers the same functions, and the rest of the program calls them without knowing which
one it got. What is the same on every platform so far stays in this file until a platform
needs its own. */
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::*;

#[cfg(test)]
mod tests;

/* a program found by its name on PATH, ready for its arguments */
pub(crate) fn program(name: &str) -> Command {
    Command::new(name)
}

/* the path with every link and relative step resolved: the form paths are compared in */
pub(crate) fn canonical(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    fs::canonicalize(path)
}

/* puts a file in another's place in one step */
pub(crate) fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    fs::rename(from, to)
}

/* whether anything is at the name a local endpoint goes by */
pub(crate) fn local_endpoint_exists(path: &Path) -> bool {
    path.exists()
}
