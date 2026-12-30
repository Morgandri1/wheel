// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! How a node reaches the engine under a split (finding 070,
//! docs/plans/engine-uid-split.md, mechanism 6).
//!
//! The control socket admits only the engine and root, so nodes get a second
//! one that serves `/v1/cli/*` alone. A token presented here must belong to the
//! node whose uid is on the other end: a stolen token is no use to another node.

use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::Path;

use anyhow::{Context, Result};
use axum::extract::connect_info::Connected;
use axum::serve::{IncomingStream, Listener};
use tokio::net::{UnixListener, UnixStream};
use wheel_kernel::spawn::UidBlock;

/// The kernel's account of who connected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerUid(pub u32);

/// Admits node uids only: not the engine, not root, not a system uid, and
/// nobody else's block.
pub struct NodeListener {
    inner: UnixListener,
    nodes: std::ops::Range<u32>,
}

impl NodeListener {
    /// Binds `path`, replacing whatever an earlier engine left there. Its
    /// directory is the engine's and no node can write it, so nothing can be
    /// bound there while the engine is down.
    pub fn bind(path: &Path, block: UidBlock) -> Result<Self> {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("removing {}", path.display()))
            }
            _ => {}
        }
        let inner =
            UnixListener::bind(path).with_context(|| format!("binding {}", path.display()))?;
        // Who may connect is decided by the directory, which only the agents'
        // group can enter, and by the peer's uid. The engine is not in that
        // group, so it cannot give the socket to it.
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666))?;
        let made = std::fs::symlink_metadata(path)?;
        // SAFETY: takes no arguments and cannot fail.
        let engine = unsafe { libc::geteuid() };
        anyhow::ensure!(
            made.file_type().is_socket() && made.uid() == engine && made.mode() & 0o777 == 0o666,
            "{} is not the socket this engine just bound",
            path.display()
        );
        Ok(Self::over(inner, block))
    }

    fn over(inner: UnixListener, block: UidBlock) -> Self {
        let first = block.base() + 2;
        Self {
            inner,
            nodes: first..first + block.slots(),
        }
    }
}

impl Listener for NodeListener {
    type Io = UnixStream;
    type Addr = PeerUid;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let stream = match self.inner.accept().await {
                Ok((stream, _)) => stream,
                Err(e) => {
                    tracing::warn!(error = %e, "accept failed on the cli socket");
                    // A full descriptor table would otherwise spin this loop.
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    continue;
                }
            };
            match stream.peer_cred() {
                Ok(cred) if self.nodes.contains(&cred.uid()) => {
                    return (stream, PeerUid(cred.uid()))
                }
                Ok(cred) => {
                    tracing::warn!(peer_uid = cred.uid(), "refused a cli connection")
                }
                Err(e) => tracing::warn!(error = %e, "unreadable peer credentials"),
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        // SAFETY: takes no arguments and cannot fail.
        Ok(PeerUid(unsafe { libc::geteuid() }))
    }
}

impl Connected<IncomingStream<'_, NodeListener>> for PeerUid {
    fn connect_info(stream: IncomingStream<'_, NodeListener>) -> Self {
        *stream.remote_addr()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_node_uids_are_admitted() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _inside = runtime.enter();
        let path = std::env::temp_dir().join(format!("wheel-cli-{}.sock", uuid::Uuid::new_v4()));
        let inner = UnixListener::bind(&path).unwrap();
        let listener = NodeListener::over(inner, UidBlock::new(20000, 64).unwrap());
        for uid in [20002, 20060] {
            assert!(listener.nodes.contains(&uid), "{uid}");
        }
        for uid in [0, 20000, 20001, 20061, 20062, 20063, 20064, 20066] {
            assert!(!listener.nodes.contains(&uid), "{uid}");
        }
        std::fs::remove_file(&path).unwrap();
    }
}
