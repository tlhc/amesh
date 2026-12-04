/* What the program did on a platform without its own file here, kept as it was: these are
the answers of one that cannot tell, and whatever is missing from this file does not build
there yet. */
use std::ffi::CStr;
use std::fs::OpenOptions;
use std::io;
use std::path::Path;
use std::process::Command;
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

pub(crate) fn detach(_: &mut Command) {}

pub(crate) const REPLACES_PROCESS: bool = false;

pub(crate) fn replace_process(_: &Path, _: &CStr) -> io::Error {
    io::Error::from(io::ErrorKind::Unsupported)
}

pub(crate) fn file_identity(_: &Path) -> Option<(u64, u64)> {
    None
}

pub(crate) fn build_of(_: &Path) -> Option<String> {
    None
}

pub(crate) fn pid_confirmed_dead(_: u32) -> bool {
    false
}

pub(crate) fn parent_id() -> Option<u32> {
    None
}

pub(crate) fn private(_: &mut OpenOptions) {}
