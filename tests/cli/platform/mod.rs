#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub(crate) use unix::*;
#[cfg(windows)]
pub(crate) use windows::*;

mod endpoints;
pub(crate) use endpoints::*;

mod small;
pub(crate) use small::*;
