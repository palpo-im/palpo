use palpo_core::events::room::member::RoomMemberEventContent;
use palpo_core::events::room::name::RoomNameEventContent;
use palpo_core::events::{OriginalStateEvent, OriginalSyncStateEvent};
use palpo_core::serde::CanBeEmpty;
use serde_json::{Value, json};

fn state_event(event_type: &str, content: Value, unsigned: Value) -> Value {
    json!({
        "type": event_type,
        "content": content,
        "event_id": "$new:example.org",
        "origin_server_ts": 1,
        "room_id": "!room:example.org",
        "sender": "@alice:example.org",
        "state_key": "",
        "unsigned": unsigned,
    })
}

#[test]
fn generic_state_preserves_replaces_state_in_full_and_sync_events() {
    let event = state_event(
        "m.room.name",
        json!({"name": "New name"}),
        json!({"replaces_state": "$old:example.org"}),
    );
    let full: OriginalStateEvent<RoomNameEventContent> =
        serde_json::from_value(event.clone()).unwrap();
    assert_eq!(
        full.unsigned
            .replaces_state
            .as_deref()
            .map(|id| id.as_str()),
        Some("$old:example.org")
    );
    assert!(full.unsigned.prev_content.is_none());
    assert!(!full.unsigned.is_empty());

    let mut event = event;
    event.as_object_mut().unwrap().remove("room_id");
    let sync: OriginalSyncStateEvent<RoomNameEventContent> = serde_json::from_value(event).unwrap();
    assert_eq!(sync.unsigned.replaces_state, full.unsigned.replaces_state);
    assert!(!sync.unsigned.is_empty());
}

#[test]
fn membership_preserves_replaces_state_in_full_and_sync_events() {
    let mut event = state_event(
        "m.room.member",
        json!({"membership": "join"}),
        json!({"replaces_state": "$old:example.org"}),
    );
    event["state_key"] = json!("@alice:example.org");
    let full: OriginalStateEvent<RoomMemberEventContent> =
        serde_json::from_value(event.clone()).unwrap();
    assert_eq!(
        full.unsigned
            .replaces_state
            .as_deref()
            .map(|id| id.as_str()),
        Some("$old:example.org")
    );
    assert!(!full.unsigned.is_empty());

    event.as_object_mut().unwrap().remove("room_id");
    let sync: OriginalSyncStateEvent<RoomMemberEventContent> =
        serde_json::from_value(event).unwrap();
    assert_eq!(sync.unsigned.replaces_state, full.unsigned.replaces_state);
    assert!(!sync.unsigned.is_empty());
}

#[test]
fn knock_room_state_alone_is_not_empty() {
    let mut event = state_event(
        "m.room.member",
        json!({"membership": "knock"}),
        json!({"knock_room_state": [{
            "type": "m.room.name",
            "state_key": "",
            "sender": "@alice:example.org",
            "content": {"name": "Room name"},
        }]}),
    );
    event["state_key"] = json!("@alice:example.org");
    let full: OriginalStateEvent<RoomMemberEventContent> = serde_json::from_value(event).unwrap();
    assert_eq!(full.unsigned.knock_room_state.len(), 1);
    assert!(!full.unsigned.is_empty());
}

#[test]
fn empty_or_missing_unsigned_remains_empty() {
    for unsigned in [Some(json!({})), None] {
        let mut event = state_event("m.room.name", json!({"name": "Room"}), json!({}));
        if unsigned.is_none() {
            event.as_object_mut().unwrap().remove("unsigned");
        }
        let full: OriginalStateEvent<RoomNameEventContent> =
            serde_json::from_value(event.clone()).unwrap();
        assert!(full.unsigned.is_empty());
        assert!(full.unsigned.replaces_state.is_none());

        event["type"] = json!("m.room.member");
        event["state_key"] = json!("@alice:example.org");
        event["content"] = json!({"membership": "join"});
        let member: OriginalStateEvent<RoomMemberEventContent> =
            serde_json::from_value(event).unwrap();
        assert!(member.unsigned.is_empty());
        assert!(member.unsigned.replaces_state.is_none());
    }
}

#[cfg(feature = "unstable-msc4354")]
#[test]
fn sticky_duration_alone_is_not_empty() {
    let event = state_event(
        "m.room.name",
        json!({"name": "Room"}),
        json!({"msc4354_sticky_duration_ttl_ms": 1000}),
    );
    let full: OriginalStateEvent<RoomNameEventContent> = serde_json::from_value(event).unwrap();
    assert!(!full.unsigned.is_empty());
    assert_eq!(
        full.unsigned.sticky_duration_ttl_ms.unwrap().as_millis(),
        1000
    );
}

#[test]
fn timeline_membership_is_the_readers_and_survives_redaction() {
    use palpo_core::events::room::member::MembershipState;
    use palpo_core::events::{AnySyncTimelineEvent, AnyTimelineEvent};

    for (ty, content) in [
        ("m.room.name", json!({"name":"new"})),
        ("m.room.member", json!({"membership":"invite"})),
        ("m.room.message", json!({"msgtype":"m.text","body":"hi"})),
        ("m.room.redaction", json!({"redacts":"$old"})),
        ("com.example.custom", json!({})),
    ] {
        for redacted in [false, true] {
            let mut event = state_event(ty, content.clone(), json!({"membership":"join"}));
            if ty == "m.room.member" {
                event["state_key"] = json!("@target:example.org");
            } else if ty != "m.room.name" {
                event.as_object_mut().unwrap().remove("state_key");
            }
            if redacted {
                event["unsigned"]["redacted_because"] = json!({
                    "type": "m.room.redaction", "sender": "@mod:example.org", "content": {},
                    "origin_server_ts": 2, "event_id": "$redaction",
                });
            }
            let full: AnyTimelineEvent = serde_json::from_value(event.clone()).unwrap();
            assert_eq!(full.unsigned_membership(), Some(&MembershipState::Join));
            event.as_object_mut().unwrap().remove("room_id");
            let sync: AnySyncTimelineEvent = serde_json::from_value(event).unwrap();
            assert_eq!(sync.unsigned_membership(), full.unsigned_membership());
        }
    }
}

#[test]
fn state_events_keep_prev_sender_without_prev_content() {
    let unsigned = json!({"prev_sender":"@previous:example.org"});
    let event = state_event("m.room.name", json!({"name":"new"}), unsigned.clone());
    let full: OriginalStateEvent<RoomNameEventContent> = serde_json::from_value(event).unwrap();
    assert_eq!(
        full.unsigned.prev_sender.unwrap().as_str(),
        "@previous:example.org"
    );

    let mut event = state_event("m.room.member", json!({"membership":"join"}), unsigned);
    event["state_key"] = json!("@alice:example.org");
    let full: OriginalStateEvent<RoomMemberEventContent> =
        serde_json::from_value(event.clone()).unwrap();
    let sync: OriginalSyncStateEvent<RoomMemberEventContent> =
        serde_json::from_value(event).unwrap();
    assert_eq!(
        full.prev_sender().unwrap().as_str(),
        "@previous:example.org"
    );
    assert_eq!(sync.prev_sender(), full.prev_sender());
    assert!(!sync.unsigned.is_empty());
}
