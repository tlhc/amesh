#[cfg(unix)]
mod native {
    use std::fs;
    use std::path::{Path, PathBuf};

    pub(crate) use std::os::unix::net::UnixListener as ClaudeListener;
    pub(crate) use std::os::unix::net::{UnixListener as CodexListener, UnixStream as CodexStream};
    pub(crate) use tokio::net::UnixListener as AsyncCodexListener;
    pub(crate) use tokio::net::UnixListener as AsyncClaudeListener;

    pub(crate) fn inbox_name(path: PathBuf) -> PathBuf {
        path
    }

    pub(crate) struct DeadInbox;

    pub(crate) fn dead_inbox(path: &Path) -> DeadInbox {
        drop(std::os::unix::net::UnixDatagram::bind(path).unwrap());
        DeadInbox
    }

    pub(crate) fn stale_inbox(path: &Path) -> DeadInbox {
        fs::write(path, b"").unwrap();
        DeadInbox
    }

    pub(crate) fn live_inbox(path: &Path) -> ClaudeListener {
        let fresh = path.with_extension("new");
        let listener = ClaudeListener::bind(&fresh).unwrap();
        fs::rename(&fresh, path).unwrap();
        listener.set_nonblocking(true).unwrap();
        listener
    }

    pub(crate) fn revive_async_inbox(path: &Path) -> AsyncClaudeListener {
        let replacement = path.with_extension("ready");
        let listener = AsyncClaudeListener::bind(&replacement).unwrap();
        fs::rename(&replacement, path).unwrap();
        listener
    }
}

#[cfg(windows)]
mod native {
    use async_io::Async;
    use socket2::{Domain, SockAddr, Socket, Type};
    use std::fs::{File, OpenOptions};
    use std::io::{self, BufRead, BufReader, Read, Write};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, AsSocket, BorrowedSocket, FromRawHandle};
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
    use tokio_util::compat::{Compat, FuturesAsyncReadCompatExt};
    use windows_sys::Win32::{
        Foundation::*, Storage::FileSystem::PIPE_ACCESS_INBOUND, System::Pipes::*,
    };

    pub(crate) fn inbox_name(path: PathBuf) -> PathBuf {
        use sha2::{Digest, Sha256};
        PathBuf::from(format!(
            r"\\.\pipe\amesh-cli-{:x}",
            Sha256::digest(path.to_string_lossy().as_bytes())
        ))
    }

    pub(crate) struct CodexStream(Socket);

    impl CodexStream {
        pub(crate) fn connect(path: impl AsRef<Path>) -> io::Result<Self> {
            let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
            socket.connect(&SockAddr::unix(path)?)?;
            Ok(Self(socket))
        }
    }

    impl Read for CodexStream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            (&self.0).read(buf)
        }
    }

    impl Write for CodexStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            (&self.0).write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            (&self.0).flush()
        }
    }

    impl AsSocket for CodexStream {
        fn as_socket(&self) -> BorrowedSocket<'_> {
            self.0.as_socket()
        }
    }

    // Read and Write only borrow the socket.
    unsafe impl async_io::IoSafe for CodexStream {}

    pub(crate) struct CodexListener(Socket);

    impl CodexListener {
        pub(crate) fn bind(path: impl AsRef<Path>) -> io::Result<Self> {
            let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
            socket.bind(&SockAddr::unix(path)?)?;
            socket.listen(128)?;
            Ok(Self(socket))
        }

        pub(crate) fn set_nonblocking(&self, value: bool) -> io::Result<()> {
            self.0.set_nonblocking(value)
        }

        pub(crate) fn incoming(&self) -> impl Iterator<Item = io::Result<CodexStream>> + '_ {
            std::iter::from_fn(|| Some(self.0.accept().map(|(stream, _)| CodexStream(stream))))
        }
    }

    pub(crate) struct AsyncCodexListener(Async<Socket>);

    impl AsyncCodexListener {
        pub(crate) fn bind(path: impl AsRef<Path>) -> io::Result<Self> {
            Self::from_std(CodexListener::bind(path)?)
        }

        pub(crate) fn from_std(listener: CodexListener) -> io::Result<Self> {
            Ok(Self(Async::new(listener.0)?))
        }

        pub(crate) async fn accept(&self) -> io::Result<(Compat<Async<CodexStream>>, SockAddr)> {
            let (stream, address) = self.0.read_with(|socket| socket.accept()).await?;
            Ok((Async::new(CodexStream(stream))?.compat(), address))
        }
    }

    const TOKEN: &str = "cli-test-inbox-token";

    fn check_auth(line: &str) -> io::Result<()> {
        let value: serde_json::Value = serde_json::from_str(line)?;
        if value == serde_json::json!({"type":"auth","token":TOKEN}) {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "bad test inbox auth",
            ))
        }
    }

    fn pipe(path: &Path, instances: u32) -> io::Result<File> {
        let name: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let handle = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_INBOUND,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
                instances,
                65536,
                65536,
                0,
                std::ptr::null(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_handle(handle) })
    }

    fn set_pipe_mode(file: &File, nonblocking: bool) -> io::Result<()> {
        let mode = if nonblocking { PIPE_NOWAIT } else { PIPE_WAIT };
        if unsafe {
            SetNamedPipeHandleState(
                file.as_raw_handle(),
                &mode,
                std::ptr::null(),
                std::ptr::null(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(crate) struct ClaudeStream(BufReader<File>);

    impl ClaudeStream {
        pub(crate) fn set_nonblocking(&self, value: bool) -> io::Result<()> {
            set_pipe_mode(self.0.get_ref(), value)
        }
    }

    impl Read for ClaudeStream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.0.read(buf)
        }
    }

    pub(crate) struct ClaudeListener {
        path: PathBuf,
        next: Mutex<File>,
    }

    impl ClaudeListener {
        pub(crate) fn bind(path: impl AsRef<Path>) -> io::Result<Self> {
            let path = path.as_ref().to_owned();
            let next = Mutex::new(pipe(&path, PIPE_UNLIMITED_INSTANCES)?);
            Ok(Self { path, next })
        }

        pub(crate) fn set_nonblocking(&self, value: bool) -> io::Result<()> {
            set_pipe_mode(&self.next.lock().unwrap(), value)
        }

        pub(crate) fn accept(&self) -> io::Result<(ClaudeStream, ())> {
            let mut next = self.next.lock().unwrap();
            if unsafe { ConnectNamedPipe(next.as_raw_handle(), std::ptr::null_mut()) } == 0 {
                let error = io::Error::last_os_error();
                match error.raw_os_error().map(|code| code as u32) {
                    Some(ERROR_PIPE_CONNECTED | ERROR_NO_DATA) => {}
                    Some(ERROR_PIPE_LISTENING) => return Err(io::ErrorKind::WouldBlock.into()),
                    _ => return Err(error),
                }
            }
            let file = std::mem::replace(&mut *next, pipe(&self.path, PIPE_UNLIMITED_INSTANCES)?);
            drop(next);
            set_pipe_mode(&file, false)?;
            let mut reader = BufReader::new(file);
            let mut line = String::new();
            reader.read_line(&mut line)?;
            check_auth(&line)?;
            Ok((ClaudeStream(reader), ()))
        }
    }

    pub(crate) struct DeadInbox {
        _server: File,
        _client: File,
    }

    pub(crate) fn dead_inbox(path: &Path) -> DeadInbox {
        let server = pipe(path, 1).unwrap();
        let client = OpenOptions::new().write(true).open(path).unwrap();
        DeadInbox {
            _server: server,
            _client: client,
        }
    }

    pub(crate) fn stale_inbox(path: &Path) -> DeadInbox {
        dead_inbox(path)
    }

    pub(crate) fn live_inbox(path: &Path) -> ClaudeListener {
        let listener = ClaudeListener::bind(path).unwrap();
        listener.set_nonblocking(true).unwrap();
        listener
    }

    #[derive(Debug)]
    pub(crate) struct AsyncClaudeListener {
        path: PathBuf,
        next: tokio::sync::Mutex<NamedPipeServer>,
    }

    fn async_pipe(path: &Path) -> io::Result<NamedPipeServer> {
        ServerOptions::new()
            .access_inbound(true)
            .access_outbound(false)
            .reject_remote_clients(true)
            .create(path)
    }

    impl AsyncClaudeListener {
        pub(crate) fn bind(path: impl AsRef<Path>) -> io::Result<Self> {
            let path = path.as_ref().to_owned();
            let next = tokio::sync::Mutex::new(async_pipe(&path)?);
            Ok(Self { path, next })
        }

        pub(crate) async fn accept(
            &self,
        ) -> io::Result<(tokio::io::BufReader<NamedPipeServer>, ())> {
            use tokio::io::AsyncBufReadExt;
            let mut next = self.next.lock().await;
            next.connect().await?;
            let server = std::mem::replace(&mut *next, async_pipe(&self.path)?);
            drop(next);
            let mut reader = tokio::io::BufReader::new(server);
            let mut line = String::new();
            reader.read_line(&mut line).await?;
            check_auth(&line)?;
            Ok((reader, ()))
        }
    }

    pub(crate) fn revive_async_inbox(path: &Path) -> AsyncClaudeListener {
        AsyncClaudeListener::bind(path).unwrap()
    }
}

pub(crate) use native::*;
