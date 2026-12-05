/* Everything that names the operating system lives below this module. Each platform file
offers the same functions, and the rest of the program calls them without knowing which
one it got. What is the same on every platform so far stays in this file until a platform
needs its own. */
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::*;

#[cfg(not(unix))]
mod other;
#[cfg(not(unix))]
pub(crate) use other::*;

#[cfg(test)]
mod tests;

/* the user's home directory, as the environment names it */
pub(crate) fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/* one word of a command line, for the shell that runs an installed hook */
pub(crate) fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\"'\"'"))
}

/* whether one of the PATH directories holds a program of this name */
pub(crate) fn on_path(binary: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|path| path.join(binary).is_file()))
}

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
