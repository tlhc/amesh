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

    /* Unix replaces the socket by rename, so the name never goes missing: the live listener is
    bound beside the dead one and renamed over it. There is nothing to release - the marker holds
    no handle and the rename already replaced the file */
    pub(crate) fn swap_inbox(_dead: DeadInbox, path: &Path) -> ClaudeListener {
        live_inbox(path)
    }

    pub(crate) fn live_inbox(path: &Path) -> ClaudeListener {
        let fresh = path.with_extension("new");
        let listener = ClaudeListener::bind(&fresh).unwrap();
        fs::rename(&fresh, path).unwrap();
        listener.set_nonblocking(true).unwrap();
        listener
    }

    pub(crate) fn drain_inbox_connections(listener: &ClaudeListener) -> usize {
        let mut seen = 0;
        while listener.accept().is_ok() {
            seen += 1;
        }
        seen
    }

    pub(crate) fn revive_async_inbox(_dead: DeadInbox, path: &Path) -> AsyncClaudeListener {
        let replacement = path.with_extension("ready");
        let listener = AsyncClaudeListener::bind(&replacement).unwrap();
        fs::rename(&replacement, path).unwrap();
        listener
    }
}

#[cfg(windows)]
mod native {
    use crate::STUCK;
    use async_io::Async;
    use socket2::{Domain, SockAddr, Socket, Type};
    use std::fs::{File, OpenOptions};
    use std::io::{self, BufReader, Read, Write};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, AsSocket, BorrowedSocket, FromRawHandle};
    use std::path::{Path, PathBuf};
    use std::ptr::null_mut;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
    use tokio_util::compat::{Compat, FuturesAsyncReadCompatExt};
    use windows_sys::Win32::{
        Foundation::*, Storage::FileSystem::PIPE_ACCESS_DUPLEX, System::Pipes::*,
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

    /* Read and Write only borrow the socket */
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
                PIPE_ACCESS_DUPLEX,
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

        /* in PIPE_NOWAIT, a read before the client has written fails with ERROR_NO_DATA, which
        std returns as an end of file; only a pipe that has really ended refuses a peek */
        fn ended(&self) -> bool {
            let pipe = self.0.get_ref().as_raw_handle();
            unsafe { PeekNamedPipe(pipe, null_mut(), 0, null_mut(), null_mut(), null_mut()) == 0 }
        }
    }

    impl Read for ClaudeStream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.0.read(buf)
        }
    }

    pub(crate) struct ClaudeListener {
        path: PathBuf,
        next: Mutex<Vec<File>>,
    }

    /* a Unix listener takes its backlog from the kernel: every delivery can queue before the
    test accepts one. A pipe listener with one pending instance makes the next delivery wait
    for the accept, so it keeps a backlog of its own. The scan assumes Windows hands a client to
    the oldest listening instance, which CreateFile does not promise; a violation shows as a wrong
    delivery order in the tests that pin order, never as a silent pass */
    const PENDING_INSTANCES: usize = 8;

    impl ClaudeListener {
        pub(crate) fn bind(path: impl AsRef<Path>) -> io::Result<Self> {
            let path = path.as_ref().to_owned();
            let mut pending = Vec::with_capacity(PENDING_INSTANCES);
            for _ in 0..PENDING_INSTANCES {
                pending.push(pipe(&path, PIPE_UNLIMITED_INSTANCES)?);
            }
            Ok(Self {
                path,
                next: Mutex::new(pending),
            })
        }

        /* the pool is created PIPE_NOWAIT and has no blocking mode: in PIPE_WAIT a connected
        client returns nonzero from ConnectNamedPipe, which accept_raw cannot tell from
        ERROR_PIPE_LISTENING, so a caller must not ask for one */
        pub(crate) fn set_nonblocking(&self, value: bool) -> io::Result<()> {
            assert!(value, "the pipe pool has no blocking mode");
            Ok(())
        }

        pub(crate) fn accept_raw(&self) -> io::Result<ClaudeStream> {
            let mut pending = self.next.lock().unwrap();
            let mut connected = None;
            for (index, instance) in pending.iter().enumerate() {
                /* in PIPE_NOWAIT, a successful ConnectNamedPipe can mean the instance is
                merely ready for a client; only the connected and closed-client codes count */
                if unsafe { ConnectNamedPipe(instance.as_raw_handle(), std::ptr::null_mut()) } != 0
                {
                    continue;
                }
                let error = io::Error::last_os_error();
                match error.raw_os_error().map(|code| code as u32) {
                    Some(ERROR_PIPE_CONNECTED | ERROR_NO_DATA) => {
                        connected = Some(index);
                        break;
                    }
                    Some(ERROR_PIPE_LISTENING) => continue,
                    _ => return Err(error),
                }
            }
            let Some(index) = connected else {
                return Err(io::ErrorKind::WouldBlock.into());
            };
            let file = pending.remove(index);
            pending.push(pipe(&self.path, PIPE_UNLIMITED_INSTANCES)?);
            Ok(ClaudeStream(BufReader::new(file)))
        }

        pub(crate) fn accept(&self) -> io::Result<(ClaudeStream, ())> {
            let connection = self.accept_raw()?;
            Ok((
                authenticate(connection, STUCK).expect("Claude inbox connection has invalid auth"),
                (),
            ))
        }
    }

    fn authenticate(mut connection: ClaudeStream, limit: Duration) -> io::Result<ClaudeStream> {
        connection.set_nonblocking(true)?;
        let deadline = Instant::now() + limit;
        let mut line = Vec::new();
        while Instant::now() < deadline && line.len() < 4096 {
            let mut byte = [0];
            match connection.read(&mut byte) {
                Ok(0) if !connection.ended() => std::thread::sleep(Duration::from_millis(5)),
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "missing inbox auth",
                    ))
                }
                Ok(_) => {
                    line.push(byte[0]);
                    if byte[0] == b'\n' {
                        let line = std::str::from_utf8(&line).map_err(io::Error::other)?;
                        check_auth(line)?;
                        connection.set_nonblocking(false)?;
                        return Ok(connection);
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "inbox auth deadline or line limit",
        ))
    }

    pub(crate) fn drain_inbox_connections(listener: &ClaudeListener) -> usize {
        let mut seen = 0;
        loop {
            match listener.accept_raw() {
                Ok(connection) => {
                    seen += 1;
                    authenticate(connection, STUCK)
                        .expect("Claude inbox connection has invalid auth");
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return seen,
                Err(error) => panic!("Claude inbox accept: {error}"),
            }
        }
    }

    #[test]
    fn pipe_receipt_counts_valid_and_rejects_wrong_auth() {
        let path = inbox_name(PathBuf::from(uuid::Uuid::new_v4().to_string()));
        let listener = ClaudeListener::bind(&path).unwrap();
        assert_eq!(drain_inbox_connections(&listener), 0);
        let mut client = OpenOptions::new().write(true).open(&path).unwrap();
        writeln!(
            client,
            "{}",
            serde_json::json!({"type":"auth","token":TOKEN})
        )
        .unwrap();
        drop(client);
        assert_eq!(drain_inbox_connections(&listener), 1);
        let mut client = OpenOptions::new().write(true).open(&path).unwrap();
        client
            .write_all(b"{\"type\":\"auth\",\"token\":\"wrong\"}\n")
            .unwrap();
        drop(client);
        assert!(std::panic::catch_unwind(|| drain_inbox_connections(&listener)).is_err());
    }

    #[test]
    fn pipe_receipt_bounds_a_silent_client() {
        let path = inbox_name(PathBuf::from(uuid::Uuid::new_v4().to_string()));
        let listener = ClaudeListener::bind(&path).unwrap();
        let client = OpenOptions::new().write(true).open(&path).unwrap();
        let connection = listener.accept_raw().unwrap();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        /* a read that blocks ends when the client goes, with an end of file and not a timeout */
        let holder = std::thread::spawn(move || {
            let _ = wait.recv_timeout(STUCK);
            drop(client);
        });
        let refused = authenticate(connection, Duration::from_millis(100)).err();
        let _ = release.send(());
        holder.join().unwrap();
        assert_eq!(
            refused.map(|error| error.kind()),
            Some(io::ErrorKind::TimedOut),
            "connected client without auth must fail"
        );
        let client = OpenOptions::new().write(true).open(&path).unwrap();
        let connection = listener.accept_raw().unwrap();
        drop(client);
        assert_eq!(
            authenticate(connection, STUCK)
                .err()
                .map(|error| error.kind()),
            Some(io::ErrorKind::UnexpectedEof),
            "a client that has left is not waited for"
        );
    }

    pub(crate) struct DeadInbox {
        _server: File,
        _client: File,
    }

    pub(crate) fn dead_inbox(path: &Path) -> DeadInbox {
        /* the live pool's own ceiling, so its instances can be created beside this one; the
        single connected instance is what leaves no free instance, which is what makes it look
        busy rather than gone to the product */
        let server = pipe(path, PIPE_UNLIMITED_INSTANCES).unwrap();
        let client = OpenOptions::new().write(true).open(path).unwrap();
        DeadInbox {
            _server: server,
            _client: client,
        }
    }

    pub(crate) fn stale_inbox(path: &Path) -> DeadInbox {
        dead_inbox(path)
    }

    /* a pipe cannot be renamed over, so the live instances are created while the dead one still
    holds the name: the name never goes missing, and a delivery either waits on the dead instance
    or lands in the live pool once its first instance exists. The drop below closes the dead one,
    so it has to happen after live_inbox */
    pub(crate) fn swap_inbox(dead: DeadInbox, path: &Path) -> ClaudeListener {
        let listener = live_inbox(path);
        drop(dead);
        listener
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

    /* duplex like every other instance here: Windows refuses one with another access beside it */
    fn async_pipe(path: &Path) -> io::Result<NamedPipeServer> {
        ServerOptions::new()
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
            tokio::time::timeout(STUCK, reader.read_line(&mut line))
                .await
                .expect("Claude inbox auth deadline")
                .expect("Claude inbox auth read");
            assert!(line.ends_with('\n'), "Claude inbox auth delimiter missing");
            check_auth(&line).expect("Claude inbox connection has invalid auth");
            Ok((reader, ()))
        }
    }

    /* the new instance comes before the dead one goes, as in swap_inbox: a drainer that finds no
    pipe at the name takes the host for gone */
    pub(crate) fn revive_async_inbox(dead: DeadInbox, path: &Path) -> AsyncClaudeListener {
        let listener = AsyncClaudeListener::bind(path).unwrap();
        drop(dead);
        listener
    }
}

pub(crate) use native::*;
