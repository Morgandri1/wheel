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
//! The version check covers the CLI bundled with the adapter; one named by
//! `CLAUDE_CODE_EXECUTABLE` is not checked.

use std::io::BufRead;
use std::path::{Path, PathBuf};

/// The adapter version whose record format was checked against the real thing.
///
/// Deliberately NOT derived from the pin: moving the pin must fail a test until
/// somebody has looked at the record again.
pub(super) const VERIFIED_ADAPTER: &str = "0.120.1";

/// The saved total to subtract from a resumed session's reports, or why there
/// is none. The error is a warning for the operator.
pub(super) fn baseline(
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
    let path = transcript(&projects, session_id)
        .ok_or_else(|| fail(format!("no transcript under {}", projects.display())))?;
    let in_path = |why: &str| fail(format!("{why} in {}", path.display()));
    let file = std::fs::File::open(&path).map_err(|e| in_path(&e.to_string()))?;

    let mut last = None;
    for line in std::io::BufReader::new(file).split(b'\n') {
        let line = line.map_err(|e| in_path(&e.to_string()))?;
        let line = String::from_utf8_lossy(&line);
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
    match last {
        Some(Some(total)) if total.is_finite() && total >= 0.0 => Ok(total),
        Some(_) => Err(in_path("the last saved-cost record is unreadable")),
        // Nothing was ever saved, as when every process was killed.
        None => Ok(0.0),
    }
}

/// The CLI files transcripts by working directory. Rather than reproduce its
/// naming, look in every project and take the newest.
fn transcript(projects: &Path, session_id: &str) -> Option<PathBuf> {
    let name = format!("{session_id}.jsonl");
    std::fs::read_dir(projects)
        .ok()?
        .filter_map(|entry| {
            let path = entry.ok()?.path().join(&name);
            let modified = path.metadata().ok()?.modified().ok()?;
            Some((modified, path))
        })
        .max()
        .map(|(_, path)| path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_dir(transcript: Option<&str>) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wheel-cost-{}", uuid::Uuid::new_v4()));
        let project = dir.join("projects/-work");
        std::fs::create_dir_all(&project).unwrap();
        if let Some(text) = transcript {
            std::fs::write(project.join("s1.jsonl"), text).unwrap();
        }
        dir
    }

    fn read(transcript: Option<&str>) -> Result<f64, String> {
        let dir = config_dir(transcript);
        let result = baseline(&dir, "s1", Some(VERIFIED_ADAPTER));
        std::fs::remove_dir_all(dir).unwrap();
        result
    }

    #[test]
    fn the_last_record_wins() {
        let text = concat!(
            "{\"type\":\"cost-state\",\"totalCostUSD\":0.5}\n",
            "{\"type\":\"user\",\"text\":\"cost-state\"}\n",
            "{\"type\":\"cost-state\",\"totalCostUSD\":1.25}\n",
            "{\"type\":\"user\",\"message\":{\"type\":\"cost-state\",\"totalCostUSD\":9}}\n",
        );
        assert_eq!(read(Some(text)), Ok(1.25));
    }

    #[test]
    fn a_transcript_with_no_record_had_spent_nothing() {
        assert_eq!(read(Some("{\"type\":\"user\"}\n")), Ok(0.0));
    }

    #[test]
    fn a_missing_transcript_or_malformed_record_is_an_explained_error() {
        for transcript in [
            None,
            Some("{\"type\":\"cost-state\",\"totalCo"),
            Some("{\"type\":\"cost-state\",\"total\":1.0}\n"),
            Some("{\"type\":\"cost-state\",\"totalCostUSD\":-1}\n"),
        ] {
            let warning = read(transcript).unwrap_err();
            assert!(warning.contains("s1"), "{warning}");
            assert!(warning.contains("projects"), "{warning}");
        }
    }

    #[test]
    fn another_adapter_version_is_not_trusted() {
        let dir = config_dir(Some("{\"type\":\"cost-state\",\"totalCostUSD\":1}\n"));
        for version in [None, Some("0.121.0")] {
            assert!(baseline(&dir, "s1", version).is_err());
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
