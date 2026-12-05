/* What the program did on a platform without its own file here, kept as it was: these are
the answers of one that cannot tell, and whatever is missing from this file does not build
there yet. */
use std::fs::OpenOptions;
use std::io;
use std::path::Path;
use std::process::{Child, Command};
use std::time::Duration;

/* no stream reaches a local endpoint here, so this type has no value */
pub(crate) enum LocalConn {}

impl io::Write for LocalConn {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        match *self {}
    }

    fn flush(&mut self) -> io::Result<()> {
        match *self {}
    }
}

pub(crate) fn connect_local_blocking(_: &str, _: Duration) -> io::Result<LocalConn> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "local sockets are not available on this platform",
    ))
}

pub(crate) fn spawn_detached(command: &mut Command) -> io::Result<Option<Child>> {
    command.spawn().map(Some)
}

pub(crate) const REPLACES_PROCESS: bool = false;

pub(crate) fn replace_process(_: &Path, _: &str) -> io::Error {
    io::Error::from(io::ErrorKind::Unsupported)
}

/* no file is told apart here, so this type has no value */
#[derive(PartialEq, Eq)]
pub(crate) enum FileId {}

pub(crate) fn file_identity(_: &Path) -> Option<FileId> {
    None
}

pub(crate) fn build_of(_: &Path) -> Option<String> {
    None
}

pub(crate) fn pid_confirmed_dead(_: u32) -> bool {
    false
}

/* no starter is watched here, so this type has no value */
pub(crate) enum Starter {}

pub(crate) fn watch_starter(_: Option<&str>) -> Option<Starter> {
    None
}

impl Starter {
    pub(crate) fn gone(&self) -> bool {
        match *self {}
    }
}

pub(crate) fn parent_id() -> Option<u32> {
    None
}

pub(crate) fn private(_: &mut OpenOptions) {}
