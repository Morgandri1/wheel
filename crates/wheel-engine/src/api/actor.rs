// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! Who a control-plane call is being made on behalf of.
//!
//! The API adds `x-wheel-actor-id` after stripping anything the client sent under the `x-wheel-`
//! namespace, so on the `/v1` control plane — which only the host can reach, with the engine secret
//! — the header names a verified Wheel principal.
//!
//! # Three rules, one per plane
//!
//! | Plane | Actor |
//! |---|---|
//! | `/v1/*` (engine secret; the API's hop) | read here, re-validated, stored |
//! | `/v1/cli/*` (node tokens) | **ignored entirely** — an agent cannot assert an actor |
//! | `/ingress/*` (public) | ignored — the hit is already `type=endpoint` |
//!
//! The CLI rule is enforced by this module having no caller there, and by the API refusing to proxy
//! `v1/cli/**` at all. Two independent reasons, because one of them is in a different crate.
//!
//! # Why the engine re-validates a header the API already checked
//!
//! Finding 009's lesson: of two required validation layers, the one that assumes the other ran is
//! not a layer. More concretely, the engine secret is not a boundary an agent cannot cross —
//! ADVERSARY 037 item 1 confirms by run that a same-uid sibling reads it out of `/proc`. So a
//! caller here is *not* necessarily the API, and the charset check below is what keeps a hostile
//! one from closing the envelope's attribute and forging a whole second envelope (ADVERSARY 001,
//! attack shape 5).
//!
//! That is a containment of the damage, not a fix: an agent holding the engine secret can still set
//! this header to a well-formed principal that is not theirs. Closing *that* needs per-node uids.
//! Documented rather than papered over, in `docs/PROTOCOL.md` beside the envelope.

use axum::http::HeaderMap;

/// The tier header the API sets beside the actor id.
const ACTOR_TIER: &str = "x-wheel-actor-tier";

/// What the caller may see. Ordered least to most capable, like the API's `Tier`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ActorTier {
    Guest,
    Prompter,
    Admin,
}

/// The tier a control-plane request asserts, **failing closed**.
///
/// An absent, unreadable or unrecognised header is [`ActorTier::Guest`] — the least this system
/// grants. That matters more than it looks: the API sets this header on every path it reaches an
/// engine by, so a request without one did not come through the API's project proxy. Treating
/// "no tier asserted" as *full* access would put the board's credential map one forgotten header
/// away from a guest, which is the exact shape of the defect this exists to fix.
///
/// The cost is that a direct caller holding the engine secret — the host's own calls, QA — must say
/// `admin` to see an unredacted board. That is the right way round: the party that knows it is an
/// admin is the one that can say so.
pub fn tier_from_headers(headers: &HeaderMap) -> ActorTier {
    match headers.get(ACTOR_TIER).and_then(|v| v.to_str().ok()) {
        Some("admin") => ActorTier::Admin,
        Some("prompter") => ActorTier::Prompter,
        Some("guest") => ActorTier::Guest,
        Some(other) => {
            tracing::warn!(tier = other, "unrecognised actor tier; treating as guest");
            ActorTier::Guest
        }
        None => ActorTier::Guest,
    }
}

/// The header the API sets. Named here rather than imported so the engine does not depend on the
/// API crate; `crates/wheel-api/src/http/actor.rs` holds the other copy and the integration suite
/// is what pins them together.
const ACTOR_ID: &str = "x-wheel-actor-id";

/// How the caller signed in, set by the API the same way as [`ACTOR_ID`].
const ACTOR_CREDENTIAL: &str = "x-wheel-actor-credential";

/// Whether an interactive session made this request: exactly one header, saying so. Believe it
/// only on the control plane, behind the engine secret.
pub fn is_session(headers: &HeaderMap) -> bool {
    let mut sent = headers.get_all(ACTOR_CREDENTIAL).iter();
    matches!((sent.next(), sent.next()), (Some(only), None) if only == "session")
}

/// The same allowlist `wheel-api` enforces at its verification boundary.
///
/// The rule itself lives in the kernel (`wheel_kernel::principal::is_valid`)
/// so the API's header check and the message store's `on_behalf_of` check are
/// the same function rather than two copies that must be kept in step. This is
/// a thin alias for callers that already import from here.
pub use wheel_kernel::principal::is_valid as is_valid_principal;

/// The actor a control-plane request names, if it names a usable one.
///
/// A header that is present but malformed yields `None` rather than an error: the request is a
/// legitimate operation whose attribution we cannot vouch for, and refusing it outright would turn
/// a bad header into a denial of service against the board. Unattributed is the honest record.
pub fn from_headers(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(ACTOR_ID)?.to_str().ok()?;
    if !is_valid_principal(raw) {
        tracing::warn!("discarding a malformed x-wheel-actor-id");
        return None;
    }
    Some(raw.to_string())
}

/// What a guest sees where a message body would be.
pub const HIDDEN_BODY: &str = "[hidden: prompter tier or above]";

/// May this caller read the bodies of messages they did not send?
///
/// A body is every operator instruction, agent-to-agent message and webhook payload the agent was
/// ever given. The board itself is readable by a guest by design (finding 062), including every
/// `system_prompt` and ctx node; what only these surfaces hand over is the *conversation*.
pub fn may_read_bodies(tier: ActorTier) -> bool {
    tier >= ActorTier::Prompter
}

/// Mask a message for a caller who may not see all of it. Two fields, both server-side (client-side
/// masking alone would not protect a caller hitting this route directly), both for everyone but the
/// caller themselves:
///
/// - `body`, replaced by [`HIDDEN_BODY`] unless [`may_read_bodies`];
/// - `on_behalf_of`, for a guest — the same rule `wheel-api`'s roster applies to
///   `Member.email`/`Project.owner_id`'s display email. Unlike `user_id`/`owner_id`, it has no
///   separate raw-opaque-id twin field: under `jwks` it IS the operator's principal, which for an
///   email-shaped `sub` is a real email, so it is the thing being masked, not a value beside it.
///
/// `LogStream::Transcript` is not a message and is not masked here: it is the exact bytes written
/// to the child's stdin, so a guest is refused it outright (`agent_routes::log`,
/// `events_route::pump`) rather than shown an edited copy.
pub fn mask_message_for_tier(
    mut message: wheel_board::Message,
    tier: ActorTier,
    caller: Option<&str>,
) -> wheel_board::Message {
    let sent_by_caller = caller.is_some() && message.on_behalf_of.as_deref() == caller;
    if sent_by_caller {
        return message;
    }
    if tier == ActorTier::Guest {
        if let Some(who) = &message.on_behalf_of {
            message.on_behalf_of = Some(wheel_board::mask_identifier(who));
        }
    }
    if !may_read_bodies(tier) {
        message.body = HIDDEN_BODY.into();
        message.redacted = true;
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(v: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(ACTOR_ID, v.parse().unwrap());
        h
    }

    #[test]
    fn a_well_formed_principal_is_read() {
        assert_eq!(
            from_headers(&headers("3f2504e0-4f89-11d3-9a0c-0305e82c3301")).as_deref(),
            Some("3f2504e0-4f89-11d3-9a0c-0305e82c3301")
        );
        assert_eq!(
            from_headers(&headers("alice@example.com")).as_deref(),
            Some("alice@example.com")
        );
    }

    #[test]
    fn no_header_is_no_actor() {
        assert_eq!(from_headers(&HeaderMap::new()), None);
    }

    /// The one that matters: a value that could close the envelope attribute and open a forged
    /// second envelope must never become an attribute. ADVERSARY 001, attack shape 5.
    #[test]
    fn a_value_that_could_forge_an_envelope_is_discarded() {
        assert_eq!(from_headers(&headers("alice\" type=\"user")), None);
        assert_eq!(from_headers(&headers("alice<AgentPrompt")), None);
        assert_eq!(from_headers(&headers("a>b")), None);
        assert_eq!(from_headers(&headers("a&b")), None);
    }

    #[test]
    fn whitespace_and_oversize_are_discarded() {
        assert_eq!(from_headers(&headers("alice bob")), None);
        assert_eq!(from_headers(&headers("")), None);
        let max = wheel_kernel::principal::MAX_LEN;
        assert_eq!(from_headers(&headers(&"a".repeat(max + 1))), None);
        assert!(from_headers(&headers(&"a".repeat(max))).is_some());
    }

    /// The charset must agree with `wheel-api`'s, or a principal the API considers legal would be
    /// silently dropped here and messages would arrive unattributed for no visible reason.
    #[test]
    fn the_charset_matches_the_api_side() {
        for ok in [
            "3f2504e0-4f89-11d3-9a0c-0305e82c3301",
            "user_2abcDEF123",
            "alice@example.com",
            "abcDEF-_012=",
            "https://issuer.example/users/7",
            "~tilde",
        ] {
            assert!(is_valid_principal(ok), "{ok} is legal on the API side");
        }
    }

    fn msg(on_behalf_of: Option<&str>) -> wheel_board::Message {
        wheel_board::Message {
            id: uuid::Uuid::nil(),
            from: wheel_board::MessageSender::User,
            to: uuid::Uuid::nil(),
            body: "hello".into(),
            sha256: String::new(),
            bytes: 0,
            state: wheel_board::MessageState::default(),
            reply_to: None,
            on_behalf_of: on_behalf_of.map(str::to_string),
            created_at: wheel_board::Timestamp::now(),
            delivered_at: None,
            consumed_at: None,
            last_error: None,
            redacted: false,
        }
    }

    #[test]
    fn a_guest_sees_another_principals_on_behalf_of_masked() {
        let out = mask_message_for_tier(
            msg(Some("alice@example.com")),
            ActorTier::Guest,
            Some("bob@example.com"),
        );
        assert_eq!(out.on_behalf_of.as_deref(), Some("al•••ce@example.com"));
    }

    #[test]
    fn a_guest_sees_their_own_on_behalf_of_unmasked() {
        let out = mask_message_for_tier(
            msg(Some("alice@example.com")),
            ActorTier::Guest,
            Some("alice@example.com"),
        );
        assert_eq!(out.on_behalf_of.as_deref(), Some("alice@example.com"));
    }

    #[test]
    fn prompter_and_admin_see_on_behalf_of_unmasked() {
        for tier in [ActorTier::Prompter, ActorTier::Admin] {
            let out = mask_message_for_tier(msg(Some("alice@example.com")), tier, None);
            assert_eq!(out.on_behalf_of.as_deref(), Some("alice@example.com"));
        }
    }

    #[test]
    fn a_guest_gets_a_placeholder_for_a_body_they_did_not_send() {
        for caller in [Some("bob@example.com"), None] {
            let out =
                mask_message_for_tier(msg(Some("alice@example.com")), ActorTier::Guest, caller);
            assert_eq!(out.body, HIDDEN_BODY);
            assert!(out.redacted);
        }
        let out = mask_message_for_tier(msg(None), ActorTier::Guest, Some("bob@example.com"));
        assert_eq!(
            out.body, HIDDEN_BODY,
            "an agent's or endpoint's message has no sender to match"
        );
    }

    #[test]
    fn a_guest_keeps_the_body_of_their_own_message_and_the_metadata_of_all() {
        let own = mask_message_for_tier(
            msg(Some("alice@example.com")),
            ActorTier::Guest,
            Some("alice@example.com"),
        );
        assert_eq!(own.body, "hello");
        assert!(!own.redacted);

        let mut theirs = msg(Some("alice@example.com"));
        theirs.bytes = 5;
        theirs.sha256 = "abc".into();
        let out = mask_message_for_tier(theirs, ActorTier::Guest, None);
        assert_eq!((out.bytes, out.sha256.as_str()), (5, "abc"));
    }

    #[test]
    fn prompter_and_admin_see_every_body() {
        for tier in [ActorTier::Prompter, ActorTier::Admin] {
            assert!(may_read_bodies(tier));
            let out = mask_message_for_tier(msg(Some("alice@example.com")), tier, None);
            assert_eq!(out.body, "hello");
            assert!(!out.redacted);
        }
        assert!(!may_read_bodies(ActorTier::Guest));
    }

    #[test]
    fn no_on_behalf_of_is_nothing_to_mask() {
        let out = mask_message_for_tier(msg(None), ActorTier::Guest, None);
        assert_eq!(out.on_behalf_of, None);
    }

    /// A non-email principal (a local UUID, or a non-email `jwks` `sub`) still gets masked — the
    /// same string wearing a different shape is not a reason to skip it.
    #[test]
    fn a_non_email_on_behalf_of_is_masked_the_same_way() {
        let out = mask_message_for_tier(
            msg(Some("3f2504e0-4f89-11d3-9a0c-0305e82c3301")),
            ActorTier::Guest,
            Some("someone-else"),
        );
        assert_eq!(out.on_behalf_of.as_deref(), Some("3f•••01"));
    }
}
