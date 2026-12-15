use super::{CreateRoomReqBody, RoomPreset, Visibility};
use crate::core::MatrixError;

/// Validate before creating the room. Return whether the server should add Megolm.
pub(super) fn validate(
    body: &CreateRoomReqBody,
    allow_encryption: bool,
) -> Result<bool, MatrixError> {
    if body.visibility != Visibility::Private || body.preset == Some(RoomPreset::PublicChat) {
        return Err(MatrixError::invalid_param(
            "New rooms must be private and invite-only.",
        ));
    }
    let space = body
        .creation_content
        .as_ref()
        .map(|raw| raw.deserialize_as::<serde_json::Value>())
        .transpose()
        .map_err(|_| MatrixError::bad_json("Invalid creation content"))?
        .is_some_and(|v| v["type"] == "m.space");
    if !allow_encryption && !space {
        return Err(MatrixError::invalid_param(
            "Private chat rooms require encryption support.",
        ));
    }
    let mut encrypted = false;
    for raw in &body.initial_state {
        let event = raw
            .deserialize_as::<serde_json::Value>()
            .map_err(|_| MatrixError::bad_json("Invalid initial state"))?;
        let content = &event["content"];
        let valid = match event["type"].as_str() {
            Some("m.room.join_rules") => content["join_rule"] == "invite",
            Some("m.room.guest_access") => content["guest_access"] == "forbidden",
            Some("m.room.history_visibility") => matches!(
                content["history_visibility"].as_str(),
                Some("joined" | "invited" | "shared")
            ),
            Some("m.room.encryption") => {
                if !allow_encryption || encrypted || event.get("state_key").is_some_and(|k| k != "")
                {
                    return Err(MatrixError::invalid_param(
                        "Invalid initial encryption state.",
                    ));
                }
                encrypted = true;
                content["algorithm"] == "m.megolm.v1.aes-sha2"
            }
            _ => true,
        };
        if !valid {
            return Err(MatrixError::invalid_param(
                "Initial state conflicts with private room creation.",
            ));
        }
    }
    Ok(!space && !encrypted)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::validate;

    #[test]
    fn private_chat_defaults_and_conflicts() {
        let check = |v, allow| validate(&serde_json::from_value(v).unwrap(), allow);
        assert!(check(json!({}), true).unwrap());
        assert!(check(json!({}), false).is_err());
        assert!(!check(json!({"creation_content":{"type":"m.space"}}), true).unwrap());
        assert!(!check(json!({"initial_state":[{"type":"m.room.encryption","content":{"algorithm":"m.megolm.v1.aes-sha2"}}]}), true).unwrap());
        for body in [
            json!({"initial_state":[
                {"type":"m.room.encryption","content":{"algorithm":"m.megolm.v1.aes-sha2"}},
                {"type":"m.room.encryption","content":{"algorithm":"m.megolm.v1.aes-sha2"}}
            ]}),
            json!({"visibility":"public"}),
            json!({"preset":"public_chat"}),
            json!({"initial_state":[{"type":"m.room.join_rules","content":{"join_rule":"public"}}]}),
            json!({"initial_state":[{"type":"m.room.guest_access","content":{"guest_access":"can_join"}}]}),
            json!({"initial_state":[{"type":"m.room.history_visibility","content":{"history_visibility":"world_readable"}}]}),
            json!({"initial_state":[{"type":"m.room.encryption","state_key":"other","content":{"algorithm":"m.megolm.v1.aes-sha2"}}]}),
        ] {
            assert!(check(body, true).is_err());
        }
    }
}
