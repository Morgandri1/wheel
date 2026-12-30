// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Materialising an agent's working copies (§3e `workspaces`, tickets A9/A8).
//!
//! Until this existed, agents IMPROVISED. Each one ran its own `git clone`, and
//! the shortest form that works — `https://<token>@github.com/...` — wrote a
//! live credential into `.git/config` on the production volume (finding 036).
//! It also cost a full copy of the repository per agent: a checkout plus its
//! build tree measured 1.9 GB, and three agents filled a 4.6 GB volume.
//!
//! Both are properties of HOW the checkout is made, so both are fixed here.
//!
//! ONE OBJECT STORE PER REPOSITORY, per project. Every agent wired to the same
//! repo gets a `git worktree` off that one store, which shares the object
//! database and costs kilobytes rather than gigabytes. A8 is therefore not a
//! mode of this — it is the only thing it does. There is no one-clone-per-agent
//! path to migrate away from later.
//!
//! DETACHED, always. `git worktree` refuses to check out one branch in two
//! trees, so two agents sharing a repo cannot both hold `main`. Checking out
//! detached at the ref gives each the same commit and no branch, and agents
//! make their own branch when they want one — which is what they already do,
//! since every PR they open comes from one.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use std::time::Duration;
use wheel_board::{GitSource, Workspace};

use super::git_creds;
use wheel_kernel::as_node::{self, KillGuard};
use wheel_kernel::spawn::NodeUid;

/// Where the shared object store for a repository lives.
///
/// Keyed by a hash of the URL rather than by anything human-chosen: two
/// workspaces naming the same repository must land on the SAME store or the
/// sharing does not happen, and a name is something two configs can disagree
/// about while meaning one repo.
pub fn store_dir(stores: &Path, url: &str) -> PathBuf {
    // `wheel_core`'s own sha256, not a new dependency: this is a directory
    // name, and A10 makes a crate a thing somebody has to argue for.
    let hex: String = wheel_board::sha256_hex(url.as_bytes())
        .chars()
        .take(16)
        .collect();
    let readable: String = url
        .rsplit('/')
        .next()
        .unwrap_or("repo")
        .trim_end_matches(".git")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(32)
        .collect();
    stores.join(format!("{readable}-{hex}"))
}

/// A clone of a large repository over a slow link is legitimately slow, so this
/// is generous. It exists to bound a HANG, not to police duration.
const GIT_TIMEOUT: Duration = Duration::from_secs(600);

/// Local, no network: if these take a minute something is wrong.
const GIT_QUICK_TIMEOUT: Duration = Duration::from_secs(60);

/// Run a child to completion, or kill it and fail.
///
/// `Command::output` waits forever. A `git clone` that never returns — an
/// unreachable host, a credential prompt we did not suppress, a half-open
/// connection — would hang the agent's spawn with no error and no timeout, and
/// the agent would sit in `starting` looking like the wedged-start bug rather
/// than like a stuck clone.
async fn run_capped(
    mut cmd: tokio::process::Command,
    run_as: NodeUid,
    limit: Duration,
    what: &str,
) -> Result<std::process::Output> {
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0);
    let child = cmd.spawn().with_context(|| format!("spawning {what}"))?;
    // Dropping the future on timeout must actually kill the child, or it
    // outlives us holding the repository lock. Not `kill_on_drop`: the engine
    // cannot signal another uid's process.
    let mut guard = KillGuard::group(&child, run_as);
    match tokio::time::timeout(limit, child.wait_with_output()).await {
        Ok(out) => {
            guard.disarm();
            out.with_context(|| format!("running {what}"))
        }
        Err(_) => bail!("{what} exceeded {}s and was killed", limit.as_secs()),
    }
}

/// git as `run_as`, with its temporary files in the node's own run directory: under a split the
/// default `TMPDIR` is one nothing can be made in.
fn git_command(run_as: NodeUid, run_dir: &Path) -> tokio::process::Command {
    // `child_command`, not a Command of our own: it clears the environment and
    // re-inherits only the allowlist, and a second env policy for git is
    // exactly the drift that gate exists to prevent.
    let mut cmd = super::child_command("git", run_as, run_dir);
    cmd.env("TMPDIR", run_dir);
    cmd
}

/// Run a git command with credentials supplied OUT OF BAND.
///
/// The token reaches git through the askpass helper's environment. Never in the
/// URL, where it lands in `.git/config` and survives the process, and never in
/// argv, which `/proc` publishes to every process of the same uid — which, until
/// per-node uids land (§3e), is every other agent in the project.
async fn git(run_as: NodeUid, run_dir: &Path, token: Option<&str>, args: &[&str]) -> Result<()> {
    let mut cmd = git_command(run_as, run_dir);
    cmd.args(args);
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    if let Some(token) = token {
        let askpass = git_creds::write_askpass(run_as, run_dir).await?;
        cmd.env("GIT_ASKPASS", &askpass);
        cmd.env("GITHUB_TOKEN", token);
    }
    let what = format!("git {}", args.join(" "));
    let out = run_capped(cmd, run_as, GIT_TIMEOUT, &what).await?;
    if !out.status.success() {
        // The token is never in argv or the URL, so this is safe to surface —
        // but the message is the agent's to read, so it gets the reason and not
        // the environment.
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("git {} failed: {}", args.join(" "), stderr.trim());
    }
    Ok(())
}

/// Whether something is at `path`. Only "nothing there" is a no: an unreadable
/// path must not be mistaken for an absent one and cloned over.
async fn exists(run_as: NodeUid, path: &Path) -> Result<bool> {
    match as_node::stat(run_as, path).await {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("inspecting {}", path.display())),
    }
}

async fn make_dir(run_as: NodeUid, path: &Path) -> Result<()> {
    as_node::mkdir(run_as, path, 0o700)
        .await
        .with_context(|| format!("creating {}", path.display()))
}

/// Ensure the shared object store for `src` exists and is current.
async fn ensure_store(
    run_as: NodeUid,
    stores: &Path,
    run_dir: &Path,
    src: &GitSource,
    token: Option<&str>,
) -> Result<PathBuf> {
    let store = store_dir(stores, &src.url);
    if exists(run_as, &store.join("HEAD")).await? {
        // The directory is named from a hash of the URL, so this should always
        // hold — but if it ever did not, the agent would silently get somebody
        // else's repository, which is worse than a failed clone. Cheap to check
        // and the failure it prevents is unreadable.
        let mut probe = git_command(run_as, run_dir);
        probe.args([
            "-C",
            &store.to_string_lossy(),
            "remote",
            "get-url",
            "origin",
        ]);
        if let Ok(out) = run_capped(
            probe,
            run_as,
            GIT_QUICK_TIMEOUT,
            "git remote get-url origin",
        )
        .await
        {
            let found = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !found.is_empty() && found != src.url {
                bail!(
                    "the shared clone at {} is {found}, not {}; refusing to hand an agent the \
                     wrong repository",
                    store.display(),
                    src.url
                );
            }
        }
        // A fetch failure is not fatal: an existing store can still serve a
        // worktree at a ref it already has, and refusing to start an agent
        // because a remote was briefly unreachable is a worse failure than a
        // slightly stale checkout.
        if let Err(e) = git(
            run_as,
            run_dir,
            token,
            &["-C", &store.to_string_lossy(), "fetch", "--prune", "origin"],
        )
        .await
        {
            tracing::warn!(error = %e, store = %store.display(), "could not refresh the shared clone; using what is on disk");
        }
        return Ok(store);
    }
    make_dir(run_as, stores).await?;
    // `--bare`: the store is an object database, never a checkout. Nothing
    // works in it, so it cannot accumulate a build tree — which is what filled
    // the volume when every agent had its own full clone.
    git(
        run_as,
        run_dir,
        token,
        &["clone", "--bare", &src.url, &store.to_string_lossy()],
    )
    .await?;
    Ok(store)
}

/// Keyed by a workspace's remote and `vault_ref`: the mirrors to borrow from, the one just
/// fetched first, or why none was.
pub type Mirrors = HashMap<(String, Option<String>), std::result::Result<Vec<PathBuf>, String>>;

/// Where a checkout's objects and refs come from.
#[derive(Clone, Copy)]
pub enum Source<'a> {
    /// The node fetches the remote itself, with the credential. Shared-uid only:
    /// under a split the workspace's credential must not reach a node's uid.
    Remote(Option<&'a str>),
    /// The node borrows from the fetch uid's mirrors and needs no credential.
    Mirrored(&'a Mirrors),
}

/// Checks every pack of a store the migration copied, as the node, and moves a failing one out of
/// git's sight. The copy came from a store any agent could write.
async fn set_aside_bad_packs(
    run_as: NodeUid,
    run_dir: &Path,
    store: &Path,
    quarantined: &mut Vec<String>,
) -> Result<()> {
    let packs = store.join("objects").join("pack");
    let found = match as_node::list(run_as, &packs).await {
        Ok(found) => found,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).context("listing a store's packs"),
    };
    for entry in found {
        let pack = packs.join(&entry.name);
        if pack.extension().is_none_or(|ext| ext != "pack") {
            continue;
        }
        let mut verify = git_command(run_as, run_dir);
        verify
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["-c", "core.hooksPath=/dev/null", "-C"])
            .arg(store)
            .args(["index-pack", "--verify"])
            .arg(&pack);
        let checked = run_capped(verify, run_as, GIT_TIMEOUT, "git index-pack --verify").await?;
        if checked.status.success() {
            continue;
        }
        let aside = store.join("objects").join("pack-quarantine");
        make_dir(run_as, &aside).await?;
        let mut mv = super::child_command("mv", run_as, run_dir);
        mv.arg("-f").arg("--").arg(&pack);
        let index = pack.with_extension("idx");
        if exists(run_as, &index).await? {
            mv.arg(&index);
        }
        mv.arg(&aside);
        let moved = run_capped(mv, run_as, GIT_TIMEOUT, "mv").await?;
        if !moved.status.success() {
            bail!("could not quarantine the bad pack {}", pack.display());
        }
        tracing::warn!(event = "pack_quarantined", pack = %pack.display());
        quarantined.push(format!(
            "pack_quarantined: {} failed verification and was moved to {}",
            pack.display(),
            aside.display()
        ));
    }
    Ok(())
}

/// The node's own store over a mirror: its refs and config, the mirror's objects.
async fn ensure_borrowing_store(
    run_as: NodeUid,
    stores: &Path,
    run_dir: &Path,
    url: &str,
    lenders: &[PathBuf],
    quarantined: &mut Vec<String>,
) -> Result<PathBuf> {
    let mirror = lenders
        .first()
        .context("a store borrows from some mirror")?;
    let store = store_dir(stores, url);
    let (at, from) = (store.to_string_lossy(), mirror.to_string_lossy());
    // The mirror belongs to the fetch uid, which git otherwise refuses to read.
    let safe = format!("safe.directory={from}");
    let cloned = !exists(run_as, &store.join("HEAD")).await?;
    if cloned {
        make_dir(run_as, stores).await?;
        git(
            run_as,
            run_dir,
            None,
            &["-c", &safe, "clone", "--bare", "--shared", &from, &at],
        )
        .await?;
        git(
            run_as,
            run_dir,
            None,
            &["-C", &at, "remote", "set-url", "origin", url],
        )
        .await?;
    }
    // Neither call below follows a link, so a linked `objects/info` fails here.
    let info = store.join("objects").join("info");
    make_dir(run_as, &info).await?;
    let file = info.join("alternates");
    match as_node::stat(run_as, &file).await {
        Ok(found) if found.kind != as_node::Kind::File => {
            bail!("{} is not a plain file", file.display())
        }
        Ok(_) => {}
        // Only a store the migration copied has none: its packs are checked before use.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            set_aside_bad_packs(run_as, run_dir, &store, quarantined).await?
        }
        Err(e) => return Err(e).context("inspecting a store's alternates"),
    }
    // Written whole: nothing already in the file is kept.
    let lines: String = lenders
        .iter()
        .map(|lender| format!("{}\n", lender.join("objects").display()))
        .collect();
    as_node::write(run_as, &file, 0o600, lines.as_bytes())
        .await
        .with_context(|| format!("borrowing from the mirror in {}", store.display()))?;
    if cloned {
        return Ok(store);
    }
    let refs = "+refs/heads/*:refs/remotes/origin/*";
    if let Err(e) = git(
        run_as,
        run_dir,
        None,
        &["-c", &safe, "-C", &at, "fetch", &from, refs],
    )
    .await
    {
        tracing::warn!(error = %e, store = %at, "could not update a store from its mirror");
    }
    Ok(store)
}

/// Materialise one workspace and return the directory the agent will see.
async fn materialise_one(
    run_as: NodeUid,
    stores: &Path,
    ws_root: &Path,
    run_dir: &Path,
    ws: &Workspace,
    source: Source<'_>,
    quarantined: &mut Vec<String>,
) -> Result<PathBuf> {
    let rel = wheel_board::normalize_chest_key(&ws.path)
        .map_err(|_| anyhow::anyhow!("workspace path {:?} is not a safe relative path", ws.path))?;
    let dest = ws_root.join(&rel);

    let Some(src) = &ws.git else {
        make_dir(run_as, &dest).await?;
        return Ok(dest);
    };

    // Already a checkout: leave it alone. The agent has work in there, and
    // re-materialising over it would discard uncommitted changes — the thing
    // this engine must never do to somebody else's tree.
    if exists(run_as, &dest.join(".git")).await? {
        return Ok(dest);
    }

    let (store, token) = match source {
        Source::Remote(token) => (
            ensure_store(run_as, stores, run_dir, src, token).await?,
            token,
        ),
        Source::Mirrored(mirrors) => {
            let lenders = match mirrors.get(&(src.url.clone(), src.vault_ref.clone())) {
                Some(Ok(lenders)) => lenders,
                Some(Err(why)) => bail!("{why}"),
                None => bail!("no mirror was fetched for {}", src.url),
            };
            let store =
                ensure_borrowing_store(run_as, stores, run_dir, &src.url, lenders, quarantined)
                    .await?;
            (store, None)
        }
    };
    if let Some(parent) = dest.parent() {
        make_dir(run_as, parent).await?;
    }
    // Stale administrative entries from a worktree whose directory was removed
    // out from under git would make `add` refuse.
    let _ = git(
        run_as,
        run_dir,
        token,
        &["-C", &store.to_string_lossy(), "worktree", "prune"],
    )
    .await;

    let git_ref = src.git_ref.clone().unwrap_or_else(|| "HEAD".to_string());
    git(
        run_as,
        run_dir,
        token,
        &[
            "-C",
            &store.to_string_lossy(),
            "worktree",
            "add",
            "--detach",
            &dest.to_string_lossy(),
            &git_ref,
        ],
    )
    .await?;
    Ok(dest)
}

/// Re-register the checkouts of `workspaces` after `ws_root` has moved.
pub async fn reconnect(run_as: NodeUid, run_dir: &Path, ws_root: &Path, workspaces: &[Workspace]) {
    for ws in workspaces.iter().filter(|ws| ws.git.is_some()) {
        let Ok(rel) = wheel_board::normalize_chest_key(&ws.path) else {
            continue;
        };
        let checkout = ws_root.join(rel);
        if !matches!(exists(run_as, &checkout.join(".git")).await, Ok(true)) {
            continue;
        }
        let dir = checkout.to_string_lossy();
        if let Err(e) = git(run_as, run_dir, None, &["-C", &dir, "worktree", "repair"]).await {
            tracing::warn!(path = %dir, error = %e, "could not reconnect a retired checkout");
        }
    }
}

/// The outcome of materialising an agent's workspaces.
///
/// `failures` is carried out rather than only logged because the engine log is
/// not where anyone looks. A workspace that failed to clone leaves the agent
/// running with a missing directory, which presents as "the agent did something
/// odd" — the caller puts these on the agent's own log stream so the reason is
/// visible next to the behaviour it explains.
pub struct Materialised {
    pub cwd: Option<PathBuf>,
    pub failures: Vec<String>,
    /// Packs moved out of a store because they did not verify.
    pub quarantined: Vec<String>,
}

/// Materialise every workspace an agent declares. Returns the child's cwd —
/// the first workspace, per §3e.
pub async fn materialise(
    run_as: NodeUid,
    stores: &Path,
    ws_root: &Path,
    run_dir: &Path,
    workspaces: &[Workspace],
    source: Source<'_>,
) -> Result<Materialised> {
    let mut cwd = None;
    let mut failures = Vec::new();
    let mut quarantined = Vec::new();
    for ws in workspaces {
        let one = materialise_one(
            run_as,
            stores,
            ws_root,
            run_dir,
            ws,
            source,
            &mut quarantined,
        )
        .await;
        match one {
            Ok(dir) => {
                if cwd.is_none() {
                    cwd = Some(dir);
                }
            }
            // One unusable workspace must not stop the agent: it may have three
            // and need two. The agent finds the directory missing and can say
            // so, which is more useful than a start that never happens.
            Err(e) => {
                tracing::error!(
                    path = %ws.path,
                    error = %e,
                    "could not materialise this workspace; the agent starts without it"
                );
                failures.push(format!("workspace {:?}: {e}", ws.path));
            }
        }
    }
    Ok(Materialised {
        cwd,
        failures,
        quarantined,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn me() -> NodeUid {
        NodeUid::for_slot(0).unwrap()
    }

    fn seed_repo(at: &Path) {
        let run = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .args(args)
                .current_dir(at)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .output()
                .unwrap();
            assert!(
                ok.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&ok.stderr)
            );
        };
        std::fs::create_dir_all(at).unwrap();
        run(&["init", "-q", "-b", "main"]);
        std::fs::write(at.join("README"), "hello").unwrap();
        run(&["add", "README"]);
        run(&["commit", "-qm", "first"]);
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "wheel-ws-{name}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[tokio::test]
    async fn a_retired_checkout_keeps_its_commit_after_the_name_is_used_again() {
        let root = scratch("retired");
        let origin = root.join("origin");
        seed_repo(&origin);
        let ws = vec![Workspace {
            path: "wheel".into(),
            git: Some(GitSource {
                url: format!("file://{}", origin.display()),
                git_ref: None,
                vault_ref: None,
            }),
        }];
        let (data, run) = (root.join("data"), root.join("run"));
        std::fs::create_dir_all(&run).unwrap();
        let (stores, own) = (data.join("repos"), data.join("ws/alice"));
        let start = || materialise(me(), &stores, &own, &run, &ws, Source::Remote(None));
        let git_in = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?} in {}", dir.display());
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };

        let checkout = start().await.unwrap().cwd.unwrap();
        std::fs::write(checkout.join("work"), "unpushed").unwrap();
        git_in(&checkout, &["add", "work"]);
        git_in(&checkout, &["commit", "-qm", "unpushed work"]);
        let commit = git_in(&checkout, &["rev-parse", "HEAD"]);

        let retired = data.join("ws/.retired-alice");
        std::fs::rename(&own, &retired).unwrap();
        reconnect(me(), &run, &retired, &ws).await;
        let fresh = start().await.unwrap().cwd.unwrap();

        assert!(!fresh.join("work").exists());
        assert_eq!(
            git_in(&retired.join("wheel"), &["rev-parse", "HEAD"]),
            commit
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A8, which is the whole design rather than a later optimisation: two
    /// agents on one repository share ONE object store and cost a worktree
    /// each. Measured today, the alternative was 1.9 GB per agent and three
    /// agents filling a 4.6 GB volume.
    #[tokio::test]
    async fn two_agents_on_one_repo_share_a_single_object_store() {
        let root = scratch("shared");
        let origin = root.join("origin");
        seed_repo(&origin);
        let url = format!("file://{}", origin.display());

        let data = root.join("data");
        let run = root.join("run");
        std::fs::create_dir_all(&run).unwrap();
        let ws = vec![Workspace {
            path: "wheel".into(),
            git: Some(GitSource {
                url: url.clone(),
                git_ref: None,
                vault_ref: None,
            }),
        }];

        // A run dir EACH, because that is how the engine calls this — it is
        // per node. Sharing one here made the test blind to a store keyed on
        // anything agent-specific, which is precisely the regression it exists
        // to catch.
        let run_a = run.join("alice");
        let run_b = run.join("bob");
        std::fs::create_dir_all(&run_a).unwrap();
        std::fs::create_dir_all(&run_b).unwrap();
        let a = materialise(
            me(),
            &data.join("repos"),
            &data.join("ws/alice"),
            &run_a,
            &ws,
            Source::Remote(None),
        )
        .await
        .unwrap()
        .cwd
        .unwrap();
        let b = materialise(
            me(),
            &data.join("repos"),
            &data.join("ws/bob"),
            &run_b,
            &ws,
            Source::Remote(None),
        )
        .await
        .unwrap()
        .cwd
        .unwrap();

        assert!(a.join("README").exists(), "alice got a real checkout");
        assert!(b.join("README").exists(), "bob got a real checkout");
        assert_ne!(a, b, "each agent works in its own directory");

        let stores: Vec<_> = std::fs::read_dir(data.join("repos"))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(
            stores.len(),
            1,
            "one repository must mean one object store, however many agents check it out"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// Finding 036, asserted where it happened: after a clone there must be no
    /// credential anywhere in the tree — not in `.git/config`, not in a remote
    /// URL, not in a leftover helper file.
    #[tokio::test]
    async fn a_materialised_workspace_has_no_credential_on_disk() {
        let root = scratch("nocreds");
        let origin = root.join("origin");
        seed_repo(&origin);
        let url = format!("file://{}", origin.display());

        let data = root.join("data");
        let run = root.join("run");
        std::fs::create_dir_all(&run).unwrap();
        let ws = vec![Workspace {
            path: "repo".into(),
            git: Some(GitSource {
                url,
                git_ref: None,
                vault_ref: None,
            }),
        }];

        let token = "ghp_thisisaplantedcredential000000000000";
        materialise(
            me(),
            &data.join("repos"),
            &data.join("ws/a"),
            &run,
            &ws,
            Source::Remote(Some(token)),
        )
        .await
        .unwrap();

        // Planted in the production shape, so a detector that finds nothing is
        // failing to look rather than finding nothing to find.
        let mut hits = Vec::new();
        fn walk(dir: &Path, token: &str, hits: &mut Vec<String>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, token, hits);
                } else if std::fs::read(&p)
                    .map(|b| String::from_utf8_lossy(&b).contains(token))
                    .unwrap_or(false)
                {
                    hits.push(p.display().to_string());
                }
            }
        }
        walk(&data, token, &mut hits);
        walk(&run, token, &mut hits);
        assert!(hits.is_empty(), "the token reached disk at: {hits:?}");
        std::fs::remove_dir_all(&root).ok();
    }

    /// Two agents cannot both hold one branch — `git worktree` refuses it — so
    /// checkouts are detached. If this ever became a branch checkout, the
    /// SECOND agent on a repo would fail to start.
    fn git_in(at: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(at)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    /// A store as the migration leaves it (its own packed objects, no alternates), and a mirror
    /// holding one commit more.
    struct Migrated {
        root: PathBuf,
        url: String,
        store: PathBuf,
        mirror: PathBuf,
        /// A mirror borrowed from under an earlier credential.
        earlier: Option<PathBuf>,
    }

    impl Migrated {
        fn new(name: &str) -> Self {
            let root = scratch(name);
            let origin = root.join("origin");
            seed_repo(&origin);
            let url = format!("file://{}", origin.display());
            let (mirror, repos) = (root.join("mirror"), root.join("repos"));
            std::fs::create_dir_all(root.join("run")).unwrap();
            std::fs::create_dir_all(&repos).unwrap();
            let store = store_dir(&repos, &url);
            let at = store.to_str().unwrap();
            git_in(&root, &["clone", "-q", "--bare", "--no-local", &url, at]);
            git_in(&store, &["repack", "-adq"]);
            std::fs::write(origin.join("README"), "newer").unwrap();
            git_in(&origin, &["commit", "-qam", "second"]);
            let at = mirror.to_str().unwrap();
            git_in(&root, &["clone", "-q", "--bare", &url, at]);
            Self {
                root,
                url,
                store,
                mirror,
                earlier: None,
            }
        }

        fn alternates(&self) -> PathBuf {
            self.store.join("objects/info/alternates")
        }

        fn lender(&self) -> String {
            format!("{}\n", self.mirror.join("objects").display())
        }

        async fn checkout(&self) -> Materialised {
            let ws = vec![Workspace {
                path: "r".into(),
                git: Some(GitSource {
                    url: self.url.clone(),
                    git_ref: Some("origin/main".into()),
                    vault_ref: None,
                }),
            }];
            let lenders = std::iter::once(self.mirror.clone()).chain(self.earlier.clone());
            let lenders = lenders.collect::<Vec<_>>();
            let mirrors = Mirrors::from([((self.url.clone(), None), Ok(lenders))]);
            materialise(
                me(),
                &self.root.join("repos"),
                &self.root.join("ws"),
                &self.root.join("run"),
                &ws,
                Source::Mirrored(&mirrors),
            )
            .await
            .unwrap()
        }
    }

    impl Drop for Migrated {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.root).ok();
        }
    }

    /// Migration writes no alternates, because no mirror exists yet. The next checkout after one
    /// does must borrow from it.
    #[tokio::test]
    async fn a_migrated_store_borrows_from_the_mirror_at_the_next_checkout() {
        let m = Migrated::new("migrated-alternates");
        assert!(!m.alternates().exists());
        let out = m.checkout().await;
        assert!(out.failures.is_empty(), "{:?}", out.failures);
        assert!(out.quarantined.is_empty(), "{:?}", out.quarantined);
        assert_eq!(std::fs::read_to_string(m.alternates()).unwrap(), m.lender());
        // Only the mirror ever had this commit, so reading it proves the borrow.
        let readme = out.cwd.unwrap().join("README");
        assert_eq!(std::fs::read_to_string(readme).unwrap(), "newer");
    }

    #[tokio::test]
    async fn a_changed_credential_keeps_borrowing_from_the_old_mirror() {
        let mut m = Migrated::new("alternates-two");
        let old = m.root.join("old-mirror");
        let at = old.to_str().unwrap();
        git_in(&m.root, &["clone", "-q", "--bare", &m.url, at]);
        m.earlier = Some(old.clone());
        let out = m.checkout().await;
        assert!(out.failures.is_empty(), "{:?}", out.failures);
        let both = format!("{}{}\n", m.lender(), old.join("objects").display());
        assert_eq!(std::fs::read_to_string(m.alternates()).unwrap(), both);
    }

    #[tokio::test]
    async fn what_was_already_in_alternates_is_replaced() {
        let m = Migrated::new("alternates-replaced");
        std::fs::create_dir_all(m.store.join("objects/info")).unwrap();
        std::fs::write(m.alternates(), "/planted/objects\n").unwrap();
        let out = m.checkout().await;
        assert!(out.failures.is_empty(), "{:?}", out.failures);
        assert_eq!(std::fs::read_to_string(m.alternates()).unwrap(), m.lender());
    }

    #[tokio::test]
    async fn a_linked_alternates_file_is_refused() {
        let m = Migrated::new("alternates-link");
        std::fs::create_dir_all(m.store.join("objects/info")).unwrap();
        let outside = m.root.join("outside");
        std::fs::write(&outside, "kept").unwrap();
        std::os::unix::fs::symlink(&outside, m.alternates()).unwrap();
        let out = m.checkout().await;
        assert!(out.cwd.is_none() && out.failures.len() == 1);
        assert_eq!(std::fs::read_to_string(outside).unwrap(), "kept");
    }

    #[tokio::test]
    async fn a_linked_objects_info_is_refused() {
        let m = Migrated::new("info-link");
        let (info, outside) = (m.store.join("objects/info"), m.root.join("outside"));
        std::fs::create_dir(&outside).unwrap();
        std::fs::remove_dir_all(&info).ok();
        std::os::unix::fs::symlink(&outside, &info).unwrap();
        let out = m.checkout().await;
        assert!(out.cwd.is_none() && out.failures.len() == 1);
        assert_eq!(std::fs::read_dir(outside).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn a_corrupted_pack_is_quarantined_before_the_store_borrows() {
        use std::os::unix::fs::PermissionsExt;
        let m = Migrated::new("bad-pack");
        let pack = std::fs::read_dir(m.store.join("objects/pack"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|e| e == "pack"))
            .unwrap();
        let mut bytes = std::fs::read(&pack).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 0xff;
        std::fs::set_permissions(&pack, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&pack, bytes).unwrap();

        let out = m.checkout().await;
        assert_eq!(out.quarantined.len(), 1, "{:?}", out.quarantined);
        assert!(!pack.exists() && !pack.with_extension("idx").exists());
        assert!(m
            .store
            .join("objects/pack-quarantine")
            .join(pack.file_name().unwrap())
            .exists());
    }

    #[tokio::test]
    async fn a_checkout_holds_no_branch_so_a_second_agent_can_have_one_too() {
        let root = scratch("detached");
        let origin = root.join("origin");
        seed_repo(&origin);
        let url = format!("file://{}", origin.display());
        let data = root.join("data");
        let run = root.join("run");
        std::fs::create_dir_all(&run).unwrap();
        let ws = vec![Workspace {
            path: "r".into(),
            git: Some(GitSource {
                url,
                git_ref: Some("main".into()),
                vault_ref: None,
            }),
        }];

        materialise(
            me(),
            &data.join("repos"),
            &data.join("ws/one"),
            &run,
            &ws,
            Source::Remote(None),
        )
        .await
        .unwrap();
        let second = materialise(
            me(),
            &data.join("repos"),
            &data.join("ws/two"),
            &run,
            &ws,
            Source::Remote(None),
        )
        .await
        .unwrap();
        assert!(
            second
                .cwd
                .map(|d| d.join("README").exists())
                .unwrap_or(false),
            "a second agent on the same ref must still get a checkout"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// An agent's uncommitted work is not ours to discard: re-materialising
    /// over an existing checkout must be a no-op.
    #[tokio::test]
    async fn re_materialising_leaves_an_existing_checkout_alone() {
        let root = scratch("idempotent");
        let origin = root.join("origin");
        seed_repo(&origin);
        let url = format!("file://{}", origin.display());
        let data = root.join("data");
        let run = root.join("run");
        std::fs::create_dir_all(&run).unwrap();
        let ws = vec![Workspace {
            path: "r".into(),
            git: Some(GitSource {
                url,
                git_ref: None,
                vault_ref: None,
            }),
        }];
        let ws_root = data.join("ws/a");

        let dir = materialise(
            me(),
            &data.join("repos"),
            &ws_root,
            &run,
            &ws,
            Source::Remote(None),
        )
        .await
        .unwrap()
        .cwd
        .unwrap();
        std::fs::write(dir.join("WIP"), "half-finished work").unwrap();

        materialise(
            me(),
            &data.join("repos"),
            &ws_root,
            &run,
            &ws,
            Source::Remote(None),
        )
        .await
        .unwrap();
        assert!(
            dir.join("WIP").exists(),
            "re-materialising must not discard an agent's uncommitted work"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn a_child_that_outlives_its_limit_is_killed_and_reported() {
        let mut cmd = super::super::child_command("sleep", me(), Path::new("/"));
        cmd.arg("30");
        let started = std::time::Instant::now();
        let err = run_capped(cmd, me(), Duration::from_millis(300), "sleep 30")
            .await
            .expect_err("a child past its limit must fail, not block");

        assert!(
            started.elapsed() < Duration::from_secs(5),
            "run_capped waited {:?} — it returned only when the child did, so nothing is bounded",
            started.elapsed()
        );
        let msg = err.to_string();
        assert!(
            msg.contains("sleep 30") && msg.contains("exceeded"),
            "the error must name the command and why it stopped, got: {msg}"
        );
    }

    #[tokio::test]
    async fn a_workspace_git_childs_tmpdir_is_the_nodes_run_directory() {
        let run_dir = scratch("git-tmpdir");
        std::fs::create_dir_all(&run_dir).unwrap();
        // A git alias run by the shell, so this is what git and its helpers really see.
        let out = git_command(me(), &run_dir)
            .args(["-c", r#"alias.tmp=!printf %s "$TMPDIR""#, "tmp"])
            .output()
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            run_dir.display().to_string()
        );
        std::fs::remove_dir_all(&run_dir).ok();
    }

    #[tokio::test]
    async fn a_child_inside_its_limit_returns_its_output() {
        let mut cmd = super::super::child_command("echo", me(), Path::new("/"));
        cmd.arg("hello");
        let out = run_capped(cmd, me(), Duration::from_secs(30), "echo")
            .await
            .expect("a fast child must succeed");
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hello");
    }

    /// `kill_on_drop` is the whole reason a timeout is safe: without it the
    /// child outlives the future that gave up on it and keeps holding the
    /// repository lock, so the NEXT clone fails for a reason that names the
    /// wrong thing.
    #[tokio::test]
    async fn the_killed_child_is_actually_dead_not_merely_abandoned() {
        let marker = std::env::temp_dir().join(format!("wheel-capped-{}", std::process::id()));
        std::fs::remove_file(&marker).ok();

        let mut cmd = super::super::child_command("sh", me(), Path::new("/"));
        cmd.arg("-c")
            .arg(format!("sleep 2; touch {}", marker.display()));
        let _ = run_capped(cmd, me(), Duration::from_millis(200), "sh").await;

        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(
            !marker.exists(),
            "the child ran to completion after we gave up on it — it was abandoned, not killed"
        );
        std::fs::remove_file(&marker).ok();
    }

    #[tokio::test]
    async fn a_workspace_that_cannot_be_cloned_is_reported_not_just_logged() {
        let root = std::env::temp_dir().join(format!("wheel-badws-{}", std::process::id()));
        let data = root.join("data");
        let run = data.join("run");
        std::fs::create_dir_all(&run).unwrap();
        let ws = vec![Workspace {
            path: "r".into(),
            // A local path that does not exist: git fails immediately, so the
            // test neither reaches the network nor waits on a timeout.
            git: Some(GitSource {
                url: format!("file://{}", root.join("no-such-repo.git").display()),
                git_ref: None,
                vault_ref: None,
            }),
        }];

        let out = materialise(
            me(),
            &data.join("repos"),
            &data.join("ws/a"),
            &run,
            &ws,
            Source::Remote(None),
        )
        .await
        .expect("a failed workspace is a reported outcome, not an error");

        assert!(
            out.cwd.is_none(),
            "nothing was materialised, so there is no cwd"
        );
        assert_eq!(out.failures.len(), 1, "the one failure must be carried out");
        assert!(
            out.failures[0].contains("\"r\""),
            "the failure must name which workspace it was, got: {}",
            out.failures[0]
        );
        std::fs::remove_dir_all(&root).ok();
    }
}
