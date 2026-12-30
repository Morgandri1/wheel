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
//! Paths must be absolute and free of `..`. Every component is opened with
//! `openat` and `O_NOFOLLOW`, so none may be a symlink. The walk to the parent
//! may cross mounts, as the data directory is one; nothing below the parent is
//! followed onto another device.
//!
//! What comes back is untrusted: the node's own processes can swap the files or
//! trace the helper. Parse it strictly, and let it affect only that node.
//!
//! The signals fork and never exec, so a node at its process limit cannot stop
//! itself being signalled. The file operations do exec, and fail at that limit.
//! A signal returns `ESRCH` when there was nothing left to signal.

use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::File;
use std::io::{self, BufRead, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Child;

use crate::spawn::{self, NodeUid};

/// The hidden subcommand: `<binary> __as-node <op> …`.
pub const SUBCOMMAND: &str = "__as-node";

/// The ceiling on what [`read`] and [`tail`] return and [`write`] accepts.
pub const MAX_BYTES: u64 = 64 * 1024 * 1024;

const TIMEOUT: Duration = Duration::from_secs(30);
/// For removing a whole tree, such as a build directory.
const TREE_TIMEOUT: Duration = Duration::from_secs(300);
/// The most [`tail`] looks back.
pub const MAX_TAIL: u64 = 1024 * 1024;
/// What [`usage`] is bounded by. The depth keeps a planted tree from running
/// the walk out of stack or descriptors.
const USAGE_BOUNDS: Bounds = Bounds {
    entries: 10_000_000,
    time: Duration::from_secs(30),
    depth: 512,
};
/// The deepest [`find`] goes.
pub const MAX_FIND_DEPTH: u32 = 8;
/// What [`find`] is bounded by, besides [`MAX_ENTRIES`] matches.
const FIND_BOUNDS: Bounds = Bounds {
    entries: USAGE_BOUNDS.entries,
    time: USAGE_BOUNDS.time,
    depth: MAX_FIND_DEPTH,
};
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
    /// Bytes of disk it occupies.
    pub disk: u64,
    pub modified: SystemTime,
}

/// The most [`list`] returns; a longer directory is an error, not a prefix.
pub const MAX_ENTRIES: usize = 10_000;

/// One name in a directory, as [`list`] found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: OsString,
    pub kind: Kind,
    pub modified: SystemTime,
}

/// The entries of `dir`, not recursing. An empty result means an empty
/// directory: every failure is an error.
pub async fn list(run_as: NodeUid, dir: &Path) -> io::Result<Vec<Entry>> {
    decode_entries(&call(run_as, "list", dir, 0, &[]).await?)
}

/// The whole file, or an error if it is longer than `max_bytes`: never a
/// truncation. A `max_bytes` above [`MAX_BYTES`] means [`MAX_BYTES`].
pub async fn read(run_as: NodeUid, path: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
    call(run_as, "read", path, max_bytes.min(MAX_BYTES), &[]).await
}

/// The last `max_bytes` of a file, at most [`MAX_TAIL`], for logs and
/// transcripts that only grow. Unless that is the whole file, it starts after
/// the first newline in the window, so a line cut by the window is never seen.
/// The end is as the file has it: a line still being written has no newline.
pub async fn tail(run_as: NodeUid, path: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
    call(run_as, "tail", path, max_bytes.min(MAX_TAIL), &[]).await
}

/// A file [`find`] matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub path: PathBuf,
    pub modified: SystemTime,
    pub size: u64,
}

/// Regular files named exactly `name`, at most `max_depth` (1 to
/// [`MAX_FIND_DEPTH`]) levels below `dir`. No symlink is followed and no device
/// crossed. A walk that runs past its bounds is an error, not a partial answer.
/// An error below `dir` names where it happened, relative to `dir`.
pub async fn find(
    run_as: NodeUid,
    dir: &Path,
    name: &str,
    max_depth: u32,
) -> io::Result<Vec<Found>> {
    if !(1..=MAX_FIND_DEPTH).contains(&max_depth) || name.is_empty() || name.contains('/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "find takes a file name and a depth of 1 to 8",
        ));
    }
    let answer = call(run_as, "find", dir, max_depth.into(), name.as_bytes()).await?;
    decode_found(dir, &answer)
}

/// What [`usage`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Usage {
    Bytes(u64),
    /// The walk gave up: too many entries, too deep or too slow. There is no
    /// count, and a caller must treat it as over whatever cap it applies.
    OverBound,
}

/// The bytes of disk that `path` and everything under it occupy, following no
/// symlink and crossing no device.
pub async fn usage(run_as: NodeUid, path: &Path) -> io::Result<Usage> {
    let answer = match call(run_as, "usage", path, 0, &[]).await {
        // A helper the node has stopped is no better than an endless tree.
        Err(e) if e.kind() == io::ErrorKind::TimedOut => return Ok(Usage::OverBound),
        other => other?,
    };
    decode_usage(&answer)
}

fn decode_usage(answer: &[u8]) -> io::Result<Usage> {
    match std::str::from_utf8(answer) {
        Ok("over") => Some(Usage::OverBound),
        Ok(n) => n.parse().ok().map(Usage::Bytes),
        Err(_) => None,
    }
    .ok_or_else(|| io::Error::other("the as-node helper answered usage with nonsense"))
}

/// Replace `path` with `bytes` at `mode`, whole or not at all. A symlink at
/// `path` is replaced, not written through.
pub async fn write(run_as: NodeUid, path: &Path, mode: u32, bytes: &[u8]) -> io::Result<()> {
    if bytes.len() as u64 > MAX_BYTES {
        return Err(too_large());
    }
    call(run_as, "write", path, mode.into(), bytes)
        .await
        .map(drop)
}

/// Make `path` and any missing parents, as `mkdir -p`. An existing `path` is
/// accepted, and set to `mode`, only if it is a directory this node owns.
pub async fn mkdir(run_as: NodeUid, path: &Path, mode: u32) -> io::Result<()> {
    call(run_as, "mkdir", path, mode.into(), &[])
        .await
        .map(drop)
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
    signal_group_blocking(run_as, pgid, signal)
}

/// [`signal_group`] for `Drop`, where nothing can be awaited. Blocks only for
/// as long as a fork and its exit take.
pub fn signal_group_blocking(run_as: NodeUid, pgid: libc::pid_t, signal: i32) -> io::Result<()> {
    if pgid <= 1 {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    spawn::signal_child(-pgid, signal, run_as)
}

/// Signal every process the node owns, backgrounded ones included. `ESRCH`
/// means it had none. Refused without a uid split.
pub async fn signal_all(run_as: NodeUid, signal: i32) -> io::Result<()> {
    spawn::signal_every(signal, run_as)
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
    arg: u64,
    input: &[u8],
) -> io::Result<Vec<u8>> {
    let timed_out =
        |_| io::Error::new(io::ErrorKind::TimedOut, format!("{op} as a node timed out"));
    let limit = match op {
        "remove" => TREE_TIMEOUT,
        // Longer than the walk's own bound, so that it is the one to answer.
        "usage" => USAGE_BOUNDS.time + Duration::from_secs(10),
        "find" => FIND_BOUNDS.time + Duration::from_secs(10),
        _ => TIMEOUT,
    };
    if spawn::uid_block().is_none() && !ALWAYS_HELPER.load(Ordering::SeqCst) {
        let (path, input) = (path.to_path_buf(), input.to_vec());
        let work = tokio::task::spawn_blocking(move || perform(op, &path, arg, &input));
        return tokio::time::timeout(limit, work)
            .await
            .map_err(timed_out)?
            .map_err(io::Error::other)?;
    }
    tokio::time::timeout(limit, ask_helper(run_as, op, path, arg, input))
        .await
        .map_err(timed_out)?
}

async fn ask_helper(
    run_as: NodeUid,
    op: &str,
    path: &Path,
    arg: u64,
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
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(unstarted)?;
    let mut guard = KillGuard::new(&child, run_as);
    let mut stdin = child.stdin.take().expect("stdin piped");
    let stdout = child.stdout.take().expect("stdout piped");

    let header = format!("{arg} {}\n", input.len());
    let send = async move {
        // A helper that refuses early closes the pipe; its answer says why.
        if stdin.write_all(header.as_bytes()).await.is_ok() {
            let _ = stdin.write_all(input).await;
        }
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
    // The helper runs as a node. Holding any of the engine's variables would
    // hand them to it.
    if std::env::vars_os().any(|(k, _)| k.as_bytes().starts_with(b"WHEEL_")) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "as-node will not run with WHEEL_ variables set",
        ));
    }
    let bad = || io::Error::new(io::ErrorKind::InvalidInput, "malformed as-node request");
    let [op, path]: [OsString; 2] = args.try_into().map_err(|_| bad())?;
    let op = op.to_str().ok_or_else(bad)?;
    let mut stdin = io::stdin().lock();
    let mut header = String::new();
    (&mut stdin).take(64).read_line(&mut header)?;
    let (arg, len) = header
        .strip_suffix('\n')
        .and_then(|h| h.split_once(' '))
        .ok_or_else(bad)?;
    let arg: u64 = arg.parse().map_err(|_| bad())?;
    let len: u64 = len.parse().map_err(|_| bad())?;
    if len > MAX_BYTES {
        return Err(too_large());
    }
    let mut input = Vec::new();
    stdin.take(len).read_to_end(&mut input)?;
    // A sender that died part way must not leave half a file behind.
    if input.len() as u64 != len {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the content arrived incomplete",
        ));
    }
    perform(op, Path::new(&path), arg, &input)
}

/// The same hardened operations as the engine itself, for directories only it
/// owns.
pub(crate) fn here(op: &str, path: &Path, arg: u64, input: &[u8]) -> io::Result<Vec<u8>> {
    perform(op, path, arg, input)
}

fn perform(op: &str, path: &Path, arg: u64, input: &[u8]) -> io::Result<Vec<u8>> {
    let (parents, name) = split(path)?;
    // For `write` and `mkdir` the argument is a mode; for the reads, a cap.
    let mode = u32::try_from(arg & 0o7777).unwrap_or_default();
    let dir = open_dirs(&parents, (op == "mkdir").then_some(mode))?;
    match op {
        "read" => read_at(&dir, &name, arg.min(MAX_BYTES)),
        "tail" => tail_at(&dir, &name, arg.min(MAX_BYTES)),
        "write" => write_at(&dir, &name, mode, input).map(|()| Vec::new()),
        "mkdir" => make_dir_at(&dir, &name, mode).map(|_| Vec::new()),
        "remove" => remove_at(&dir, &name).map(|()| Vec::new()),
        "stat" => stat_at(&dir, &name).map(|s| encode_stat(&s)),
        "list" => list_at(&dir, &name),
        "find" => find_at(&dir, &name, input, arg),
        "usage" => usage_within(&dir, &name, USAGE_BOUNDS),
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
    let meta = opened.metadata()?;
    same_device(dir, meta.dev())?;
    // SAFETY: cannot fail.
    if meta.uid() != unsafe { libc::geteuid() } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the directory already exists and belongs to someone else",
        ));
    }
    // Past the umask, and with setgid, which `mkdirat` ignores.
    opened.set_permissions(PermissionsExt::from_mode(mode))?;
    Ok(opened.into())
}

/// Refuse what is mounted over an entry: it is not part of the node's tree.
fn same_device(dir: &OwnedFd, dev: u64) -> io::Result<()> {
    if File::from(dir.try_clone()?).metadata()?.dev() != dev {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "as-node does not cross onto another device",
        ));
    }
    Ok(())
}

fn open_file(dir: &OwnedFd, name: &CStr) -> io::Result<(File, u64)> {
    // Non-blocking, so a planted FIFO cannot hang the helper.
    let file = File::from(open_at(dir, name, libc::O_RDONLY | libc::O_NONBLOCK, 0)?);
    let meta = file.metadata()?;
    same_device(dir, meta.dev())?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok((file, meta.len()))
}

fn read_at(dir: &OwnedFd, name: &CStr, cap: u64) -> io::Result<Vec<u8>> {
    let (file, len) = open_file(dir, name)?;
    if len > cap {
        return Err(too_large());
    }
    let mut out = Vec::new();
    // One past the cap, to notice a file that grew.
    file.take(cap + 1).read_to_end(&mut out)?;
    if out.len() as u64 > cap {
        return Err(too_large());
    }
    Ok(out)
}

fn tail_at(dir: &OwnedFd, name: &CStr, cap: u64) -> io::Result<Vec<u8>> {
    let (mut file, len) = open_file(dir, name)?;
    let start = len.saturating_sub(cap);
    file.seek(SeekFrom::Start(start))?;
    let mut out = Vec::new();
    file.take(cap).read_to_end(&mut out)?;
    if start > 0 {
        let first = out
            .iter()
            .position(|b| *b == b'\n')
            .map_or(out.len(), |i| i + 1);
        out.drain(..first);
    }
    Ok(out)
}

fn too_large() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "larger than this as-node call allows",
    )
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
        disk: (raw.st_blocks.max(0) as u64).saturating_mul(512),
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
        "{} {} {} {} {} {} {} {}",
        s.kind as u8,
        s.uid,
        s.gid,
        s.mode,
        s.len,
        s.disk,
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
    let [kind, uid, gid, mode, len, disk, secs, nanos]: [u64; 8] =
        fields.try_into().map_err(|_| bad())?;
    let small = |v: u64| u32::try_from(v).map_err(|_| bad());
    Ok(Stat {
        kind: kind_from(kind),
        uid: small(uid)?,
        gid: small(gid)?,
        mode: small(mode)?,
        len,
        disk,
        modified: UNIX_EPOCH + Duration::new(secs, small(nanos)?),
    })
}

/// Each entry as `kind secs nanos NUL name NUL`: a name may hold any other byte.
fn list_at(dir: &OwnedFd, name: &CStr) -> io::Result<Vec<u8>> {
    let inner = open_at(dir, name, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
    same_device(dir, File::from(inner.try_clone()?).metadata()?.dev())?;
    let names = entries(&inner)?;
    if names.len() > MAX_ENTRIES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "more entries than as-node will list",
        ));
    }
    let mut out = Vec::new();
    for entry in names {
        let stat = match stat_at(&inner, &entry) {
            Ok(stat) => stat,
            // Removed since it was read.
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let at = stat.modified.duration_since(UNIX_EPOCH).unwrap_or_default();
        write!(
            out,
            "{} {} {}\0",
            stat.kind as u8,
            at.as_secs(),
            at.subsec_nanos()
        )?;
        out.extend_from_slice(entry.as_bytes_with_nul());
    }
    Ok(out)
}

fn decode_entries(bytes: &[u8]) -> io::Result<Vec<Entry>> {
    let bad = || io::Error::other("the as-node helper answered list with nonsense");
    let mut fields = bytes.split(|b| *b == 0);
    let mut out = Vec::new();
    loop {
        let head = fields.next().ok_or_else(bad)?;
        // The split's last piece, after the final terminator.
        if head.is_empty() {
            return Ok(out);
        }
        let name = fields.next().filter(|n| !n.is_empty()).ok_or_else(bad)?;
        let head = std::str::from_utf8(head).map_err(|_| bad())?;
        let numbers: Vec<u64> = head
            .split(' ')
            .map(|n| n.parse().map_err(|_| bad()))
            .collect::<io::Result<_>>()?;
        let [kind, secs, nanos]: [u64; 3] = numbers.try_into().map_err(|_| bad())?;
        out.push(Entry {
            name: OsString::from_vec(name.to_vec()),
            kind: kind_from(kind),
            modified: UNIX_EPOCH + Duration::new(secs, u32::try_from(nanos).map_err(|_| bad())?),
        });
    }
}

fn kind_from(code: u64) -> Kind {
    match code {
        0 => Kind::File,
        1 => Kind::Dir,
        2 => Kind::Symlink,
        _ => Kind::Other,
    }
}

/// A directory below `dir`, held open. `None` when it is on another device,
/// which a walk steps over.
fn open_below(dir: &OwnedFd, name: &CStr) -> io::Result<Option<OwnedFd>> {
    let inner = open_at(dir, name, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
    let dev = File::from(inner.try_clone()?).metadata()?.dev();
    Ok(same_device(dir, dev).is_ok().then_some(inner))
}

/// `stat` of an entry a walk just read, or `None` if it has since gone.
fn still_there(dir: &OwnedFd, name: &CStr) -> io::Result<Option<Stat>> {
    match stat_at(dir, name) {
        Ok(stat) => Ok(Some(stat)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Each match as `secs nanos size NUL relative-path NUL`.
fn find_at(dir: &OwnedFd, name: &CStr, wanted: &[u8], depth: u64) -> io::Result<Vec<u8>> {
    find_within(dir, name, wanted, depth, FIND_BOUNDS)
}

fn find_within(
    dir: &OwnedFd,
    name: &CStr,
    wanted: &[u8],
    depth: u64,
    bounds: Bounds,
) -> io::Result<Vec<u8>> {
    let top = open_at(dir, name, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
    same_device(dir, File::from(top.try_clone()?).metadata()?.dev())?;
    let mut walk = Walk {
        wanted,
        depth: depth.min(bounds.depth.into()),
        left: bounds.entries,
        deadline: Instant::now() + bounds.time,
        path: Vec::new(),
        matches: 0,
        out: Vec::new(),
    };
    walk.directory(&top, 1)?;
    Ok(walk.out)
}

/// Recursive, so that only one descriptor per level is open at a time.
struct Walk<'a> {
    wanted: &'a [u8],
    depth: u64,
    left: u64,
    deadline: Instant,
    /// Of the directory being read, relative to the top, each name with its `/`.
    path: Vec<u8>,
    matches: usize,
    out: Vec<u8>,
}

impl Walk<'_> {
    fn directory(&mut self, at: &OwnedFd, level: u64) -> io::Result<()> {
        let gave_up = |why| Err(io::Error::new(io::ErrorKind::InvalidData, why));
        for entry in entries(at).map_err(|e| self.located(b"", e))? {
            if self.left == 0 || Instant::now() >= self.deadline {
                return gave_up("too large a tree to search");
            }
            self.left -= 1;
            let found = still_there(at, &entry).map_err(|e| self.located(entry.to_bytes(), e))?;
            let Some(stat) = found else {
                continue;
            };
            if stat.kind == Kind::File && entry.to_bytes() == self.wanted {
                self.matches += 1;
                if self.matches > MAX_ENTRIES {
                    return gave_up("more matches than as-node will return");
                }
                let time = stat.modified.duration_since(UNIX_EPOCH).unwrap_or_default();
                write!(
                    self.out,
                    "{} {} {}\0",
                    time.as_secs(),
                    time.subsec_nanos(),
                    stat.len
                )?;
                self.out.extend_from_slice(&self.path);
                self.out.extend_from_slice(entry.to_bytes());
                self.out.push(0);
            } else if stat.kind == Kind::Dir && level < self.depth {
                // Another node's subdirectory cannot be here; one this node
                // cannot open is an error, not an empty result.
                let inner = match open_below(at, &entry) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                    other => other.map_err(|e| self.located(entry.to_bytes(), e))?,
                };
                if let Some(inner) = inner {
                    let above = self.path.len();
                    self.path.extend_from_slice(entry.to_bytes());
                    self.path.push(b'/');
                    self.directory(&inner, level + 1)?;
                    self.path.truncate(above);
                }
            }
        }
        Ok(())
    }

    /// `e`, naming the entry `name` of the directory being read. Left as it is
    /// for the top itself, which the caller can name.
    fn located(&self, name: &[u8], e: io::Error) -> io::Error {
        let mut place = self.path.clone();
        place.extend_from_slice(name);
        if place.last() == Some(&b'/') {
            place.pop();
        }
        if place.is_empty() {
            return e;
        }
        // Callers read `NotFound` as "there is no tree to search".
        let kind = match e.kind() {
            io::ErrorKind::NotFound => io::ErrorKind::Other,
            kind => kind,
        };
        // Quoted and escaped: a node chose these names.
        io::Error::new(kind, format!("{:?}: {e}", OsStr::from_bytes(&place)))
    }
}

fn decode_found(dir: &Path, bytes: &[u8]) -> io::Result<Vec<Found>> {
    let bad = || io::Error::other("the as-node helper answered find with nonsense");
    let mut fields = bytes.split(|b| *b == 0);
    let mut out = Vec::new();
    loop {
        let head = fields.next().ok_or_else(bad)?;
        if head.is_empty() {
            return Ok(out);
        }
        let relative = fields.next().filter(|p| !p.is_empty()).ok_or_else(bad)?;
        let relative = Path::new(OsStr::from_bytes(relative));
        // It is joined to `dir`, so it must not be able to leave it.
        if !relative
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
        {
            return Err(bad());
        }
        let head = std::str::from_utf8(head).map_err(|_| bad())?;
        let numbers: Vec<u64> = head
            .split(' ')
            .map(|n| n.parse().map_err(|_| bad()))
            .collect::<io::Result<_>>()?;
        let [secs, nanos, size]: [u64; 3] = numbers.try_into().map_err(|_| bad())?;
        out.push(Found {
            path: dir.join(relative),
            modified: UNIX_EPOCH + Duration::new(secs, u32::try_from(nanos).map_err(|_| bad())?),
            size,
        });
    }
}

#[derive(Clone, Copy)]
struct Bounds {
    entries: u64,
    time: Duration,
    depth: u32,
}

fn usage_within(dir: &OwnedFd, name: &CStr, bounds: Bounds) -> io::Result<Vec<u8>> {
    // A missing root is an error; only what is below it may vanish.
    stat_at(dir, name)?;
    let deadline = Instant::now() + bounds.time;
    let mut left = bounds.entries;
    let total = usage_at(dir, name, &mut left, bounds.depth, deadline)?;
    Ok(total.map_or_else(|| b"over".to_vec(), |n| n.to_string().into_bytes()))
}

/// `None` once a bound is reached.
fn usage_at(
    dir: &OwnedFd,
    name: &CStr,
    left: &mut u64,
    depth: u32,
    deadline: Instant,
) -> io::Result<Option<u64>> {
    if *left == 0 || Instant::now() >= deadline {
        return Ok(None);
    }
    *left -= 1;
    let Some(stat) = still_there(dir, name)? else {
        return Ok(Some(0));
    };
    let mut total = stat.disk;
    if stat.kind == Kind::Dir {
        if let Some(inner) = open_below(dir, name)? {
            let Some(deeper) = depth.checked_sub(1) else {
                return Ok(None);
            };
            for entry in entries(&inner)? {
                let Some(below) = usage_at(&inner, &entry, left, deeper, deadline)? else {
                    return Ok(None);
                };
                total = total.saturating_add(below);
            }
        }
    }
    Ok(Some(total))
}

fn remove_at(dir: &OwnedFd, name: &CStr) -> io::Result<()> {
    let fd = dir.as_raw_fd();
    if stat_at(dir, name)?.kind != Kind::Dir {
        // SAFETY: `name` outlives the call.
        return check(unsafe { libc::unlinkat(fd, name.as_ptr(), 0) });
    }
    let inner = open_at(dir, name, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
    same_device(dir, File::from(inner.try_clone()?).metadata()?.dev())?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_search_past_its_bounds_is_an_error_not_a_shorter_answer() {
        let root = std::env::temp_dir().join(format!("as-node-find-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/b/f"), "x").unwrap();
        let root = root.canonicalize().unwrap();
        let (parents, name) = split(&root).unwrap();
        let dir = open_dirs(&parents, None).unwrap();
        let search = |entries, time| {
            let bounds = Bounds {
                entries,
                time,
                depth: MAX_FIND_DEPTH,
            };
            find_within(&dir, &name, b"f", 8, bounds)
        };
        assert!(!search(3, Duration::from_secs(30)).unwrap().is_empty());
        for gave_up in [
            search(2, Duration::from_secs(30)),
            search(3, Duration::ZERO),
        ] {
            assert_eq!(gave_up.unwrap_err().kind(), io::ErrorKind::InvalidData);
        }
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_search_that_cannot_read_a_directory_names_it_below_the_top() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: root reads any directory");
            return;
        }
        let root = std::env::temp_dir().join(format!("as-node-locked-{}", uuid::Uuid::new_v4()));
        let locked = root.join("a/locked");
        std::fs::create_dir_all(&locked).unwrap();
        let root = root.canonicalize().unwrap();
        let mode =
            |m| std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(m)).unwrap();
        mode(0o000);
        let refused = here("find", &root, 8, b"f").unwrap_err();
        mode(0o700);

        // The helper's answer, as the engine reads it.
        let answer = format!("{ERR}{} {refused}", code(&refused));
        let relayed = decode_answer(answer.into_bytes()).unwrap_err();
        for e in [refused, relayed] {
            assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
            let said = e.to_string();
            assert!(said.starts_with("\"a/locked\": "), "{said}");
            assert!(!said.contains(root.to_str().unwrap()), "{said}");
        }
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn usage_past_any_bound_is_not_a_byte_count() {
        let root = std::env::temp_dir().join(format!("as-node-usage-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/b/f"), "x").unwrap();
        let root = root.canonicalize().unwrap();
        let (parents, name) = split(&root).unwrap();
        let dir = open_dirs(&parents, None).unwrap();
        let measure = |entries, time, depth| {
            let bounds = Bounds {
                entries,
                time,
                depth,
            };
            decode_usage(&usage_within(&dir, &name, bounds).unwrap()).unwrap()
        };
        let ample = Duration::from_secs(60);
        assert!(matches!(measure(4, ample, 3), Usage::Bytes(n) if n > 0));
        assert_eq!(measure(3, ample, 3), Usage::OverBound);
        assert_eq!(measure(4, ample, 2), Usage::OverBound);
        assert_eq!(measure(4, Duration::ZERO, 3), Usage::OverBound);
        std::fs::remove_dir_all(root).ok();
    }
}
