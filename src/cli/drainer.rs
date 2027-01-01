use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::net::{Ipv4Addr, UdpSocket};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{write_atomic, Result};

pub(super) struct Slot(PathBuf);

impl Slot {
    pub(super) fn new(dir: &Path, peer: &str) -> Self {
        // Keep distinct peer IDs distinct on case-insensitive filesystems.
        Self(
            dir.join("drainers")
                .join(format!("{:x}", Sha256::digest(peer))),
        )
    }

    pub(super) fn lock(&self, create: bool) -> io::Result<Option<File>> {
        if create {
            fs::create_dir_all(self.0.parent().unwrap())?;
        }
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .truncate(false)
            .open(self.0.with_extension("lock"))
        {
            Ok(file) => file,
            Err(error) if !create && error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(TryLockError::WouldBlock) => Err(io::ErrorKind::WouldBlock.into()),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }

    pub(super) async fn start(&self, inbox: Option<String>) -> Result<Control> {
        let socket = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let owner = Owner {
            port: socket.local_addr()?.port(),
            token: uuid::Uuid::new_v4().simple().to_string(),
            inbox,
        };
        let path = self.0.with_extension("owner");
        write_atomic(&path, &serde_json::to_vec(&owner)?)?;
        // An inbox write or Hub request can block delivery past the handoff deadline.
        let task = tokio::spawn(async move {
            let mut packet = vec![0; 65_536];
            loop {
                match socket.recv_from(&mut packet).await {
                    Ok((len, _)) if packet[..len] == *owner.token.as_bytes() => {
                        std::process::exit(0)
                    }
                    Ok((len, from))
                        if packet[..len].split_first().is_some_and(|(op, token)| {
                            *op == b'?' && token == owner.token.as_bytes()
                        }) =>
                    {
                        let _ = socket.send_to(owner.token.as_bytes(), from).await;
                    }
                    Ok(_) => {}
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionRefused
                        ) => {}
                    Err(error) => {
                        eprintln!("amesh hook ws: cannot receive stop requests: {error}");
                        std::process::exit(1);
                    }
                }
            }
        });
        Ok(Control { task, path })
    }

    pub(super) fn owner(&self) -> Option<Owner> {
        serde_json::from_slice(&fs::read(self.0.with_extension("owner")).ok()?).ok()
    }

    /* A drainer writes its record as it starts. */
    pub(super) fn started(&self) -> Option<SystemTime> {
        let record = fs::metadata(self.0.with_extension("owner")).ok()?;
        record.modified().ok()
    }

    /* Stops the drainer that wrote this record, never one that took the slot since, and gives it
    a second to let go. */
    pub(super) fn stop(&self, owner: &Owner) {
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline
            && self.lock(false).is_err()
            && self.owner().as_ref() == Some(owner)
        {
            let _ = owner.request_stop();
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Owner {
    port: u16,
    token: String,
    pub(super) inbox: Option<String>,
}

impl Owner {
    pub(super) fn responds(&self) -> io::Result<bool> {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        socket.connect((Ipv4Addr::LOCALHOST, self.port))?;
        socket.set_read_timeout(Some(Duration::from_millis(20)))?;
        socket.send(format!("?{}", self.token).as_bytes())?;
        let mut reply = [0; 64];
        let len = socket.recv(&mut reply)?;
        Ok(reply[..len] == *self.token.as_bytes())
    }

    pub(super) fn request_stop(&self) -> io::Result<()> {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        socket.send_to(self.token.as_bytes(), (Ipv4Addr::LOCALHOST, self.port))?;
        Ok(())
    }
}

pub(super) struct Control {
    task: tokio::task::JoinHandle<()>,
    path: PathBuf,
}

impl Drop for Control {
    fn drop(&mut self) {
        self.task.abort();
        let _ = fs::remove_file(&self.path);
    }
}
