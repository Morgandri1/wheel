// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The uid split's boot self-probe (finding 070 S0), reported on `/host/v1/healthz`.
//!
//! At boot the host runs `wheel-host probe-uid-split` once, as a child, and keeps what it printed.
//! Report-only: the probe uses a uid block no project can be given and touches no project, and its
//! result changes nothing the host does. It answers, on the deployed platform and without anyone
//! running a command by hand, whether seccomp, ambient caps, a root-made user namespace and a
//! private mount are available.

use std::sync::{OnceLock, RwLock};
use std::time::Duration;

use serde_json::{json, Value};

use super::config::Backend;

const TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, PartialEq)]
enum Report {
    NotRun(&'static str),
    Running,
    Done { passed: bool, lines: Vec<Value> },
}

fn slot() -> &'static RwLock<Report> {
    static REPORT: OnceLock<RwLock<Report>> = OnceLock::new();
    REPORT.get_or_init(|| RwLock::new(Report::NotRun("not started")))
}

fn set(report: Report) {
    *slot().write().unwrap_or_else(|e| e.into_inner()) = report;
}

/// The `uid_split_probe` member of healthz.
pub fn to_json() -> Value {
    render(&slot().read().unwrap_or_else(|e| e.into_inner()))
}

fn render(report: &Report) -> Value {
    match report {
        Report::NotRun(why) => json!({ "state": "not_run", "reason": why }),
        Report::Running => json!({ "state": "running" }),
        Report::Done { passed, lines } => {
            json!({ "state": "done", "passed": passed, "checks": lines })
        }
    }
}

/// Why this host does not probe, or `None` when it should.
fn skip_reason(backend: Backend, euid: u32) -> Option<&'static str> {
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("the uid split needs linux x86_64")
    } else if backend != Backend::Process {
        Some("only the process backend drops to a uid block")
    } else if euid != 0 {
        Some("the host is not root")
    } else {
        None
    }
}

/// One printed probe line as `{verdict, check, detail}`; anything else is dropped.
fn parse(text: &str) -> Option<Value> {
    let (verdict, rest) = text.split_once(' ')?;
    let verdict = match verdict {
        "PASS" => "pass",
        "FAIL" => "fail",
        "INFO" => "info",
        _ => return None,
    };
    let (check, detail) = rest.split_once(": ")?;
    Some(json!({ "verdict": verdict, "check": check, "detail": detail }))
}

fn finish(stdout: &str, exited: Result<bool, String>) -> Report {
    let mut lines: Vec<Value> = stdout.lines().filter_map(parse).collect();
    if let Err(e) = &exited {
        lines.push(json!({ "verdict": "fail", "check": "probe", "detail": e }));
    }
    let any_fail = lines.iter().any(|l| l["verdict"] == "fail");
    // The child's exit status is the probe's own verdict; a clean exit with nothing printed is not
    // a pass.
    let passed = exited == Ok(true) && !any_fail && !lines.is_empty();
    Report::Done { passed, lines }
}

/// Plan G1, option 3 (PM): shipped as a named residual until a per-project user namespace closes
/// it in a later range. Stated on healthz and in the host log, never silent.
pub const G1_RESIDUAL: &str = "G1 (medium, accepted): a compromised engine can join any group, \
including other projects' agent and shared-workspace groups and system groups, and reach their \
group-permitted files; containment against that rests on the engine not being compromised";

/// Adversary M3: until a per-project cgroup `pids.max` exists (the probe's cgroup line says
/// whether it can), the process cap is the kernel's per-uid one.
pub const NPROC_RESIDUAL: &str = "M3 (low, named): RLIMIT_NPROC counts per uid, so a project's \
process cap is per node slot and engine, not per project; no cgroup pids.max yet";

/// Plan "L1 scope": the docker engine listens on TCP inside its container, where a unix socket
/// would need a host-mounted directory.
pub const DOCKER_TCP_RESIDUAL: &str = "L1 (low, named; docker backend only): the engine listens on tcp://0.0.0.0:7000 in its container, so node children in that container and other projects' containers on the same docker network can reach it; every route needs the engine bearer, which is only in the engine's environment. Local development only; production uses the process backend's unix socket";

/// The residuals this host runs with, for healthz. Only the process backend splits uids, so only
/// it carries G1; only the docker backend listens on TCP.
pub fn residuals(backend: Backend) -> Value {
    match backend {
        Backend::Process => {
            serde_json::json!([
                { "id": "G1", "severity": "medium", "detail": G1_RESIDUAL },
                { "id": "M3", "severity": "low", "detail": NPROC_RESIDUAL },
            ])
        }
        Backend::Docker => {
            serde_json::json!([{ "id": "L1", "severity": "low", "detail": DOCKER_TCP_RESIDUAL }])
        }
        _ => serde_json::json!([]),
    }
}

/// Starts the probe in the background. Returns at once; healthz shows `running` until it ends.
pub fn spawn(backend: Backend) {
    if backend == Backend::Process {
        tracing::warn!(
            residual = G1_RESIDUAL,
            "uid split runs with a named residual"
        );
    }
    if backend == Backend::Docker {
        tracing::warn!(
            residual = DOCKER_TCP_RESIDUAL,
            "docker engines listen on tcp in their containers"
        );
    }
    // SAFETY: no arguments, cannot fail.
    let euid = unsafe { libc::geteuid() };
    if let Some(why) = skip_reason(backend, euid) {
        set(Report::NotRun(why));
        return;
    }
    set(Report::Running);
    tokio::spawn(async {
        let report = run().await;
        log(&report);
        set(report);
    });
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn run() -> Report {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => return finish("", Err(format!("own path: {e}"))),
    };
    let child = tokio::process::Command::new(exe)
        .arg(super::uid_probe::SUBCOMMAND)
        .env_clear()
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(TIMEOUT, child).await {
        Ok(Ok(out)) => finish(
            &String::from_utf8_lossy(&out.stdout),
            Ok(out.status.success()),
        ),
        Ok(Err(e)) => finish("", Err(format!("launch: {e}"))),
        Err(_) => finish("", Err(format!("no answer within {}s", TIMEOUT.as_secs()))),
    }
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
async fn run() -> Report {
    Report::NotRun("the uid split needs linux x86_64")
}

fn log(report: &Report) {
    match report {
        Report::Done { passed: true, .. } => {
            tracing::info!(probe = %render(report), "uid split self-probe passed")
        }
        _ => tracing::error!(probe = %render(report), "uid split self-probe did not pass"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_splitting_backend_states_the_g1_residual() {
        let process = residuals(Backend::Process);
        assert_eq!(process[0]["id"], "G1");
        assert!(process[0]["detail"]
            .as_str()
            .unwrap()
            .contains("other projects' agent"));
        let docker = residuals(Backend::Docker);
        assert_eq!(docker[0]["id"], "L1");
        assert!(docker[0]["detail"]
            .as_str()
            .unwrap()
            .contains("0.0.0.0:7000"));
        assert_eq!(residuals(Backend::External), serde_json::json!([]));
    }

    #[test]
    fn only_a_root_process_backend_host_probes() {
        let probes = cfg!(all(target_os = "linux", target_arch = "x86_64"));
        assert_eq!(skip_reason(Backend::Process, 0).is_none(), probes);
        assert!(skip_reason(Backend::Process, 1000).is_some());
        assert!(skip_reason(Backend::Docker, 0).is_some());
        assert!(skip_reason(Backend::External, 0).is_some());
    }

    #[test]
    fn a_report_passes_only_on_a_clean_exit_with_no_failed_line() {
        let out = "PASS root: euid 0\nINFO kernel: 6.18\nnoise\n";
        assert_eq!(
            finish(out, Ok(true)),
            Report::Done {
                passed: true,
                lines: vec![
                    json!({"verdict": "pass", "check": "root", "detail": "euid 0"}),
                    json!({"verdict": "info", "check": "kernel", "detail": "6.18"}),
                ],
            }
        );
        let failed = |r: Report| matches!(r, Report::Done { passed: false, .. });
        assert!(failed(finish(
            "PASS a: b\nFAIL setuid(0): succeeded\n",
            Ok(true)
        )));
        assert!(failed(finish(out, Ok(false))));
        assert!(failed(finish("", Ok(true))));
        let timed_out = finish("", Err("no answer within 60s".into()));
        assert_eq!(
            timed_out,
            Report::Done {
                passed: false,
                lines: vec![
                    json!({"verdict": "fail", "check": "probe", "detail": "no answer within 60s"})
                ],
            }
        );
    }

    #[test]
    fn healthz_shape_names_each_state() {
        set(Report::NotRun("the host is not root"));
        assert_eq!(
            to_json(),
            json!({"state": "not_run", "reason": "the host is not root"})
        );
        set(Report::Running);
        assert_eq!(to_json(), json!({"state": "running"}));
        set(finish("PASS root: euid 0\n", Ok(true)));
        assert_eq!(
            to_json(),
            json!({"state": "done", "passed": true, "checks": [
                {"verdict": "pass", "check": "root", "detail": "euid 0"}
            ]})
        );
    }
}
