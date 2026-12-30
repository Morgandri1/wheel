// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The one way the engine touches what a node owns
//! (docs/plans/engine-uid-split.md, mechanism 7).
//!
//! Under a uid split the engine cannot read, write or signal anything of a
//! node's, so it asks a short child running as that node. The child is this
//! same binary: its `main` must hand `__as-node` to [`serve`] before anything
//! else. Without a split (single-uid `wheeld`) the same operations run in
//! process.
//!
//! Every failure is an error. `NotFound` means only that the target is not
//! there: a caller must not read any other error as absence.
//!
//! Paths must be absolute and free of `..`, and no component may be a symlink.

use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Child;

use crate::spawn::{self, NodeUid};

/// The hidden subcommand: `<binary> __as-node <op> …`.
pub const SUBCOMMAND: &str = "__as-node";

/// The most [`read`] returns, and [`write`] accepts.
pub const MAX_BYTES: u64 = 64 * 1024 * 1024;

const TIMEOUT: Duration = Duration::from_secs(30);
/// Starts every answer, so a binary that never wired [`serve`] is not mistaken
/// for a helper that succeeded or failed.
const OK: &[u8] = b"as-node ok\n";
const ERR: &str = "as-node err ";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    Other,
}

/// What [`stat`] found, never following a final symlink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stat {
    pub kind: Kind,
    pub uid: u32,
    pub gid: u32,
    /// Permission bits, setuid, setgid and sticky included.
    pub mode: u32,
    pub len: u64,
    pub modified: SystemTime,
}

pub async fn read(run_as: NodeUid, path: &Path) -> io::Result<Vec<u8>> {
    call(run_as, "read", path, 0, &[]).await
}

/// Replace `path` with `bytes` at `mode`, whole or not at all. A symlink at
/// `path` is replaced, not written through.
pub async fn write(run_as: NodeUid, path: &Path, mode: u32, bytes: &[u8]) -> io::Result<()> {
    if bytes.len() as u64 > MAX_BYTES {
        return Err(too_large());
    }
    call(run_as, "write", path, mode, bytes).await.map(drop)
}

/// Make `path` and any missing parents, as `mkdir -p`. An existing `path` is
/// accepted, and set to `mode`, only if it is a directory this node owns.
pub async fn mkdir(run_as: NodeUid, path: &Path, mode: u32) -> io::Result<()> {
    call(run_as, "mkdir", path, mode, &[]).await.map(drop)
}

/// Remove `path` and everything under it, following no symlink.
pub async fn remove_tree(run_as: NodeUid, path: &Path) -> io::Result<()> {
    call(run_as, "remove", path, 0, &[]).await.map(drop)
}

pub async fn stat(run_as: NodeUid, path: &Path) -> io::Result<Stat> {
    decode_stat(&call(run_as, "stat", path, 0, &[]).await?)
}

/// Signal every process in the group `pgid`. The child must have been started
/// with `process_group(0)`.
///
/// This forks but never execs, so a node at its process limit cannot stop
/// itself being signalled.
pub async fn signal_group(run_as: NodeUid, pgid: libc::pid_t, signal: i32) -> io::Result<()> {
    if pgid <= 1 {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    spawn::signal_child(-pgid, signal, run_as)
}

/// Kill one child and reap it, in place of `Child::kill`.
pub async fn kill(child: &mut Child, run_as: NodeUid) -> io::Result<()> {
    if let Some(pid) = child.id() {
        spawn::signal_child(pid as libc::pid_t, libc::SIGKILL, run_as)?;
    }
    child.wait().await.map(drop)
}

/// In place of `kill_on_drop`, which cannot signal a node's child. Kills on
/// drop unless [`disarm`](KillGuard::disarm)ed, which a caller does as soon
/// as it has reaped the child.
#[derive(Debug)]
pub struct KillGuard {
    target: Option<libc::pid_t>,
    run_as: NodeUid,
}

impl KillGuard {
    pub fn new(child: &Child, run_as: NodeUid) -> Self {
        Self {
            target: child.id().map(|pid| pid as libc::pid_t),
            run_as,
        }
    }

    /// Kill the whole group the child leads.
    pub fn group(child: &Child, run_as: NodeUid) -> Self {
        Self {
            target: child.id().map(|pid| -(pid as libc::pid_t)),
            run_as,
        }
    }

    pub fn disarm(&mut self) {
        self.target = None;
    }
}

impl Drop for KillGuard {
    fn drop(&mut self) {
        if let Some(target) = self.target {
            if let Err(e) = spawn::signal_child(target, libc::SIGKILL, self.run_as) {
                if e.raw_os_error() != Some(libc::ESRCH) {
                    tracing::error!(pid = target, error = %e, "could not kill an abandoned child");
                }
            }
        }
    }
}

static ALWAYS_HELPER: AtomicBool = AtomicBool::new(false);

/// Lets a test without the privilege to split exercise the helper process.
#[doc(hidden)]
pub fn always_use_helper() {
    ALWAYS_HELPER.store(true, Ordering::SeqCst);
}

async fn call(
    run_as: NodeUid,
    op: &'static str,
    path: &Path,
    mode: u32,
    input: &[u8],
) -> io::Result<Vec<u8>> {
    let timed_out =
        |_| io::Error::new(io::ErrorKind::TimedOut, format!("{op} as a node timed out"));
    if spawn::uid_block().is_none() && !ALWAYS_HELPER.load(Ordering::SeqCst) {
        let (path, input) = (path.to_path_buf(), input.to_vec());
        let work = tokio::task::spawn_blocking(move || perform(op, &path, mode, &input));
        return tokio::time::timeout(TIMEOUT, work)
            .await
            .map_err(timed_out)?
            .map_err(io::Error::other)?;
    }
    tokio::time::timeout(TIMEOUT, ask_helper(run_as, op, path, mode, input))
        .await
        .map_err(timed_out)?
}

async fn ask_helper(
    run_as: NodeUid,
    op: &str,
    path: &Path,
    mode: u32,
    input: &[u8],
) -> io::Result<Vec<u8>> {
    // The running image, even if the file on disk has since been replaced.
    let program: PathBuf = if cfg!(target_os = "linux") {
        "/proc/self/exe".into()
    } else {
        std::env::current_exe()?
    };
    // A failure to start must never look like a missing target.
    let unstarted =
        |e: io::Error| io::Error::other(format!("could not start the as-node helper: {e}"));
    let mut child = spawn::child_command(program, run_as, Path::new("/"))
        .arg(SUBCOMMAND)
        .arg(op)
        .arg(path)
        .arg(mode.to_string())
        .arg(input.len().to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(unstarted)?;
    let mut guard = KillGuard::new(&child, run_as);
    let mut stdin = child.stdin.take().expect("stdin piped");
    let stdout = child.stdout.take().expect("stdout piped");

    let send = async move {
        // A helper that refuses early closes the pipe; its answer says why.
        let _ = stdin.write_all(input).await;
    };
    let mut answer = Vec::new();
    let mut bounded = stdout.take(MAX_BYTES + 1024);
    let ((), received) = tokio::join!(send, bounded.read_to_end(&mut answer));
    received?;
    drop(bounded);
    child.wait().await?;
    guard.disarm();
    decode_answer(answer)
}

fn decode_answer(mut answer: Vec<u8>) -> io::Result<Vec<u8>> {
    if answer.starts_with(OK) {
        answer.drain(..OK.len());
        return Ok(answer);
    }
    let said = String::from_utf8_lossy(&answer);
    let Some(rest) = said.strip_prefix(ERR) else {
        return Err(io::Error::other(
            "the as-node helper did not answer: is __as-node wired into this binary?",
        ));
    };
    let (code, message) = rest.split_once(' ').unwrap_or((rest, ""));
    let message = message.trim().to_string();
    Err(match code.parse::<i32>() {
        Ok(n) if n > 0 => io::Error::from_raw_os_error(n),
        Ok(n) => match OWN_KINDS.iter().find(|(c, _)| *c == n) {
            Some((_, kind)) => io::Error::new(*kind, message),
            None => io::Error::other(message),
        },
        Err(_) => io::Error::other(message),
    })
}

/// Errors this module raises itself have no errno; these carry their kind
/// across. `NotFound` is deliberately not among them.
const OWN_KINDS: [(i32, io::ErrorKind); 3] = [
    (-1, io::ErrorKind::InvalidInput),
    (-2, io::ErrorKind::InvalidData),
    (-3, io::ErrorKind::PermissionDenied),
];

fn code(e: &io::Error) -> i32 {
    e.raw_os_error().unwrap_or_else(|| {
        OWN_KINDS
            .iter()
            .find(|(_, kind)| *kind == e.kind())
            .map_or(0, |(c, _)| *c)
    })
}

/// The helper's side. `args` are those after [`SUBCOMMAND`]; the returned
/// value is the process's exit code.
pub fn serve(args: impl IntoIterator<Item = OsString>) -> i32 {
    // What passes through is the node's own, but nothing else should watch it.
    #[cfg(target_os = "linux")]
    // SAFETY: takes integers only.
    unsafe {
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
    }
    let answer = serve_request(args.into_iter().collect());
    let mut out = io::stdout().lock();
    let written = match &answer {
        Ok(data) => out.write_all(OK).and_then(|()| out.write_all(data)),
        Err(e) => write!(out, "{ERR}{} {e}", code(e)),
    };
    i32::from(written.and_then(|()| out.flush()).is_err() || answer.is_err())
}

fn serve_request(args: Vec<OsString>) -> io::Result<Vec<u8>> {
    let bad = || io::Error::new(io::ErrorKind::InvalidInput, "malformed as-node request");
    let [op, path, mode, len]: [OsString; 4] = args.try_into().map_err(|_| bad())?;
    let number = |v: &OsStr| v.to_str().and_then(|v| v.parse::<u64>().ok());
    let op = op.to_str().ok_or_else(bad)?;
    let mode = number(&mode)
        .and_then(|m| u32::try_from(m).ok())
        .ok_or_else(bad)?;
    let len = number(&len).filter(|l| *l <= MAX_BYTES).ok_or_else(bad)?;
    let mut input = Vec::new();
    io::stdin().lock().take(len).read_to_end(&mut input)?;
    // A sender that died part way must not leave half a file behind.
    if input.len() as u64 != len {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the content arrived incomplete",
        ));
    }
    perform(op, Path::new(&path), mode, &input)
}

fn perform(op: &str, path: &Path, mode: u32, input: &[u8]) -> io::Result<Vec<u8>> {
    let (parents, name) = split(path)?;
    let dir = open_dirs(&parents, (op == "mkdir").then_some(mode))?;
    match op {
        "read" => read_at(&dir, &name),
        "write" => write_at(&dir, &name, mode, input).map(|()| Vec::new()),
        "mkdir" => make_dir_at(&dir, &name, mode).map(|_| Vec::new()),
        "remove" => remove_at(&dir, &name).map(|()| Vec::new()),
        "stat" => stat_at(&dir, &name).map(|s| encode_stat(&s)),
        _ => Err(io::Error::from_raw_os_error(libc::EINVAL)),
    }
}

/// The parent components and the final name of an absolute path.
fn split(path: &Path) -> io::Result<(Vec<CString>, CString)> {
    let refuse = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "not an absolute path free of `..`",
        )
    };
    let mut parts = Vec::new();
    for (i, component) in path.components().enumerate() {
        match component {
            Component::RootDir if i == 0 => {}
            Component::Normal(c) if i > 0 => {
                parts.push(CString::new(c.as_bytes()).map_err(|_| refuse())?);
            }
            _ => return Err(refuse()),
        }
    }
    let name = parts.pop().ok_or_else(refuse)?;
    Ok((parts, name))
}

fn owned(fd: libc::c_int) -> io::Result<OwnedFd> {
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a descriptor just opened, and owned by nobody else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn check(result: libc::c_int) -> io::Result<()> {
    match result {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

fn open_at(dir: &OwnedFd, name: &CStr, flags: libc::c_int, mode: u32) -> io::Result<OwnedFd> {
    let flags = flags | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `name` outlives the call.
    owned(unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags, mode as libc::c_uint) })
}

/// Walk from `/`, one `openat` at a time, so no component can be a symlink.
/// With `create`, missing directories are made at that mode.
fn open_dirs(parts: &[CString], create: Option<u32>) -> io::Result<OwnedFd> {
    // Search permission is all a parent needs to give.
    #[cfg(target_os = "linux")]
    const SEARCH: libc::c_int = libc::O_PATH;
    #[cfg(not(target_os = "linux"))]
    const SEARCH: libc::c_int = libc::O_RDONLY;
    // SAFETY: a static, terminated path.
    let mut dir =
        owned(unsafe { libc::open(c"/".as_ptr(), SEARCH | libc::O_DIRECTORY | libc::O_CLOEXEC) })?;
    for part in parts {
        dir = match open_at(&dir, part, SEARCH | libc::O_DIRECTORY, 0) {
            Err(e) if e.kind() == io::ErrorKind::NotFound && create.is_some() => {
                make_dir_at(&dir, part, create.unwrap_or_default())?;
                open_at(&dir, part, SEARCH | libc::O_DIRECTORY, 0)?
            }
            other => other?,
        };
    }
    Ok(dir)
}

fn make_dir_at(dir: &OwnedFd, name: &CStr, mode: u32) -> io::Result<OwnedFd> {
    // SAFETY: `name` outlives the call.
    let made =
        check(unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), mode as libc::mode_t) });
    match made {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let opened = File::from(open_at(dir, name, libc::O_RDONLY | libc::O_DIRECTORY, 0)?);
    // SAFETY: cannot fail.
    if opened.metadata()?.uid() != unsafe { libc::geteuid() } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the directory already exists and belongs to someone else",
        ));
    }
    // Past the umask, and with setgid, which `mkdirat` ignores.
    opened.set_permissions(PermissionsExt::from_mode(mode))?;
    Ok(opened.into())
}

fn read_at(dir: &OwnedFd, name: &CStr) -> io::Result<Vec<u8>> {
    // Non-blocking, so a planted FIFO cannot hang the helper.
    let file = File::from(open_at(dir, name, libc::O_RDONLY | libc::O_NONBLOCK, 0)?);
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    if meta.len() > MAX_BYTES {
        return Err(too_large());
    }
    let mut out = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut out)?;
    if out.len() as u64 > MAX_BYTES {
        return Err(too_large());
    }
    Ok(out)
}

fn too_large() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "larger than as-node will move")
}

fn write_at(dir: &OwnedFd, name: &CStr, mode: u32, content: &[u8]) -> io::Result<()> {
    let temp = CString::new(format!(".wheel-{}.tmp", uuid::Uuid::new_v4().simple()))
        .expect("hex has no NUL");
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL;
    let mut file = File::from(open_at(dir, &temp, flags, mode)?);
    let written = file
        .set_permissions(PermissionsExt::from_mode(mode))
        .and_then(|()| file.write_all(content))
        .and_then(|()| file.sync_all())
        .and_then(|()| {
            let fd = dir.as_raw_fd();
            // SAFETY: both names outlive the call.
            check(unsafe { libc::renameat(fd, temp.as_ptr(), fd, name.as_ptr()) })
        });
    if written.is_err() {
        // SAFETY: `temp` outlives the call.
        unsafe { libc::unlinkat(dir.as_raw_fd(), temp.as_ptr(), 0) };
    }
    written
}

fn stat_at(dir: &OwnedFd, name: &CStr) -> io::Result<Stat> {
    // SAFETY: zeroed is a valid `stat` to be overwritten.
    let mut raw: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `name` and `raw` outlive the call.
    check(unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            &mut raw,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    })?;
    let kind = match raw.st_mode & libc::S_IFMT {
        libc::S_IFREG => Kind::File,
        libc::S_IFDIR => Kind::Dir,
        libc::S_IFLNK => Kind::Symlink,
        _ => Kind::Other,
    };
    Ok(Stat {
        kind,
        uid: raw.st_uid,
        gid: raw.st_gid,
        #[allow(clippy::unnecessary_cast)]
        mode: raw.st_mode as u32 & 0o7777,
        len: raw.st_size.max(0) as u64,
        modified: UNIX_EPOCH
            + Duration::new(
                raw.st_mtime.max(0) as u64,
                u32::try_from(raw.st_mtime_nsec).unwrap_or(0),
            ),
    })
}

fn encode_stat(s: &Stat) -> Vec<u8> {
    let at = s.modified.duration_since(UNIX_EPOCH).unwrap_or_default();
    format!(
        "{} {} {} {} {} {} {}",
        s.kind as u8,
        s.uid,
        s.gid,
        s.mode,
        s.len,
        at.as_secs(),
        at.subsec_nanos()
    )
    .into_bytes()
}

fn decode_stat(bytes: &[u8]) -> io::Result<Stat> {
    let bad = || io::Error::other("the as-node helper answered stat with nonsense");
    let text = std::str::from_utf8(bytes).map_err(|_| bad())?;
    let fields: Vec<u64> = text
        .split(' ')
        .map(|f| f.parse().map_err(|_| bad()))
        .collect::<io::Result<_>>()?;
    let [kind, uid, gid, mode, len, secs, nanos]: [u64; 7] =
        fields.try_into().map_err(|_| bad())?;
    let small = |v: u64| u32::try_from(v).map_err(|_| bad());
    Ok(Stat {
        kind: match kind {
            0 => Kind::File,
            1 => Kind::Dir,
            2 => Kind::Symlink,
            _ => Kind::Other,
        },
        uid: small(uid)?,
        gid: small(gid)?,
        mode: small(mode)?,
        len,
        modified: UNIX_EPOCH + Duration::new(secs, small(nanos)?),
    })
}

fn remove_at(dir: &OwnedFd, name: &CStr) -> io::Result<()> {
    let fd = dir.as_raw_fd();
    if stat_at(dir, name)?.kind != Kind::Dir {
        // SAFETY: `name` outlives the call.
        return check(unsafe { libc::unlinkat(fd, name.as_ptr(), 0) });
    }
    let inner = open_at(dir, name, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
    for entry in entries(&inner)? {
        remove_at(&inner, &entry)?;
    }
    // SAFETY: `name` outlives the call.
    check(unsafe { libc::unlinkat(fd, name.as_ptr(), libc::AT_REMOVEDIR) })
}

/// The names in the directory held open by `dir`.
fn entries(dir: &OwnedFd) -> io::Result<Vec<CString>> {
    let copy = dir.try_clone()?;
    // SAFETY: `fdopendir` takes ownership of the descriptor on success only.
    let stream = unsafe { libc::fdopendir(copy.as_raw_fd()) };
    if stream.is_null() {
        return Err(io::Error::last_os_error());
    }
    std::mem::forget(copy);
    let mut names = Vec::new();
    loop {
        // SAFETY: `stream` is open until `closedir` below.
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            break;
        }
        // SAFETY: `d_name` is terminated and lives until the next `readdir`.
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        if !matches!(name.to_bytes(), b"." | b"..") {
            let owned = OsString::from_vec(name.to_bytes().to_vec());
            names.push(CString::new(owned.into_vec()).expect("a name has no NUL"));
        }
    }
    // SAFETY: opened above, closed once.
    unsafe { libc::closedir(stream) };
    Ok(names)
}
