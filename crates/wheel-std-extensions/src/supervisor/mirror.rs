//! The git mirror's fetch, run as the fetch uid (finding 070, D1 and D4). Nodes borrow its
//! objects read-only, so nothing a node can write may decide what it runs or where it fetches from.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{bail, Context, Result};
use uuid::Uuid;
use wheel_kernel::as_node::{self, KillGuard};
use wheel_kernel::spawn::{NodeUid, SystemUid};

use super::{child_command, git_creds, workspace};

/// Root-owned in the image, so nothing can replace what git runs for a password.
const ASKPASS: &str = "/usr/local/libexec/wheel-git-askpass";
const ENV_ASKPASS_FILE: &str = "WHEEL_ASKPASS_FILE";
const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

/// On the command line, where no config file or environment variable can undo them.
const POLICY: [&str; 8] = [
    "-c",
    "protocol.allow=never",
    "-c",
    "protocol.https.allow=always",
    "-c",
    "credential.helper=",
    // Never pruned or repacked: a node's clone may be all that refers to an object.
    "-c",
    "gc.auto=0",
];

fn fetch_args(repo: &Path, url: &str) -> Vec<String> {
    let mut args: Vec<String> = POLICY.iter().map(|s| s.to_string()).collect();
    args.push("-C".into());
    args.push(repo.display().to_string());
    args.extend(
        [
            "fetch",
            "--no-write-fetch-head",
            "--end-of-options",
            url,
            "+refs/heads/*:refs/heads/*",
            "+refs/tags/*:refs/tags/*",
        ]
        .map(String::from),
    );
    args
}

/// Set over a cleared environment. `token_file` is a path; the token is only ever in the file.
fn fetch_env(home: &Path, token_file: Option<&Path>) -> Vec<(&'static str, String)> {
    let mut env = vec![
        ("GIT_CONFIG_NOSYSTEM", "1".to_string()),
        ("GIT_CONFIG_GLOBAL", "/dev/null".to_string()),
        ("GIT_TERMINAL_PROMPT", "0".to_string()),
        ("HOME", home.display().to_string()),
    ];
    if let Some(file) = token_file {
        env.push(("GIT_ASKPASS", ASKPASS.to_string()));
        env.push((ENV_ASKPASS_FILE, file.display().to_string()));
    }
    env
}

async fn git(run_as: NodeUid, cwd: &Path, args: &[String], env: &[(&str, String)]) -> Result<()> {
    let mut cmd = child_command("git", run_as, cwd);
    cmd.args(args)
        .envs(env.iter().map(|(k, v)| (*k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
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
    Ok(())
}

/// Bring the mirror of `url` up to date and return where it is. `url` comes from engine
/// configuration, never from a node. `mirror` and `fetch_run` are the host's directories for the
/// fetch uid; the run directory, token included, is removed however the fetch ends.
pub async fn fetch(
    mirror: &Path,
    fetch_run: &Path,
    url: &str,
    token: Option<&str>,
) -> Result<PathBuf> {
    if git_creds::strip_credentials(url).is_some() {
        bail!("the mirror's remote URL carries a credential; name it in a vault instead");
    }
    let run_as = NodeUid::system(SystemUid::Fetch);
    let repo = workspace::store_dir(mirror, url);
    let run = fetch_run.join(Uuid::new_v4().simple().to_string());
    let fetched = fetch_in(run_as, &repo, &run, url, token).await;
    if let Err(e) = as_node::remove_tree(run_as, &run).await {
        tracing::error!(run = %run.display(), error = %e, "could not remove a fetch's run directory");
    }
    fetched.map(|()| repo)
}

/// Make the run directory, put the token in a file there, and return git's environment.
async fn stage(
    run_as: NodeUid,
    run: &Path,
    token: Option<&str>,
) -> Result<Vec<(&'static str, String)>> {
    let home = run.join("home");
    as_node::mkdir(run_as, &home, 0o700)
        .await
        .context("creating the fetch's run directory")?;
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
    Ok(fetch_env(&home, token_file.as_deref()))
}

async fn fetch_in(
    run_as: NodeUid,
    repo: &Path,
    run: &Path,
    url: &str,
    token: Option<&str>,
) -> Result<()> {
    let env = stage(run_as, run, token).await?;
    // Readable by every node whatever the engine's umask, writable by the fetch uid alone. The
    // empty template leaves no hooks. Safe to repeat.
    let init = ["init", "--quiet", "--bare", "--shared=0644", "--template="]
        .map(String::from)
        .into_iter()
        .chain([repo.display().to_string()])
        .collect::<Vec<_>>();
    git(run_as, run, &init, &env).await?;
    git(run_as, run, &fetch_args(repo, url), &env).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_fetch_states_its_policy_on_the_command_line_and_carries_no_secret() {
        let args = fetch_args(Path::new("/d/mirror/r"), "https://example.invalid/r.git");
        for setting in [
            "protocol.allow=never",
            "protocol.https.allow=always",
            // Empty: no helper, so nothing caches the token.
            "credential.helper=",
        ] {
            let at = args.iter().position(|a| a == setting).unwrap();
            assert_eq!(args[at - 1], "-c");
            assert!(at < args.iter().position(|a| a == "fetch").unwrap());
        }

        let run = std::env::temp_dir().join(format!("wheel-mirror-{}", Uuid::new_v4()));
        let run_as = NodeUid::system(SystemUid::Fetch);
        let env = stage(run_as, &run, Some("s3cret-fixture")).await.unwrap();
        let token_file = run.join("token");
        assert_eq!(
            std::fs::read_to_string(&token_file).unwrap(),
            "s3cret-fixture"
        );
        assert!(env.contains(&(ENV_ASKPASS_FILE, token_file.display().to_string())));
        assert!(env.contains(&("GIT_TERMINAL_PROMPT", "0".into())));
        assert!(env.contains(&("GIT_CONFIG_NOSYSTEM", "1".into())));
        assert!(env.contains(&("GIT_CONFIG_GLOBAL", "/dev/null".into())));
        assert!(!env.iter().any(|(k, _)| k.starts_with("GIT_CONFIG_KEY")));
        let said = args.iter().chain(env.iter().map(|(_, v)| v));
        assert!(!said.into_iter().any(|s| s.contains("s3cret")));
        std::fs::remove_dir_all(&run).unwrap();
    }

    #[tokio::test]
    async fn a_remote_that_is_not_https_is_refused_and_the_token_does_not_outlive_the_fetch() {
        let root = std::env::temp_dir().join(format!("wheel-mirror-{}", Uuid::new_v4()));
        let (mirror, runs, origin) = (root.join("mirror"), root.join("run"), root.join("origin"));
        for dir in [&mirror, &runs, &origin] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let why = fetch(
            &mirror,
            &runs,
            origin.to_str().unwrap(),
            Some("s3cret-fixture"),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(why.contains("not allowed"), "{why}");
        assert!(!why.contains("s3cret-fixture"), "{why}");
        assert_eq!(std::fs::read_dir(&runs).unwrap().count(), 0);

        let with_token = "https://x:s3cret-fixture@example.invalid/r.git";
        assert!(fetch(&mirror, &runs, with_token, None).await.is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
