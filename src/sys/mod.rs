/* Everything that names the operating system lives below this module. Each platform file
offers the same functions, and the rest of the program calls them without knowing which
one it got. What is the same on every platform so far stays in this file. */
use std::path::PathBuf;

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
