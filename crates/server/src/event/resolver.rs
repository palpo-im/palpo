use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use diesel::prelude::*;
use horme::RunQueryDsl;
use indexmap::IndexMap;

use crate::core::events::{StateEventType, TimelineEventType};
use crate::core::identifiers::*;
use crate::core::room_version_rules::{RoomVersionRules, StateResolutionV2Rules};
use crate::core::state::{Event, StateError, StateMap, resolve};
use crate::data::connect;
use crate::data::schema::*;
use crate::event::PduEvent;
use crate::room::state::{CompressedState, DbRoomStateField};
use crate::room::{state, timeline};
use crate::utils::SeqnumQueueGuard;
use crate::{AppError, AppResult, room};

pub async fn resolve_state(
    room_id: &RoomId,
    room_version_id: &RoomVersionId,
    incoming_state: IndexMap<i64, OwnedEventId>,
) -> AppResult<(Arc<CompressedState>, Vec<SeqnumQueueGuard>)> {
    debug!("loading current room state ids");
    let current = match crate::data::room::get_room_frame_id(room_id, None).await? {
        Some(frame) => state::get_full_state_ids(frame).await?,
        None => IndexMap::new(),
    };
    resolve_with_current(room_id, room_version_id, current, incoming_state).await
}

/// Resolve against the same frame the caller inspected under the append lock.
pub(crate) async fn resolve_with_current(
    room_id: &RoomId,
    room_version_id: &RoomVersionId,
    current_state_ids: IndexMap<i64, OwnedEventId>,
    incoming_state: IndexMap<i64, OwnedEventId>,
) -> AppResult<(Arc<CompressedState>, Vec<SeqnumQueueGuard>)> {
    debug!("loading fork states");
    let fork_states = [current_state_ids, incoming_state];

    let mut auth_chain_sets = Vec::with_capacity(2);
    for state in &fork_states {
        let chain =
            crate::room::auth_chain::get_auth_chain_ids(room_id, state.values().map(|e| &**e))
                .await?;
        auth_chain_sets.push(chain.into_iter().collect::<HashSet<_>>());
    }

    // State resolution visits the auth difference repeatedly during power ordering,
    // mainline sorting and iterative auth. Batch the difference and its state
    // anchors once per resolution. Bound memory and fall back to individual reads
    // for missing events, large rooms and failed speculative loads.
    let mut prefetched = HashMap::new();
    let mut difference = auth_chain_sets[0]
        .symmetric_difference(&auth_chain_sets[1])
        .peekable();
    if difference.peek().is_some() {
        let ids: Vec<_> = difference
            .chain(fork_states.iter().flat_map(|state| state.values()))
            .take(512)
            .cloned()
            .collect();
        if let Ok(pdus) = timeline::get_pdus(&ids).await {
            for pdu in pdus {
                if &*pdu.room_id == room_id {
                    prefetched.insert(pdu.event_id.clone(), Arc::new(pdu));
                }
            }
        }
    }

    let mut resolved_fork_states: Vec<StateMap<_>> = Vec::with_capacity(fork_states.len());
    for map in fork_states {
        let mut state_map = StateMap::new();
        for (k, event_id) in map {
            let DbRoomStateField {
                event_ty,
                state_key,
                ..
            } = state::get_field(k).await?;
            state_map.insert((event_ty, state_key), event_id);
        }
        resolved_fork_states.push(state_map);
    }
    let fork_states = resolved_fork_states;
    debug!("resolving state");

    let version_rules = crate::room::get_version_rules(room_version_id)?;
    let state = match crate::core::state::resolve(
        &version_rules.authorization,
        version_rules
            .state_resolution
            .v2_rules()
            .unwrap_or(StateResolutionV2Rules::V2_0),
        &fork_states,
        auth_chain_sets,
        &async |id| {
            if let Some(pdu) = prefetched.get(&id) {
                return Ok(Arc::clone(pdu));
            }
            timeline::get_pdu(&id)
                .await
                .map(Arc::new)
                .map_err(|_| StateError::other("missing pdu 4"))
        },
        |map| {
            // Snapshot the event ids synchronously so the returned future owns its
            // data (no borrow of `map` across the await, no blocking the runtime).
            let event_ids: Vec<OwnedEventId> = map.values().flatten().cloned().collect();
            async move {
                let mut subgraph = HashSet::new();
                for event_id in &event_ids {
                    if let Ok(pdu) = timeline::get_pdu(event_id).await {
                        subgraph.extend(pdu.auth_events.iter().cloned());
                        subgraph.extend(pdu.prev_events.iter().cloned());
                    }
                }
                let subgraph = events::table
                    .filter(events::id.eq_any(subgraph))
                    .filter(events::state_key.is_not_null())
                    .select(events::id)
                    .load::<OwnedEventId>(&mut connect())
                    .await
                    .ok()?
                    .into_iter()
                    .collect::<HashSet<_>>();
                Some(subgraph)
            }
        },
    )
    .await
    {
        Ok(new_state) => new_state,
        Err(e) => {
            error!("state resolution failed: {}", e);
            return Err(AppError::internal(
                "state resolution failed, either an event could not be found or deserialization",
            ));
        }
    };

    debug!("state resolution done, compressing state");
    let mut new_room_state = BTreeSet::new();
    let mut guards = Vec::new();
    for ((event_type, state_key), event_id) in state {
        let state_key_id =
            state::ensure_field_id(&event_type.to_string().into(), &state_key).await?;
        let (event_sn, guard) = crate::event::ensure_event_sn(room_id, &event_id).await?;
        if let Some(guard) = guard {
            guards.push(guard);
        }
        new_room_state.insert(state::compress_event(room_id, state_key_id, event_sn)?);
    }

    Ok((Arc::new(new_room_state), guards))
}

// pub(super) async fn state_at_incoming_degree_one(
//     incoming_pdu: &PduEvent,
// ) -> AppResult<IndexMap<i64, OwnedEventId>> {
//     let room_id = &incoming_pdu.room_id;
//     let prev_event = &*incoming_pdu.prev_events[0];
//     let Ok(prev_frame_id) =
//         state::get_pdu_frame_id(prev_event).or_else(|_| room::get_frame_id(room_id, None))
//     else {
//         return Ok(IndexMap::new());
//     };

//     let Ok(mut state) = state::get_full_state_ids(prev_frame_id) else {
//         return Ok(IndexMap::new());
//     };

//     debug!("using cached state");
//     let prev_pdu = timeline::get_pdu(prev_event)?;

//     if let Some(state_key) = &prev_pdu.state_key {
//         let state_key_id =
//             state::ensure_field_id(&prev_pdu.event_ty.to_string().into(), state_key)?;

//         state.insert(state_key_id, prev_event.to_owned());
//         // Now it's the state after the pdu
//     }

//     Ok(state)
// }

struct ResolveFrame {
    pdu: PduEvent,
    next_prev_idx: usize,
    extremity_states: Vec<IndexMap<i64, OwnedEventId>>,
    is_root: bool,
}

pub(crate) async fn resolve_state_at_incoming(
    incoming_pdu: &PduEvent,
    version_rules: &RoomVersionRules,
) -> AppResult<Option<IndexMap<i64, OwnedEventId>>> {
    debug!("calculating state at event using state resolve");
    let mut resolving = HashSet::new();
    let mut fields = state::StateFieldIds::default();
    // Legacy events and deep outlier chains can require walking their predecessor
    // DAG. Bound total work, not only recursion depth, so a wide malicious DAG
    // cannot expand unchecked, and walk iteratively so deep chains never overflow
    // the tokio worker thread stack.
    let mut remaining_events: usize = 256;
    let mut resolved_after: HashMap<OwnedEventId, IndexMap<i64, OwnedEventId>> = HashMap::new();

    resolving.insert(incoming_pdu.event_id.clone());
    remaining_events -= 1;
    let mut stack = vec![ResolveFrame {
        pdu: incoming_pdu.clone(),
        next_prev_idx: 0,
        extremity_states: Vec::with_capacity(incoming_pdu.prev_events.len()),
        is_root: true,
    }];

    while let Some(frame) = stack.last_mut() {
        if frame.next_prev_idx < frame.pdu.prev_events.len() {
            let prev_event_id = frame.pdu.prev_events[frame.next_prev_idx].clone();
            frame.next_prev_idx += 1;

            if let Some(after) = resolved_after.get(&prev_event_id) {
                frame.extremity_states.push(after.clone());
                continue;
            }

            let Ok(prev_event) = timeline::get_pdu(&prev_event_id).await else {
                // Truly unknown prev event — don't fall back to current state. The
                // caller (e.g. process_incoming) needs to keep the event soft-failed
                // so the missing-events fetch path runs. Returning None here
                // signals "can't resolve locally".
                return Ok(None);
            };

            let stored_state = match state::get_pdu_before_frame_id(&prev_event_id).await {
                Ok(frame_id) => Some(state::get_full_state_ids(frame_id).await?),
                Err(e)
                    if e.is_not_found()
                        && prev_event.state_key.is_none()
                        && !prev_event.rejected() =>
                {
                    let frame_id = match state::get_pdu_frame_id(&prev_event_id).await {
                        Ok(frame_id) => frame_id,
                        Err(e) if e.is_not_found() => return Ok(None),
                        Err(e) => return Err(e),
                    };
                    Some(state::get_full_state_ids(frame_id).await?)
                }
                Err(e) if e.is_not_found() => None,
                Err(e) => return Err(e),
            };

            // A second pre-join invitation can have a nonempty before-frame
            // containing just the first invite. Only the root can precede create.
            let stored_state = match stored_state {
                Some(stored) if prev_event.prev_events.is_empty() => Some(stored),
                Some(stored) if stored.is_empty() => None,
                Some(stored) if prev_event.event_ty == TimelineEventType::RoomMember => {
                    match state::get_field_id(&StateEventType::RoomCreate, "").await {
                        Ok(create) => stored.contains_key(&create).then_some(stored),
                        Err(error) if error.is_not_found() => None,
                        Err(error) => return Err(error),
                    }
                }
                other => other,
            };

            if let Some(mut leaf_state) = stored_state {
                // A rejected event leaves its predecessor state unchanged. Retain that
                // state as a fork input, but never apply the rejected state update.
                if !prev_event.rejected()
                    && let Some(state_key) = &prev_event.state_key
                {
                    let state_key_id = fields
                        .ensure(prev_event.event_ty.to_string().into(), state_key)
                        .await?;
                    leaf_state.insert(state_key_id, prev_event.event_id.clone());
                }
                resolved_after.insert(prev_event_id, leaf_state.clone());
                // Do not key this collection by frame id. Forked state predecessors can
                // legitimately share a before-frame and each must remain a separate leaf.
                frame.extremity_states.push(leaf_state);
                continue;
            }

            if remaining_events == 0 || !resolving.insert(prev_event.event_id.clone()) {
                return Ok(None);
            }
            remaining_events -= 1;
            let prev_pdu = prev_event.into_inner();
            let cap = prev_pdu.prev_events.len();
            stack.push(ResolveFrame {
                pdu: prev_pdu,
                next_prev_idx: 0,
                extremity_states: Vec::with_capacity(cap),
                is_root: false,
            });
            continue;
        }

        let frame = stack.pop().expect("stack is non-empty");
        resolving.remove(&frame.pdu.event_id);

        let mut state_before = if frame.extremity_states.is_empty() {
            IndexMap::new()
        } else if frame.extremity_states.len() == 1 {
            frame
                .extremity_states
                .into_iter()
                .next()
                .expect("checked len == 1")
        } else {
            let Some(resolved) =
                resolve_fork_extremities(&frame.pdu.room_id, version_rules, frame.extremity_states)
                    .await?
            else {
                return Ok(None);
            };
            resolved
        };

        if frame.is_root {
            return Ok(Some(state_before));
        }

        if !frame.pdu.rejected()
            && let Some(state_key) = &frame.pdu.state_key
        {
            let state_key_id = fields
                .ensure(frame.pdu.event_ty.to_string().into(), state_key)
                .await?;
            state_before.insert(state_key_id, frame.pdu.event_id.clone());
        }
        resolved_after.insert(frame.pdu.event_id, state_before.clone());
        if let Some(parent) = stack.last_mut() {
            parent.extremity_states.push(state_before);
        }
    }

    Ok(None)
}

async fn resolve_fork_extremities(
    room_id: &RoomId,
    version_rules: &RoomVersionRules,
    extremity_states: Vec<IndexMap<i64, OwnedEventId>>,
) -> AppResult<Option<IndexMap<i64, OwnedEventId>>> {
    let mut fork_states = Vec::with_capacity(extremity_states.len());
    let mut auth_chain_sets = Vec::with_capacity(extremity_states.len());

    for leaf_state in extremity_states {
        let mut state = StateMap::with_capacity(leaf_state.len());
        let mut starting_events = Vec::with_capacity(leaf_state.len());

        for (k, id) in leaf_state {
            if let Ok(DbRoomStateField {
                event_ty,
                state_key,
                ..
            }) = state::get_field(k).await
            {
                // FIXME: Undo .to_string().into() when StateMap is updated to use
                // StateEventType
                state.insert((event_ty.to_string().into(), state_key), id.clone());
            } else {
                warn!("failed to get_state_key_id");
            }
            starting_events.push(id);
        }

        // Compare the complete auth ancestry of each fork. Splitting it by
        // state event would put shared historical grants into the auth difference.
        auth_chain_sets.push(
            crate::room::auth_chain::get_auth_chain_ids(
                room_id,
                starting_events.iter().map(|event| &**event),
            )
            .await?,
        );

        fork_states.push(state);
    }

    let state_lock = room::lock_state(room_id).await;
    let result = resolve(
        &version_rules.authorization,
        version_rules
            .state_resolution
            .v2_rules()
            .unwrap_or(StateResolutionV2Rules::V2_0),
        &fork_states,
        auth_chain_sets
            .iter()
            .map(|set| set.iter().map(|id| id.to_owned()).collect::<HashSet<_>>())
            .collect::<Vec<_>>(),
        &async |event_id| {
            timeline::get_pdu(&event_id)
                .await
                .map(|s| s.pdu)
                .map_err(|_| StateError::other("missing pdu 5"))
        },
        |map| {
            // Snapshot the event ids synchronously so the returned future owns its
            // data (no borrow of `map` across the await, no blocking the runtime).
            let event_ids: Vec<OwnedEventId> = map.values().flatten().cloned().collect();
            async move {
                let mut subgraph = HashSet::new();
                for event_id in &event_ids {
                    if let Ok(pdu) = timeline::get_pdu(event_id).await {
                        subgraph.extend(pdu.auth_events.iter().cloned());
                        subgraph.extend(pdu.prev_events.iter().cloned());
                    }
                }
                Some(subgraph)
            }
        },
    )
    .await;
    drop(state_lock);

    match result {
        Ok(new_state) => {
            let mut resolved = IndexMap::new();
            for ((event_type, state_key), event_id) in new_state {
                let state_key_id =
                    state::ensure_field_id(&event_type.to_string().into(), &state_key).await?;
                resolved.insert(state_key_id, event_id);
            }
            Ok(Some(resolved))
        }
        Err(e) => {
            warn!("state resolution on prev events failed: {}", e);
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::UnixMillis;
    use crate::event::{OutlierPdu, SnPduEvent};

    fn event(id: &str, ty: &str, state_key: Option<&str>, content: serde_json::Value) -> PduEvent {
        serde_json::from_value(serde_json::json!({
            "event_id": id, "room_id": "!auth-history:example.org", "sender": "@alice:example.org",
            "type": ty, "state_key": state_key, "origin_server_ts": 1000,
            "content": content, "depth": 1, "hashes": {"sha256": "test"}
        }))
        .unwrap()
    }

    async fn store(pdu: PduEvent) -> SnPduEvent {
        OutlierPdu {
            json_data: crate::core::serde::to_canonical_object(&pdu).unwrap(),
            room_id: pdu.room_id.clone(),
            pdu,
            soft_failed: false,
            policy_refused: false,
            remote_server: "example.org".try_into().unwrap(),
            room_version: RoomVersionId::V11,
            event_sn: None,
        }
        .save_to_database(false)
        .await
        .unwrap()
        .0
    }

    async fn snapshot(target: &SnPduEvent, members: &[&SnPduEvent]) -> i64 {
        let mut compressed = CompressedState::new();
        for pdu in members {
            let field = state::ensure_field_id(
                &pdu.event_ty.to_string().into(),
                pdu.state_key.as_deref().unwrap(),
            )
            .await
            .unwrap();
            compressed.insert(state::compress_event(&pdu.room_id, field, pdu.event_sn).unwrap());
        }
        state::set_event_state_before(&target.event_id, &target.room_id, Arc::new(compressed))
            .await
            .unwrap()
    }

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_recovers_empty_prejoin_invite_frame_from_its_predecessor() {
        crate::test_database::init();
        let rules = room::get_version_rules(&RoomVersionId::V11).unwrap();
        let pdu = |id, ty, key, content| {
            let mut pdu = event(id, ty, key, content);
            pdu.room_id = RoomId::parse("!prejoin-history:example.org").unwrap();
            pdu
        };
        let create = store(pdu(
            "$prejoin-create",
            "m.room.create",
            Some(""),
            serde_json::json!({"creator":"@alice:example.org","room_version":"11"}),
        ))
        .await;
        diesel::insert_into(rooms::table)
            .values(crate::data::room::NewDbRoom {
                id: create.room_id.clone(),
                version: "11".into(),
                is_public: false,
                min_depth: 1,
                has_auth_chain_index: false,
                created_at: UnixMillis(1000),
            })
            .execute(&mut crate::data::db())
            .await
            .unwrap();
        snapshot(&create, &[]).await;
        let mut invite = pdu(
            "$prejoin-invite",
            "m.room.member",
            Some("@bob:example.org"),
            serde_json::json!({"membership":"invite"}),
        );
        invite.prev_events = vec![create.event_id.clone()];
        let invite = store(invite).await;
        snapshot(&invite, &[]).await;
        let mut message = pdu(
            "$prejoin-message",
            "m.room.encrypted",
            None,
            serde_json::json!({}),
        );
        message.prev_events = vec![invite.event_id.clone()];
        let recovered = resolve_state_at_incoming(&message, &rules)
            .await
            .unwrap()
            .unwrap();
        let create_field = state::ensure_field_id(&StateEventType::RoomCreate, "")
            .await
            .unwrap();
        assert_eq!(recovered.get(&create_field), Some(&create.event_id));
        let member_field = state::ensure_field_id(&StateEventType::RoomMember, "@bob:example.org")
            .await
            .unwrap();
        assert_eq!(recovered.get(&member_field), Some(&invite.event_id));

        // A second invite's provisional before-frame contains the first invite
        // but no create. Reconstruct it from the DAG before authorizing its child.
        let mut second = pdu(
            "$second-invite",
            "m.room.member",
            Some("@carol:example.org"),
            serde_json::json!({"membership":"invite"}),
        );
        second.prev_events = vec![invite.event_id.clone()];
        let second = store(second).await;
        snapshot(&second, &[&invite]).await;
        message.prev_events = vec![second.event_id.clone()];
        let recovered = resolve_state_at_incoming(&message, &rules)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(recovered.get(&create_field), Some(&create.event_id));
        assert_eq!(recovered.get(&member_field), Some(&invite.event_id));

        // Pre-join membership records are not a competing state fork.
        let room_id = &create.room_id;
        let examine = async |frame: i64| {
            diesel::update(rooms::table.find(room_id))
                .set(rooms::state_frame_id.eq(frame))
                .execute(&mut crate::data::db())
                .await
                .unwrap();
            crate::membership::competing_join_state(room_id, create_field).await
        };
        let stub = snapshot(&invite, &[&invite]).await;
        assert!(examine(stub).await.unwrap().is_none());
        for (id, target, membership, provisional) in [
            ("$prejoin-knock", "@alice:example.org", "knock", true),
            ("$prejoin-declined", "@alice:example.org", "leave", true),
            ("$prejoin-withdrawn", "@bob:example.org", "leave", true),
            ("$prejoin-ban", "@bob:example.org", "ban", true),
            ("$broken-join", "@alice:example.org", "join", false),
            ("$unknown-member", "@bob:example.org", "unknown", false),
        ] {
            let member = store(pdu(
                id,
                "m.room.member",
                Some(target),
                serde_json::json!({"membership": membership}),
            ))
            .await;
            let result = examine(snapshot(&member, &[&member]).await).await;
            if provisional {
                assert!(result.unwrap().is_none(), "{id}");
            } else {
                assert!(result.is_err(), "{id}");
            }
        }
        let full = snapshot(&invite, &[&create, &invite]).await;
        assert_eq!(
            examine(full).await.unwrap().unwrap().get(&create_field),
            Some(&create.event_id)
        );
        let partial = store(pdu(
            "$prejoin-topic",
            "m.room.topic",
            Some(""),
            serde_json::json!({"topic":"not an invite"}),
        ))
        .await;
        assert!(examine(snapshot(&invite, &[&partial]).await).await.is_err());
        // A missing event body must not turn a frame into a valid invite stub.
        diesel::delete(event_datas::table.filter(event_datas::event_id.eq(&invite.event_id)))
            .execute(&mut crate::data::db())
            .await
            .unwrap();
        assert!(examine(stub).await.is_err());
    }

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_rejected_fork_does_not_replay_shared_historical_power() {
        crate::test_database::init();
        let rules = room::get_version_rules(&RoomVersionId::V11).unwrap();
        let pdu = |id, ty, key, content| {
            let mut pdu = event(id, ty, key, content);
            pdu.room_id = RoomId::parse("!auth-forks:example.org").unwrap();
            pdu
        };
        let create = store(pdu(
            "$fork-create",
            "m.room.create",
            Some(""),
            serde_json::json!({"creator":"@alice:example.org","room_version":"11"}),
        ))
        .await;
        diesel::insert_into(rooms::table)
            .values(crate::data::room::NewDbRoom {
                id: create.room_id.clone(),
                version: "11".into(),
                is_public: false,
                min_depth: 1,
                has_auth_chain_index: false,
                created_at: UnixMillis(1000),
            })
            .execute(&mut crate::data::db())
            .await
            .unwrap();
        let mut alice = pdu(
            "$fork-alice",
            "m.room.member",
            Some("@alice:example.org"),
            serde_json::json!({"membership":"join"}),
        );
        alice.auth_events = vec![create.event_id.clone()];
        let alice = store(alice).await;
        let mut public = pdu(
            "$fork-public",
            "m.room.join_rules",
            Some(""),
            serde_json::json!({"join_rule":"public"}),
        );
        public.auth_events = vec![create.event_id.clone(), alice.event_id.clone()];
        let public = store(public).await;
        let mut bob = pdu(
            "$fork-bob",
            "m.room.member",
            Some("@bob:example.org"),
            serde_json::json!({"membership":"join"}),
        );
        bob.sender = UserId::parse("@bob:example.org").unwrap();
        bob.auth_events = vec![create.event_id.clone(), public.event_id.clone()];
        let bob = store(bob).await;
        let mut old_power = pdu(
            "$fork-old-power",
            "m.room.power_levels",
            Some(""),
            serde_json::json!({"users":{"@alice:example.org":100,"@bob:example.org":100},"state_default":50}),
        );
        old_power.auth_events = vec![create.event_id.clone(), alice.event_id.clone()];
        let old_power = store(old_power).await;
        let mut current_power = pdu(
            "$fork-current-power",
            "m.room.power_levels",
            Some(""),
            serde_json::json!({"users":{"@alice:example.org":100,"@bob:example.org":0},"state_default":50}),
        );
        current_power.auth_events = vec![
            create.event_id.clone(),
            alice.event_id.clone(),
            old_power.event_id.clone(),
        ];
        let current_power = store(current_power).await;

        // Both snapshots retain a topic from before Bob's power was revoked.
        // The historical grant is shared ancestry, not a conflicting power event.
        let mut alice_topic = pdu(
            "$fork-alice-topic",
            "m.room.topic",
            Some(""),
            serde_json::json!({"topic":"Alice's topic"}),
        );
        alice_topic.auth_events = vec![
            create.event_id.clone(),
            alice.event_id.clone(),
            old_power.event_id.clone(),
        ];
        alice_topic.origin_server_ts = UnixMillis(2000);
        let alice_topic = store(alice_topic).await;
        let mut bob_topic = pdu(
            "$fork-bob-topic",
            "m.room.topic",
            Some(""),
            serde_json::json!({"topic":"Bob's later topic"}),
        );
        bob_topic.sender = bob.sender.clone();
        bob_topic.auth_events = vec![
            create.event_id.clone(),
            bob.event_id.clone(),
            old_power.event_id.clone(),
        ];
        bob_topic.origin_server_ts = UnixMillis(3000);
        let bob_topic = store(bob_topic).await;
        let common = [&create, &alice, &public, &bob, &current_power];
        let accepted = store(pdu(
            "$fork-accepted",
            "m.room.message",
            None,
            serde_json::json!({"body":"accepted","msgtype":"m.text"}),
        ))
        .await;
        let mut accepted_state = common.to_vec();
        accepted_state.push(&alice_topic);
        snapshot(&accepted, &accepted_state).await;
        let mut rejected = pdu(
            "$fork-rejected",
            "m.room.power_levels",
            Some(""),
            serde_json::json!({"users":{"@alice:example.org":100,"@bob:example.org":100}}),
        );
        rejected.rejection_reason = Some("rejected power update".into());
        let rejected = store(rejected).await;
        let mut rejected_state = common.to_vec();
        rejected_state.push(&bob_topic);
        snapshot(&rejected, &rejected_state).await;

        let mut child = pdu(
            "$fork-child",
            "m.room.topic",
            Some(""),
            serde_json::json!({"topic":"new topic"}),
        );
        child.auth_events = vec![
            create.event_id.clone(),
            alice.event_id.clone(),
            current_power.event_id.clone(),
        ];
        for predecessors in [
            vec![accepted.event_id.clone(), rejected.event_id.clone()],
            vec![rejected.event_id.clone(), accepted.event_id.clone()],
        ] {
            child.prev_events = predecessors;
            let resolved = resolve_state_at_incoming(&child, &rules)
                .await
                .unwrap()
                .unwrap();
            let power_field = state::ensure_field_id(&StateEventType::RoomPowerLevels, "")
                .await
                .unwrap();
            let topic_field = state::ensure_field_id(&StateEventType::RoomTopic, "")
                .await
                .unwrap();
            assert_eq!(resolved.get(&power_field), Some(&current_power.event_id));
            assert_eq!(
                resolved.get(&topic_field),
                Some(&alice_topic.event_id),
                "shared historical power must not reauthorize Bob's competing topic"
            );
            crate::event::handler::auth_check(&child, &rules, Some(&resolved))
                .await
                .unwrap();
            let mut unauthorized = child.clone();
            unauthorized.sender = bob.sender.clone();
            unauthorized.auth_events = vec![
                create.event_id.clone(),
                bob.event_id.clone(),
                current_power.event_id.clone(),
            ];
            assert!(
                crate::event::handler::auth_check(&unauthorized, &rules, Some(&resolved))
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_event_time_auth_never_substitutes_current_state() {
        crate::test_database::init();
        let rules = room::get_version_rules(&RoomVersionId::V11).unwrap();
        let create = store(event(
            "$auth-create",
            "m.room.create",
            Some(""),
            serde_json::json!({"creator": "@alice:example.org", "room_version": "11"}),
        ))
        .await;
        diesel::insert_into(rooms::table)
            .values(crate::data::room::NewDbRoom {
                id: create.room_id.clone(),
                version: "11".into(),
                is_public: false,
                min_depth: 1,
                has_auth_chain_index: false,
                created_at: UnixMillis(1000),
            })
            .execute(&mut crate::data::db())
            .await
            .unwrap();
        snapshot(&create, &[]).await;
        let mut join = event(
            "$auth-alice-join",
            "m.room.member",
            Some("@alice:example.org"),
            serde_json::json!({"membership": "join"}),
        );
        join.prev_events = vec![create.event_id.clone()];
        join.auth_events = vec![create.event_id.clone()];
        let join = store(join).await;
        snapshot(&join, &[&create]).await;
        let mut rejected = event(
            "$auth-rejected",
            "m.room.member",
            Some("@alice:example.org"),
            serde_json::json!({"membership": "ban"}),
        );
        rejected.prev_events = vec![join.event_id.clone()];
        rejected.auth_events = vec![create.event_id.clone(), join.event_id.clone()];
        rejected.rejection_reason = Some("fixture rejected state event".into());
        let rejected = store(rejected).await;
        let mut bob = event(
            "$auth-bob-join",
            "m.room.member",
            Some("@bob:example.org"),
            serde_json::json!({"membership": "join"}),
        );
        bob.sender = UserId::parse("@bob:example.org").unwrap();
        let bob = store(bob).await;
        let current_frame = snapshot(&bob, &[&create, &join, &bob]).await;
        diesel::update(rooms::table.find(&create.room_id))
            .set(rooms::state_frame_id.eq(current_frame))
            .execute(&mut crate::data::db())
            .await
            .unwrap();

        let mut child = event(
            "$auth-child",
            "m.room.message",
            None,
            serde_json::json!({"body": "historical", "msgtype": "m.text"}),
        );
        child.prev_events = vec![rejected.event_id.clone()];
        child.auth_events = vec![create.event_id.clone(), join.event_id.clone()];
        let old_state = resolve_state_at_incoming(&child, &rules)
            .await
            .unwrap()
            .unwrap();
        let alice_field = state::ensure_field_id(&StateEventType::RoomMember, "@alice:example.org")
            .await
            .unwrap();
        let bob_field = state::ensure_field_id(&StateEventType::RoomMember, "@bob:example.org")
            .await
            .unwrap();
        assert_eq!(old_state.get(&alice_field), Some(&join.event_id));
        assert!(
            !old_state.contains_key(&bob_field),
            "later room state must not enter the historical fork"
        );
        crate::event::handler::auth_check(&child, &rules, Some(&old_state))
            .await
            .unwrap();
        child.sender = bob.sender.clone();
        child.auth_events = vec![create.event_id.clone(), bob.event_id.clone()];
        assert!(
            crate::event::handler::auth_check(&child, &rules, Some(&old_state))
                .await
                .is_err(),
            "later joined membership cannot authorize an earlier event"
        );

        // A stored before-frame follows exactly the same rules as legacy DAG reconstruction.
        snapshot(&rejected, &[&create, &join]).await;
        assert_eq!(
            resolve_state_at_incoming(&child, &rules)
                .await
                .unwrap()
                .unwrap(),
            old_state
        );
        // If a rejected predecessor's historical state is unavailable, request recovery.
        let mut missing = event(
            "$auth-rejected-missing",
            "m.room.member",
            Some("@alice:example.org"),
            serde_json::json!({"membership": "ban"}),
        );
        missing.prev_events = vec![EventId::parse("$auth-unknown").unwrap()];
        missing.rejection_reason = Some("fixture".into());
        let missing = store(missing).await;
        child.prev_events = vec![missing.event_id.clone()];
        assert!(
            resolve_state_at_incoming(&child, &rules)
                .await
                .unwrap()
                .is_none()
        );
        // Mixed accepted/rejected forks must retain both historic branches.
        child.prev_events.push(join.event_id.clone());
        assert!(
            resolve_state_at_incoming(&child, &rules)
                .await
                .unwrap()
                .is_none()
        );
    }
}
