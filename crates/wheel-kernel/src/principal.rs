// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The one validator for a Wheel principal string.
//!
//! Two layers need this and neither can depend on the other: the API's
//! `actor` module re-validates the `x-wheel-actor-id` header, and the message
//! store validates an `on_behalf_of` before persisting it. So the charset rule
//! lives here, in the kernel below both, rather than in either caller — a
//! single implementation that both agree on by construction.

/// Longest principal accepted, matching `wheel-api`'s `auth::principal::MAX_LEN`.
pub const MAX_LEN: usize = 200;

/// The allowlist the API enforces at its verification boundary, re-applied here.
///
/// Excludes whitespace and control characters (log forging, header splitting)
/// and `"`, `<`, `>`, `&`, `\` — the envelope writes this value into an
/// XML-ish attribute, and a character that cannot be represented cannot close
/// it (ADVERSARY 001, attack shape 5).
pub fn is_valid(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= MAX_LEN
        && raw.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '-' | '_' | '.' | ':' | '@' | '+' | '/' | '=' | '~')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reasonable_principal_is_accepted() {
        for ok in ["alice", "alice@example.com", "user:inference", "a-b_c.d"] {
            assert!(is_valid(ok), "{ok} must be valid");
        }
    }

    #[test]
    fn an_empty_or_overlong_principal_is_refused() {
        assert!(!is_valid(""));
        assert!(!is_valid(&"a".repeat(MAX_LEN + 1)));
        assert!(is_valid(&"a".repeat(MAX_LEN)));
    }

    /// The characters that could close the envelope's attribute, or forge a log
    /// line, are exactly the ones refused.
    #[test]
    fn characters_that_could_break_the_envelope_are_refused() {
        for bad in ["a\"b", "a<b", "a>b", "a&b", "a\\b", "a b", "a\nb", "a\tb"] {
            assert!(!is_valid(bad), "{bad:?} must be refused");
        }
    }
}
