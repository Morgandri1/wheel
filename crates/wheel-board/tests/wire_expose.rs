// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! The per-wire `expose` opt-in: where it is legal and how it is written.

use uuid::Uuid;
use wheel_board::{check_expose, NodeType, Wire, WireError, WireType};

#[test]
fn expose_is_legal_only_on_an_agent_or_script_read_wire_to_a_vault() {
    let mut legal = 0;
    for from in NodeType::ALL {
        for to in NodeType::ALL {
            for ty in WireType::ALL {
                assert_eq!(check_expose(from, to, ty, false), Ok(()));
                let allowed = matches!(from, NodeType::Agent | NodeType::Script)
                    && to == NodeType::Vault
                    && ty == WireType::Read;
                match check_expose(from, to, ty, true) {
                    Ok(()) => {
                        assert!(allowed, "{from} -> {to} ({ty})");
                        legal += 1;
                    }
                    Err(e) => {
                        assert!(!allowed, "{from} -> {to} ({ty}): {e}");
                        assert!(matches!(e, WireError::NotExposable { .. }));
                    }
                }
            }
        }
    }
    assert_eq!(legal, 2);
}

#[test]
fn a_refusal_names_the_wire() {
    let error = check_expose(NodeType::Tool, NodeType::Vault, WireType::Read, true).unwrap_err();
    assert_eq!(
        error.to_string(),
        "only a read wire from an agent or a script to a vault may be exposed, not a tool \
         node's read wire to a vault node"
    );
}

/// An unexposed wire is written as it was before the field existed, so stored boards and
/// board files round-trip unchanged.
#[test]
fn an_unexposed_wire_is_written_without_the_field() {
    let to = Uuid::from_u128(1);
    let old = serde_json::json!({ "to": to, "type": "read" });

    let wire: Wire = serde_json::from_value(old.clone()).unwrap();
    assert!(!wire.expose);
    assert_eq!(wire, Wire::new(to, WireType::Read));
    assert_eq!(serde_json::to_value(&wire).unwrap(), old);

    let exposed = serde_json::json!({ "to": to, "type": "read", "expose": true });
    let wire: Wire = serde_json::from_value(exposed.clone()).unwrap();
    assert!(wire.expose);
    assert_eq!(serde_json::to_value(&wire).unwrap(), exposed);
}
