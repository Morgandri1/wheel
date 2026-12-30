// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! What a resumed Claude session had already spent before this process.
//!
//! The supervisor counts spend per process: each new child starts from zero.
//! Claude Code does not. On a clean exit it saves the session's running total
//! in the transcript as a `cost-state` record, and a later `session/load`
//! reports that total PLUS the new turns. A force-killed process saves nothing.
//! So the figure to subtract is whatever the last record says, which only the
//! transcript knows.
//!
//! ## Accepted residual
//!
//! The record is an internal format of the CLI, not a protocol. If it cannot be
//! trusted (another adapter version, no transcript, an unreadable record) the
//! baseline is zero and a warning is logged. A transcript with no record is the
//! ordinary force-killed case: zero, and no warning. A resume is never blocked.
//! The worst case is the saved total being counted again, silently if the CLI
//! renames the record.
//! The transcript belongs to the node, so it is read through `as_node` and
//! is only as honest as the agent that owns it: what comes back touches that
//! node's own spend and nothing else.
//!
//! The version check covers the CLI bundled with the adapter; one named by
//! `CLAUDE_CODE_EXECUTABLE` is not checked.

use std::path::Path;
use wheel_kernel::as_node;
use wheel_kernel::spawn::NodeUid;

/// The adapter version whose record format was checked against the real thing.
///
/// Deliberately NOT derived from the pin: moving the pin must fail a test until
/// somebody has looked at the record again.
pub(super) const VERIFIED_ADAPTER: &str = "0.120.1";

/// Where the record is looked for first: a clean exit writes it last.
const TAIL_BYTES: u64 = 256 * 1024;

/// The saved total to subtract from a resumed session's reports, or why there
/// is none. The error is a warning for the operator.
pub(super) async fn baseline(
    run_as: NodeUid,
    config_dir: &Path,
    session_id: &str,
    adapter_version: Option<&str>,
) -> Result<f64, String> {
    let fail = |why: String| format!("cannot tell what session {session_id} had spent: {why}");
    if adapter_version != Some(VERIFIED_ADAPTER) {
        return Err(fail(format!(
            "claude-agent-acp reports version {}, and the saved-cost format is only verified for {VERIFIED_ADAPTER}",
            adapter_version.unwrap_or("unknown")
        )));
    }
    // The id becomes a file name, so it may not walk anywhere.
    if !session_id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(fail("the session id is not a file name".into()));
    }
    let projects = config_dir.join("projects");
    // The CLI files transcripts by working directory. Rather than reproduce
    // its naming, look in every project and take the newest.
    let name = format!("{session_id}.jsonl");
    let path = as_node::find(run_as, &projects, &name, 2)
        .await
        .map_err(|e| fail(format!("{e} under {}", projects.display())))?
        .into_iter()
        .max_by_key(|found| found.modified)
        .ok_or_else(|| fail(format!("no transcript under {}", projects.display())))?
        .path;
    let in_path = |why: &str| fail(format!("{why} in {}", path.display()));

    let tail = as_node::tail(run_as, &path, TAIL_BYTES)
        .await
        .map_err(|e| in_path(&e.to_string()))?;
    let last = match last_record(&tail) {
        Some(record) => Some(record),
        // Older than the window, or never written.
        None => last_record(
            &as_node::read(run_as, &path, as_node::MAX_BYTES)
                .await
                .map_err(|e| in_path(&e.to_string()))?,
        ),
    };
    match last {
        Some(Some(total)) if total.is_finite() && total >= 0.0 => Ok(total),
        Some(_) => Err(in_path("the last saved-cost record is unreadable")),
        // Nothing was ever saved, as when every process was killed.
        None => Ok(0.0),
    }
}

/// The last saved-cost record in `lines`; `Some(None)` if it cannot be read.
/// A final line with no newline is still being written, and is left alone.
fn last_record(lines: &[u8]) -> Option<Option<f64>> {
    let written = lines.iter().rposition(|b| *b == b'\n').unwrap_or(0);
    let mut last = None;
    for line in lines[..written].split(|b| *b == b'\n') {
        let line = String::from_utf8_lossy(line);
        if !line.contains("\"cost-state\"") {
            continue;
        }
        match serde_json::from_str::<serde_json::Value>(&line) {
            // Only the record itself; a message may quote its name.
            Ok(record) if record["type"] == "cost-state" => {
                last = Some(record["totalCostUSD"].as_f64());
            }
            Ok(_) => {}
            Err(_) => last = Some(None),
        }
    }
    last
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn config_dir(transcript: Option<&str>) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wheel-cost-{}", uuid::Uuid::new_v4()));
        let project = dir.join("projects/-work");
        std::fs::create_dir_all(&project).unwrap();
        if let Some(text) = transcript {
            std::fs::write(project.join("s1.jsonl"), text).unwrap();
        }
        dir
    }

    fn own_uid() -> NodeUid {
        NodeUid::for_slot(0).unwrap()
    }

    async fn read(transcript: Option<&str>) -> Result<f64, String> {
        let dir = config_dir(transcript);
        let result = baseline(own_uid(), &dir, "s1", Some(VERIFIED_ADAPTER)).await;
        std::fs::remove_dir_all(dir).unwrap();
        result
    }

    #[tokio::test]
    async fn the_last_record_wins() {
        let text = concat!(
            "{\"type\":\"cost-state\",\"totalCostUSD\":0.5}\n",
            "{\"type\":\"user\",\"text\":\"cost-state\"}\n",
            "{\"type\":\"cost-state\",\"totalCostUSD\":1.25}\n",
            "{\"type\":\"user\",\"message\":{\"type\":\"cost-state\",\"totalCostUSD\":9}}\n",
        );
        assert_eq!(read(Some(text)).await, Ok(1.25));
    }

    #[tokio::test]
    async fn a_transcript_with_no_record_had_spent_nothing() {
        assert_eq!(read(Some("{\"type\":\"user\"}\n")).await, Ok(0.0));
    }

    #[tokio::test]
    async fn a_missing_transcript_or_malformed_record_is_an_explained_error() {
        for transcript in [
            None,
            Some("{\"type\":\"cost-state\",\"totalCo\n"),
            Some("{\"type\":\"cost-state\",\"total\":1.0}\n"),
            Some("{\"type\":\"cost-state\",\"totalCostUSD\":-1}\n"),
        ] {
            let warning = read(transcript).await.unwrap_err();
            assert!(warning.contains("s1"), "{warning}");
            assert!(warning.contains("projects"), "{warning}");
        }
    }

    #[tokio::test]
    async fn a_half_written_last_line_is_skipped() {
        let record = "{\"type\":\"cost-state\",\"totalCostUSD\":2}\n";
        for half in [
            "{\"type\":\"cost-state\",\"totalCo",
            "{\"type\":\"cost-state\",\"totalCostUSD\":9}",
        ] {
            assert_eq!(read(Some(&format!("{record}{half}"))).await, Ok(2.0));
            assert_eq!(read(Some(half)).await, Ok(0.0));
        }
    }

    #[tokio::test]
    async fn a_record_far_from_the_end_is_still_found() {
        let filler = "{\"type\":\"user\"}\n".repeat(TAIL_BYTES as usize / 16 + 1);
        let text = format!("{{\"type\":\"cost-state\",\"totalCostUSD\":2}}\n{filler}");
        assert!(text.len() as u64 > TAIL_BYTES);
        assert_eq!(read(Some(&text)).await, Ok(2.0));
    }

    #[tokio::test]
    async fn another_adapter_version_is_not_trusted() {
        let dir = config_dir(Some("{\"type\":\"cost-state\",\"totalCostUSD\":1}\n"));
        for version in [None, Some("0.121.0")] {
            assert!(baseline(own_uid(), &dir, "s1", version).await.is_err());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Moving the pin means checking the `cost-state` record again.
    #[test]
    fn the_pinned_adapter_is_the_verified_one() {
        let package = super::super::super::AcpAdapter::Claude.package();
        assert!(
            package.ends_with(&format!("@{VERIFIED_ADAPTER}")),
            "{package}"
        );
    }
}
