//! The git mirror's fetch, run as the fetch uid (plan D1 and D4). Nodes borrow its
//! objects read-only, so nothing a node can write may decide what it runs or where it fetches from.

use std::collections::HashMap;
use std::io::Write;
use std::net::IpAddr;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{bail, Context, Result};
use hmac::{Hmac, Mac};
use rand::RngCore;
use sha2::Sha256;
use uuid::Uuid;
use wheel_kernel::as_node::{self, KillGuard};
use wheel_kernel::spawn::{NodeUid, SystemUid};

use super::child_command;

/// Root-owned in the image, so nothing can replace what git runs for a password.
const ASKPASS: &str = "/usr/local/libexec/wheel-git-askpass";
const ENV_ASKPASS_FILE: &str = "WHEEL_ASKPASS_FILE";
/// The only host askpass answers for.
const ENV_ASKPASS_HOST: &str = "WHEEL_ASKPASS_HOST";
const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

/// On the command line, where no config file or environment variable can undo them.
const POLICY: [&str; 10] = [
    "-c",
    "protocol.allow=never",
    "-c",
    "protocol.https.allow=always",
    "-c",
    "credential.helper=",
    // A redirect would pick an address the policy never saw.
    "-c",
    "http.followRedirects=false",
    // Never pruned or repacked: a node's clone may be all that refers to an object.
    "-c",
    "gc.auto=0",
];

/// One spelling of a remote, used for the policy check, the mirror's key, the
/// pinned address, askpass and git alike.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Remote {
    host: String,
    url: String,
}

/// Only `https://host[:443]/path`. What could be read two ways is refused rather
/// than rewritten: user info, another port, an IP address, a non-ASCII host
/// (write it as punycode), escapes, queries, fragments and dot segments.
pub(super) fn canonical(url: &str) -> Result<Remote> {
    let refuse = |why: &str| anyhow::anyhow!("the mirror's remote URL {why}");
    if !url
        .bytes()
        .all(|b| b.is_ascii_graphic() && !b"%?#\\@".contains(&b))
    {
        return Err(refuse(
            "has user info, an escape, a query or a character outside plain ASCII",
        ));
    }
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| refuse("is not https"))?;
    if !scheme.eq_ignore_ascii_case("https") {
        return Err(refuse("is not https"));
    }
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = authority.strip_suffix(":443").unwrap_or(authority);
    let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    let label =
        |l: &str| !l.is_empty() && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    // A last label of digits is how every spelling of an IPv4 address ends.
    let numeric = host
        .rsplit('.')
        .next()
        .is_some_and(|l| l.starts_with("0x") || l.bytes().all(|b| b.is_ascii_digit()));
    if !host.split('.').all(label) || numeric {
        return Err(refuse("does not name a host, on port 443"));
    }
    let path = path.trim_end_matches('/');
    if path.is_empty() || path.split('/').any(|s| matches!(s, "" | "." | "..")) {
        return Err(refuse("has no plain repository path"));
    }
    let url = format!("https://{host}/{path}");
    Ok(Remote { host, url })
}

/// The address to connect to: refused if any the name has is not public.
async fn approve(host: &str) -> Result<IpAddr> {
    if wheel_board::tool::host_is_denied(host) {
        bail!("the mirror's remote host {host} is not allowed");
    }
    let found: Vec<IpAddr> = tokio::net::lookup_host((host, 443))
        .await
        .with_context(|| format!("resolving {host}"))?
        .map(|addr| addr.ip())
        .collect();
    if found.iter().any(|ip| wheel_board::tool::ip_is_denied(*ip)) {
        bail!("the mirror's remote host {host} has an address that is not public");
    }
    found
        .first()
        .copied()
        .with_context(|| format!("{host} has no address"))
}

/// git resolves nothing itself: the name is pinned to the approved address.
fn pinned(remote: &Remote, address: IpAddr) -> Vec<String> {
    let mut args: Vec<String> = POLICY.iter().map(|s| s.to_string()).collect();
    let address = match address {
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => format!("[{ip}]"),
    };
    args.push("-c".into());
    args.push(format!("http.curloptResolve={}:443:{address}", remote.host));
    args
}

fn fetch_args(repo: &Path, remote: &Remote, address: IpAddr) -> Vec<String> {
    let mut args = pinned(remote, address);
    args.push("-C".into());
    args.push(repo.display().to_string());
    args.extend(
        [
            "fetch",
            "--no-write-fetch-head",
            "--end-of-options",
            &remote.url,
            "+refs/heads/*:refs/heads/*",
            "+refs/tags/*:refs/tags/*",
        ]
        .map(String::from),
    );
    args
}

/// Set over a cleared environment. `token_file` is a path; the token is only ever in the file.
fn fetch_env(home: &Path, tmp: &Path, token: Option<(&Path, &str)>) -> Vec<(&'static str, String)> {
    let mut env = vec![
        ("GIT_CONFIG_NOSYSTEM", "1".to_string()),
        ("GIT_CONFIG_GLOBAL", "/dev/null".to_string()),
        ("GIT_TERMINAL_PROMPT", "0".to_string()),
        ("HOME", home.display().to_string()),
        ("TMPDIR", tmp.display().to_string()),
    ];
    if let Some((file, host)) = token {
        env.push(("GIT_ASKPASS", ASKPASS.to_string()));
        env.push((ENV_ASKPASS_FILE, file.display().to_string()));
        env.push((ENV_ASKPASS_HOST, host.to_string()));
    }
    env
}

async fn git(
    run_as: NodeUid,
    cwd: &Path,
    args: &[String],
    env: &[(&str, String)],
) -> Result<String> {
    let mut cmd = child_command("git", run_as, cwd);
    cmd.args(args)
        .envs(env.iter().map(|(k, v)| (*k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let child = cmd.spawn().context("spawning git")?;
    let mut guard = KillGuard::group(&child, run_as);
    let Ok(out) = tokio::time::timeout(TIMEOUT, child.wait_with_output()).await else {
        bail!("the mirror fetch exceeded {}s", TIMEOUT.as_secs());
    };
    guard.disarm();
    let out = out.context("running git")?;
    if !out.status.success() {
        bail!(
            "the mirror fetch failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The remote's default branch, from `ls-remote --symref`.
fn head_of(listing: &str) -> Option<&str> {
    listing
        .lines()
        .find_map(|line| line.strip_prefix("ref: ")?.strip_suffix("\tHEAD"))
        .filter(|branch| branch.starts_with("refs/heads/"))
}

/// Two agents starting at once must not fetch into one mirror together.
fn lock_of(repo: &Path) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let mut locks = LOCKS.get_or_init(Default::default).lock().unwrap();
    locks.entry(repo.to_path_buf()).or_default().clone()
}

/// Which mirror of a remote this is. Nodes can list no mirror, so without the salt a node learns
/// only the names of those it was given, and none is shared between two credentials.
#[derive(Debug, Clone, Copy)]
pub struct Key<'a> {
    pub salt: &'a [u8; 32],
    /// Names the credential the fetch uses, never its value.
    pub credential: &'a str,
}

/// The project's mirror salt, made on first use in the engine's own `dir`.
pub fn salt(dir: &Path) -> Result<[u8; 32]> {
    static ONE_WRITER: Mutex<()> = Mutex::new(());
    let _writer = ONE_WRITER.lock().unwrap();
    let path = dir.join("mirror-salt");
    match std::fs::read(&path) {
        Ok(found) => return found.try_into().ok().context("the mirror salt is damaged"),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(e).context("reading the mirror salt")
        }
        Err(_) => {}
    }
    let mut salt = [0; 32];
    rand::rngs::OsRng.fill_bytes(&mut salt);
    let temp = dir.join(format!("mirror-salt.{}", Uuid::new_v4().simple()));
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)
        .and_then(|mut file| {
            file.write_all(&salt)?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&temp, &path))
        .context("writing the mirror salt")?;
    Ok(salt)
}

/// The mirror of `url` left by an earlier fetch, for when this one fails.
pub fn existing(mirror: &Path, url: &str, key: Key<'_>) -> Option<PathBuf> {
    let repo = mirror_of(mirror, &canonical(url).ok()?, key);
    repo.join("HEAD").is_file().then_some(repo)
}

/// Bring the mirror of `url` up to date and return where it is. `url` comes from engine
/// configuration, never from a node. `mirror` and `fetch_run` are the host's directories for the
/// fetch uid; the run directory, token included, is removed however the fetch ends.
pub async fn fetch(
    mirror: &Path,
    fetch_run: &Path,
    url: &str,
    key: Key<'_>,
    token: Option<&str>,
) -> Result<PathBuf> {
    let remote = canonical(url).context("workspace_url_refused")?;
    let address = approve(&remote.host).await?;
    let repo = mirror_of(mirror, &remote, key);
    fetch_from(repo, fetch_run, &remote, address, token).await
}

/// Where `remote` is mirrored for one credential: 32 hex of HMAC-SHA256.
pub(super) fn mirror_of(mirror: &Path, remote: &Remote, key: Key<'_>) -> PathBuf {
    let mut mac = Hmac::<Sha256>::new_from_slice(key.salt).expect("any key length is accepted");
    mac.update(format!("{}\n{}", remote.url, key.credential).as_bytes());
    let digest = mac.finalize().into_bytes();
    mirror.join(
        digest[..16]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>(),
    )
}

/// [`fetch`] once the address has been approved.
async fn fetch_from(
    repo: PathBuf,
    fetch_run: &Path,
    remote: &Remote,
    address: IpAddr,
    token: Option<&str>,
) -> Result<PathBuf> {
    let run_as = NodeUid::system(SystemUid::Fetch);
    let run = fetch_run.join(Uuid::new_v4().simple().to_string());
    let lock = lock_of(&repo);
    let _one_at_a_time = lock.lock().await;
    let fetched = fetch_in(run_as, &repo, &run, remote, address, token).await;
    if let Err(e) = as_node::remove_tree(run_as, &run).await {
        tracing::error!(run = %run.display(), error = %e, "could not remove a fetch's run directory");
    }
    fetched.map(|()| repo)
}

/// Make the run directory, put the token in a file there, and return git's environment.
async fn stage(
    run_as: NodeUid,
    run: &Path,
    host: &str,
    token: Option<&str>,
) -> Result<Vec<(&'static str, String)>> {
    let (home, tmp) = (run.join("home"), run.join("tmp"));
    for dir in [&home, &tmp] {
        as_node::mkdir(run_as, dir, 0o700)
            .await
            .context("creating the fetch's run directory")?;
    }
    let token_file = match token {
        Some(token) => {
            let file = run.join("token");
            as_node::write(run_as, &file, 0o600, token.as_bytes())
                .await
                .context("writing the fetch's token file")?;
            Some(file)
        }
        None => None,
    };
    Ok(fetch_env(
        &home,
        &tmp,
        token_file.as_deref().map(|file| (file, host)),
    ))
}

async fn fetch_in(
    run_as: NodeUid,
    repo: &Path,
    run: &Path,
    remote: &Remote,
    address: IpAddr,
    token: Option<&str>,
) -> Result<()> {
    let env = stage(run_as, run, &remote.host, token).await?;
    // Readable by every node whatever the engine's umask, writable by the fetch uid alone. The
    // empty template leaves no hooks. Safe to repeat.
    let init = ["init", "--quiet", "--bare", "--shared=0644", "--template="]
        .map(String::from)
        .into_iter()
        .chain([repo.display().to_string()])
        .collect::<Vec<_>>();
    git(run_as, run, &init, &env).await?;
    git(run_as, run, &fetch_args(repo, remote, address), &env).await?;
    let mut ask = pinned(remote, address);
    ask.extend(
        [
            "ls-remote",
            "--symref",
            "--end-of-options",
            &remote.url,
            "HEAD",
        ]
        .map(String::from),
    );
    let listing = git(run_as, run, &ask, &env).await?;
    if let Some(branch) = head_of(&listing) {
        let set = [
            "-C",
            &repo.to_string_lossy(),
            "symbolic-ref",
            "HEAD",
            branch,
        ]
        .map(String::from);
        git(run_as, run, &set, &env).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote() -> Remote {
        canonical("https://example.invalid/o/r.git").unwrap()
    }

    const KEY: Key<'static> = Key {
        salt: &[7; 32],
        credential: "anon",
    };

    #[test]
    fn a_mirror_is_named_by_its_credential_and_the_projects_salt() {
        let root = std::env::temp_dir().join(format!("wheel-salt-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let first = salt(&root).unwrap();
        assert_eq!(salt(&root).unwrap(), first);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        let held = Key {
            credential: "vault:1/TOKEN",
            ..KEY
        };
        let other_salt = Key {
            salt: &first,
            ..KEY
        };
        let at = |key| mirror_of(Path::new("/m"), &remote(), key);
        assert_ne!(at(KEY), at(held));
        assert_ne!(at(KEY), at(other_salt));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn every_spelling_of_a_remote_has_one_key_and_the_ambiguous_ones_are_refused() {
        for spelling in [
            "HTTPS://Example.Invalid/o/r.git",
            "https://example.invalid./o/r.git",
            "https://example.invalid:443/o/r.git",
            "https://example.invalid/o/r.git/",
        ] {
            let same = canonical(spelling).unwrap();
            assert_eq!(same, remote(), "{spelling}");
            let shared = mirror_of(Path::new("/m"), &remote(), KEY);
            assert_eq!(mirror_of(Path::new("/m"), &same, KEY), shared, "{spelling}");
        }
        assert_eq!(
            mirror_of(Path::new("/m"), &remote(), KEY).as_os_str().len(),
            "/m/".len() + 32
        );
        for refused in [
            "http://example.invalid/r",
            "file:///srv/r",
            "/srv/r",
            "https://x:s3cret@example.invalid/r",
            "https://example.invalid:8443/r",
            "https://127.0.0.1/r",
            "https://127.1/r",
            "https://0x7f000001/r",
            "https://[::1]/r",
            "https://ex\u{e4}mple.invalid/r",
            "https://example.invalid/a/../r",
            "https://example.invalid/%2e%2e/r",
            "https://example.invalid/r?x=1",
            "https://example.invalid",
            "https:///r",
        ] {
            assert!(canonical(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn a_punycode_host_is_one_remote_however_it_is_cased_and_its_unicode_form_is_refused() {
        let one = canonical("https://xn--bcher-kva.invalid/r").unwrap();
        let other = canonical("HTTPS://XN--BCHER-KVA.Invalid.:443/r/").unwrap();
        assert_eq!(one, other);
        assert!(canonical("https://b\u{fc}cher.invalid/r").is_err());
    }

    #[test]
    fn askpass_gives_the_token_only_to_the_host_that_was_checked() {
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docker/git-askpass.sh");
        let file = std::env::temp_dir().join(format!("wheel-askpass-{}", Uuid::new_v4()));
        std::fs::write(&file, "s3cret-fixture").unwrap();
        let asked = |prompt: &str| {
            std::process::Command::new("sh")
                .args([script, prompt])
                .env(ENV_ASKPASS_HOST, "example.invalid")
                .env(ENV_ASKPASS_FILE, &file)
                .output()
                .unwrap()
        };
        let ours = asked("Password for 'https://x-access-token@example.invalid': ");
        assert_eq!(ours.stdout, b"s3cret-fixture");
        for elsewhere in [
            "Password for 'https://x-access-token@other.invalid': ",
            "Password for 'https://x-access-token@example.invalid.other.invalid': ",
            "Password for 'http://x-access-token@example.invalid': ",
        ] {
            let out = asked(elsewhere);
            assert!(
                !out.status.success() && out.stdout.is_empty(),
                "{elsewhere}"
            );
        }
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn only_a_branch_is_taken_as_the_remotes_head() {
        let listing = "ref: refs/heads/trunk\tHEAD\n0000\tHEAD\n";
        assert_eq!(head_of(listing), Some("refs/heads/trunk"));
        assert_eq!(head_of("ref: --upload-pack=x\tHEAD\n"), None);
        assert_eq!(head_of("0000\tHEAD\n"), None);
    }

    #[tokio::test]
    async fn an_address_that_is_not_public_is_never_approved() {
        assert!(approve("localhost").await.is_err());
    }

    #[tokio::test]
    async fn the_fetch_states_its_policy_on_the_command_line_and_carries_no_secret() {
        let address = "2001:db8::1".parse().unwrap();
        let args = fetch_args(Path::new("/d/mirror/r"), &remote(), address);
        for setting in [
            "protocol.allow=never",
            "protocol.https.allow=always",
            // Empty: no helper, so nothing caches the token.
            "credential.helper=",
            "http.followRedirects=false",
            "http.curloptResolve=example.invalid:443:[2001:db8::1]",
        ] {
            let at = args.iter().position(|a| a == setting).unwrap();
            assert_eq!(args[at - 1], "-c");
            assert!(at < args.iter().position(|a| a == "fetch").unwrap());
        }

        let run = std::env::temp_dir().join(format!("wheel-mirror-{}", Uuid::new_v4()));
        let run_as = NodeUid::system(SystemUid::Fetch);
        let env = stage(run_as, &run, "example.invalid", Some("s3cret-fixture"))
            .await
            .unwrap();
        let token_file = run.join("token");
        assert_eq!(
            std::fs::read_to_string(&token_file).unwrap(),
            "s3cret-fixture"
        );
        assert!(env.contains(&(ENV_ASKPASS_FILE, token_file.display().to_string())));
        assert!(env.contains(&(ENV_ASKPASS_HOST, "example.invalid".into())));
        assert!(env.contains(&("GIT_TERMINAL_PROMPT", "0".into())));
        assert!(env.contains(&("GIT_CONFIG_NOSYSTEM", "1".into())));
        assert!(env.contains(&("GIT_CONFIG_GLOBAL", "/dev/null".into())));
        assert!(!env.iter().any(|(k, _)| k.starts_with("GIT_CONFIG_KEY")));
        let said = args.iter().chain(env.iter().map(|(_, v)| v));
        assert!(!said.into_iter().any(|s| s.contains("s3cret")));
        std::fs::remove_dir_all(&run).unwrap();
    }

    #[tokio::test]
    async fn an_anonymous_fetch_is_offered_no_token_and_no_helper() {
        let args = fetch_args(
            Path::new("/d/mirror/r"),
            &remote(),
            "2001:db8::1".parse().unwrap(),
        );
        let helper = args.iter().position(|a| a == "credential.helper=").unwrap();
        assert_eq!(args[helper - 1], "-c");
        assert!(helper < args.iter().position(|a| a == "fetch").unwrap());

        let run = std::env::temp_dir().join(format!("wheel-mirror-{}", Uuid::new_v4()));
        let run_as = NodeUid::system(SystemUid::Fetch);
        let env = stage(run_as, &run, "example.invalid", None).await.unwrap();
        assert!(!run.join("token").exists());
        assert!(!env
            .iter()
            .any(|(k, _)| k.contains("ASKPASS") || k.starts_with("GIT_CONFIG_KEY")));
        assert!(env.contains(&("GIT_TERMINAL_PROMPT", "0".into())));
        std::fs::remove_dir_all(&run).unwrap();
    }

    #[tokio::test]
    async fn a_fetch_childs_tmpdir_is_a_private_one_in_its_run_directory() {
        use std::os::unix::fs::PermissionsExt;
        let run = std::env::temp_dir().join(format!("wheel-mirror-{}", Uuid::new_v4()));
        let run_as = NodeUid::system(SystemUid::Fetch);
        let env = stage(run_as, &run, "example.invalid", None).await.unwrap();
        // A git alias run by the shell, so this is what git and its helpers really see.
        let ask = ["-c", r#"alias.tmp=!printf %s "$TMPDIR""#, "tmp"].map(String::from);
        let said = git(run_as, &run, &ask, &env).await.unwrap();
        let tmp = run.join("tmp");
        assert_eq!(said, tmp.display().to_string());
        let mode = std::fs::metadata(&tmp).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        std::fs::remove_dir_all(&run).unwrap();
    }

    #[tokio::test]
    async fn git_connects_to_the_pinned_address_and_the_token_does_not_outlive_the_fetch() {
        let root = std::env::temp_dir().join(format!("wheel-mirror-{}", Uuid::new_v4()));
        let (mirror, runs) = (root.join("mirror"), root.join("run"));
        for dir in [&mirror, &runs] {
            std::fs::create_dir_all(dir).unwrap();
        }
        // The name does not resolve, so only the pin can get git as far as connecting.
        let why = fetch_from(
            mirror_of(&mirror, &remote(), KEY),
            &runs,
            &remote(),
            "127.0.0.1".parse().unwrap(),
            Some("s3cret-fixture"),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(!why.contains("resolve host"), "{why}");
        assert!(!why.contains("s3cret-fixture"), "{why}");
        assert_eq!(std::fs::read_dir(&runs).unwrap().count(), 0);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
