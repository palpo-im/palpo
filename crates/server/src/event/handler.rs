use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::iter::once;
use std::sync::Arc;
use std::time::Instant;

use diesel::prelude::*;
use horme::{OptionalExtension as _, RunQueryDsl};
use indexmap::IndexMap;
use palpo_core::Direction;

use super::fetching::fetch_and_process_missing_state;
use super::resolver::{resolve_state, resolve_state_at_incoming};
use crate::core::events::room::member::{MembershipState, RoomMemberEventContent};
use crate::core::events::room::server_acl::RoomServerAclEventContent;
use crate::core::events::{StateEventType, TimelineEventType};
use crate::core::federation::event::timestamp_to_event_request;
use crate::core::identifiers::*;
use crate::core::room::{TimestampToEventReqArgs, TimestampToEventResBody};
use crate::core::room_version_rules::{AuthorizationRules, RoomVersionRules};
use crate::core::serde::{CanonicalJsonObject, CanonicalJsonValue, JsonValue, canonical_json};
use crate::core::signatures::Verified;
use crate::core::state::{Event, StateError, event_auth};
use crate::core::{Seqnum, UnixMillis};
use crate::data::diesel_exists;
use crate::data::schema::*;
use crate::event::{OutlierPdu, PduEvent, SnPduEvent, handler};
use crate::exts::*;
use crate::room::state::{CompressedState, DeltaInfo, update_backward_extremities};
use crate::room::{state, timeline};
use crate::sending::send_federation_request;
use crate::{AppError, AppResult, MatrixError, room};

#[tracing::instrument(skip_all)]
pub(crate) async fn process_incoming_pdu(
    remote_server: &ServerName,
    event_id: &EventId,
    room_id: &RoomId,
    room_version_id: &RoomVersionId,
    value: BTreeMap<String, CanonicalJsonValue>,
    is_timeline_event: bool,
    is_backfill: bool,
) -> AppResult<()> {
    process_incoming_pdu_inner(
        remote_server,
        event_id,
        room_id,
        room_version_id,
        value,
        is_timeline_event,
        is_backfill,
        false,
    )
    .await
}

// Only local verification may set this server-side metadata. Redaction of a
// v8 restricted join removes the authorizing user from its signed content.
pub(super) fn verified_member() -> diesel::expression::SqlLiteral<diesel::sql_types::Bool> {
    diesel::dsl::sql(
        "COALESCE(event_datas.internal_metadata ->> 'member_authorized' = 'true', false)",
    )
}

fn member_authorized_metadata()
-> diesel::expression::SqlLiteral<diesel::sql_types::Nullable<diesel::sql_types::Json>> {
    diesel::dsl::sql(
        r#"(COALESCE(internal_metadata::jsonb, '{}'::jsonb) || '{"member_authorized":true}'::jsonb)::json"#,
    )
}

pub(super) async fn remember_member_auth(pdu: &SnPduEvent) -> AppResult<()> {
    if pdu.event_ty == TimelineEventType::RoomMember && !pdu.soft_failed && !pdu.rejected() {
        diesel::update(
            event_datas::table
                .filter(event_datas::event_id.eq(&pdu.event_id))
                .filter(event_datas::room_id.eq(&pdu.room_id)),
        )
        .set(event_datas::internal_metadata.eq(member_authorized_metadata()))
        .execute(&mut crate::data::db())
        .await?;
    }
    Ok(())
}

pub(super) async fn remember_member_auth_with_conn(
    conn: &mut diesel_async::AsyncPgConnection,
    pdu: &PduEvent,
    soft_failed: bool,
) -> AppResult<()> {
    if pdu.event_ty == TimelineEventType::RoomMember && !soft_failed && !pdu.rejected() {
        diesel::update(
            event_datas::table
                .filter(event_datas::event_id.eq(&pdu.event_id))
                .filter(event_datas::room_id.eq(&pdu.room_id)),
        )
        .set(event_datas::internal_metadata.eq(member_authorized_metadata()))
        .execute(conn)
        .await?;
    }
    Ok(())
}

enum JoinCache {
    Missing,
    Accepted,
    Recheck,
}

// Non-participating servers retain signed member outliers before checking
// room authorization. Even a clear soft_failed flag is provisional there.
async fn join_cache(room_id: &RoomId, event_id: &EventId) -> AppResult<JoinCache> {
    let cached = events::table
        .inner_join(event_datas::table.on(event_datas::event_id.eq(events::id)))
        .filter(events::id.eq(event_id))
        .filter(events::room_id.eq(room_id))
        .filter(event_datas::room_id.eq(room_id))
        .select((
            events::is_rejected.or(events::rejection_reason.is_not_null()),
            events::soft_failed,
            events::is_outlier,
            events::ty
                .eq("m.room.member")
                .and(diesel::dsl::not(verified_member())),
        ))
        .first::<(bool, bool, bool, bool)>(&mut crate::data::db())
        .await
        .optional()?;
    match cached {
        None => Ok(JoinCache::Missing),
        Some((true, ..)) => Err(AppError::internal("rejected send_join event")),
        Some((false, pending, true, member)) if pending || member => Ok(JoinCache::Recheck),
        Some((false, true, ..)) => Err(AppError::internal("soft-failed timeline event")),
        Some(_) => Ok(JoinCache::Accepted),
    }
}

/// Validate and store a successful send_join response as outliers. Historical
/// auth-chain memberships must not change current membership or frame state;
/// force_state publishes the returned state before append_pdu publishes our join.
pub(crate) async fn process_join_response_pdu(
    remote_server: &ServerName,
    event_id: &EventId,
    room_id: &RoomId,
    room_version_id: &RoomVersionId,
    value: CanonicalJsonObject,
) -> AppResult<()> {
    process_incoming_pdu_inner(
        remote_server,
        event_id,
        room_id,
        room_version_id,
        value,
        false,
        false,
        true,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn process_incoming_pdu_inner(
    remote_server: &ServerName,
    event_id: &EventId,
    room_id: &RoomId,
    room_version_id: &RoomVersionId,
    value: CanonicalJsonObject,
    is_timeline_event: bool,
    is_backfill: bool,
    joining: bool,
) -> AppResult<()> {
    if !crate::room::room_exists(room_id).await? {
        return Err(MatrixError::not_found("room is unknown to this server").into());
    }

    // State snapshots refer to event_points.event_sn. Retry outliers in place
    // so a second send_join can resolve the existing snapshot against the new one.
    if !joining
        && diesel_exists!(
            events::table
                .filter(events::id.eq(event_id))
                .filter(events::is_outlier.eq(false)),
            &mut crate::data::db()
        )?
    {
        return Ok(());
    }

    // 1.2 Check if the room is disabled
    if crate::room::is_disabled(room_id).await? {
        return Err(MatrixError::forbidden(
            "federation of this room is currently disabled on this server",
            None,
        )
        .into());
    }

    // 1.3.1 Check room ACL on origin field/server
    handler::acl_check(remote_server, room_id).await?;

    // A current sender ACL cannot retroactively invalidate accepted history.
    // The participating server itself is always checked above.
    let cached = if joining {
        join_cache(room_id, event_id).await?
    } else {
        JoinCache::Missing
    };
    if matches!(cached, JoinCache::Accepted) {
        return Ok(());
    }

    // 1.3.2 Check room ACL on sender's server name
    let sender: OwnedUserId = serde_json::from_value(
        value
            .get("sender")
            .ok_or_else(|| MatrixError::invalid_param("pdu does not have a valid sender key: {e}"))?
            .clone()
            .into(),
    )
    .map_err(|_| MatrixError::bad_json("user id in sender is invalid."))?;

    if sender.server_name().ne(remote_server) {
        handler::acl_check(sender.server_name(), room_id).await?;
    }
    if matches!(cached, JoinCache::Recheck) {
        let retry = process_to_outlier_pdu_for_state(
            remote_server,
            event_id,
            room_id,
            room_version_id,
            value,
        )
        .await?
        .ok_or_else(|| AppError::internal("unverified send_join retry"))?;
        retry.save_for_snapshot().await?;
        // The persisted verdict may differ from the local check after a race.
        if !diesel_exists!(
            events::table
                .filter(events::id.eq(event_id))
                .filter(events::room_id.eq(room_id))
                .filter(events::soft_failed.eq(false))
                .filter(events::is_rejected.eq(false))
                .filter(events::rejection_reason.is_null()),
            &mut crate::data::db()
        )? {
            return Err(AppError::internal("unresolved send_join retry"));
        }
        return Ok(());
    }
    if !joining && timeline::get_non_outlier_pdu(event_id).await?.is_some() {
        return Ok(());
    }

    let Some(outlier_pdu) = process_to_outlier_pdu_inner(
        remote_server,
        event_id,
        room_id,
        room_version_id,
        value,
        if joining {
            OutlierSource::Join
        } else {
            OutlierSource::Incoming
        },
        None,
    )
    .await?
    else {
        return Ok(());
    };

    // Signatures and hashes were checked by the outlier parser. Reject live
    // invites before the PDU or any derived membership is stored via /send.
    if is_timeline_event && !is_backfill {
        crate::membership::ensure_incoming_invite_allowed(&outlier_pdu.pdu).await?;
    }

    let (incoming_pdu, val, event_guard) = outlier_pdu
        .process_incoming_with_context(remote_server, is_timeline_event, is_backfill)
        .await?;

    // An event the room's Policy Server refused (MSC4284) is persisted as rejected, so this
    // also keeps it out of the timeline. A soft-failed event (incomplete DAG) still goes on
    // to `process_to_timeline_pdu`, which re-authorises it and completes the deferred
    // policy check before promoting it.
    if incoming_pdu.rejected() {
        return Ok(());
    }

    check_room_id(room_id, &incoming_pdu)?;
    // 8. if not timeline event: stop
    if !is_timeline_event {
        if joining && !incoming_pdu.soft_failed {
            remember_member_auth(&incoming_pdu).await?;
            let rules = crate::room::get_version_rules(room_version_id)?;
            if let Some(before) = resolve_state_at_incoming(&incoming_pdu, &rules).await? {
                let mut compressed = CompressedState::new();
                for (field, event) in before {
                    let (sn, _) = crate::event::ensure_event_sn(room_id, &event).await?;
                    compressed.insert(state::compress_event(room_id, field, sn)?);
                }
                // Cache historical event-time state without publishing current
                // state. Later imports must not repeatedly walk the whole DAG.
                state::set_event_state_before(
                    &incoming_pdu.event_id,
                    room_id,
                    Arc::new(compressed),
                )
                .await?;
            }
        }
        return Ok(());
    }
    // Skip old events
    // let first_pdu_in_room = timeline::first_pdu_in_room(room_id)?
    //     .ok_or_else(|| AppError::internal("failed to find first pdu in database"))?;
    // if incoming_pdu.origin_server_ts < first_pdu_in_room.origin_server_ts {
    //     return Ok(());
    // }

    // Done with prev events, now handling the incoming event
    let start_time = Instant::now();
    if let Ok(mut guard) = crate::ROOM_ID_FEDERATION_HANDLE_TIME.write() {
        guard.insert(room_id.to_owned(), (event_id.to_owned(), start_time));
    }
    if let Err(e) = process_to_timeline_pdu(incoming_pdu, val, Some(remote_server)).await {
        error!("failed to process incoming pdu to timeline {}", e);
    } else {
        debug!("succeed to process incoming pdu to timeline {}", event_id);
        let pdu = timeline::get_pdu(event_id).await?;
        update_backward_extremities(&pdu).await?;
    }
    drop(event_guard);
    if let Ok(mut guard) = crate::ROOM_ID_FEDERATION_HANDLE_TIME.write() {
        guard.remove(&room_id.to_owned());
    }
    Ok(())
}

#[tracing::instrument(skip_all)]
pub(crate) async fn process_pulled_pdu(
    remote_server: &ServerName,
    event_id: &EventId,
    room_id: &RoomId,
    room_version_id: &RoomVersionId,
    value: BTreeMap<String, CanonicalJsonValue>,
    is_backfill: bool,
) -> AppResult<()> {
    process_pulled_pdu_with_pending_state(
        remote_server,
        event_id,
        room_id,
        room_version_id,
        value,
        is_backfill,
    )
    .await
    .map(|_| ())
}

/// Report a pending outlier only after this call checked the supplied event's
/// signatures and ran pulled-event recovery. This is not an authorization or a
/// timeline verdict; callers must still check the persisted room and rejection.
pub(super) async fn process_pulled_pdu_with_pending_state(
    remote_server: &ServerName,
    event_id: &EventId,
    room_id: &RoomId,
    room_version_id: &RoomVersionId,
    value: BTreeMap<String, CanonicalJsonValue>,
    is_backfill: bool,
) -> AppResult<bool> {
    // 1.3.1 Check room ACL on origin field/server
    handler::acl_check(remote_server, room_id).await?;

    // 1.3.2 Check room ACL on sender's server name
    let sender: OwnedUserId = serde_json::from_value(
        value
            .get("sender")
            .ok_or_else(|| MatrixError::invalid_param("pdu does not have a valid sender key: {e}"))?
            .clone()
            .into(),
    )
    .map_err(|_| MatrixError::bad_json("user id in sender is invalid"))?;

    if sender.server_name().ne(remote_server) {
        handler::acl_check(sender.server_name(), room_id).await?;
    }

    // 1. Skip the PDU if we already have it as a timeline event
    if timeline::get_non_outlier_pdu(event_id).await?.is_some() {
        return Ok(false);
    }

    let Some(outlier_pdu) =
        process_to_outlier_pdu(remote_server, event_id, room_id, room_version_id, value).await?
    else {
        return Ok(false);
    };
    let (pdu, json_data, _) = outlier_pdu
        .process_pulled(remote_server, is_backfill)
        .await?;

    if pdu.rejected() {
        return Ok(false);
    }
    if pdu.soft_failed {
        return Ok(true);
    }

    if let Err(e) = process_to_timeline_pdu(pdu, json_data, Some(remote_server)).await {
        error!("failed to process pulled pdu to timeline: {}", e);
    } else {
        debug!("succeed to process incoming pdu to timeline {}", event_id);
        let pdu = timeline::get_pdu(event_id).await?;
        update_backward_extremities(&pdu).await?;

        let mut next_ids = event_missings::table
            .filter(event_missings::room_id.eq(&pdu.room_id))
            .filter(event_missings::missing_id.eq(&pdu.event_id))
            .select(event_missings::event_id)
            .load::<OwnedEventId>(&mut crate::data::db())
            .await?;
        while !next_ids.is_empty() {
            let mut new_timlined_event_ids = Vec::new();
            for next_id in next_ids {
                diesel::delete(
                    event_missings::table
                        .filter(event_missings::room_id.eq(&pdu.room_id))
                        .filter(event_missings::event_id.eq(&next_id))
                        .filter(event_missings::missing_id.eq(&pdu.event_id)),
                )
                .execute(&mut crate::data::db())
                .await?;
                let query = event_missings::table.filter(event_missings::event_id.eq(&next_id));
                if !diesel_exists!(query, &mut crate::data::db())? {
                    diesel::delete(
                        timeline_gaps::table
                            .filter(timeline_gaps::room_id.eq(&pdu.room_id))
                            .filter(timeline_gaps::event_id.eq(&next_id)),
                    )
                    .execute(&mut crate::data::db())
                    .await?;

                    // let query = event_phases::table
                    //     .filter(event_phases::event_id.eq(&event_id))
                    //     .filter(event_phases::goal.eq("timeline"));
                    // if diesel_exists!(query, &mut connect()?)? {
                    if let Ok(pdu) = timeline::get_pdu(&next_id).await
                        && pdu.is_outlier
                        && !pdu.rejected()
                    {
                        let content = pdu.get_content()?;
                        if let Err(e) =
                            process_to_timeline_pdu(pdu, content, Some(remote_server)).await
                        {
                            error!("failed to process incoming pdu to timeline {}", e);
                        } else {
                            debug!("succeed to process incoming pdu to timeline {}", next_id);
                            new_timlined_event_ids.push(next_id);
                        }
                    } else {
                        warn!("cannot find outlier pdu: {}", next_id);
                    }
                    // }
                }
            }
            next_ids = new_timlined_event_ids;
        }
    }
    Ok(false)
}

#[tracing::instrument(skip_all)]
pub async fn process_to_outlier_pdu(
    remote_server: &ServerName,
    event_id: &EventId,
    room_id: &RoomId,
    room_version: &RoomVersionId,
    value: CanonicalJsonObject,
) -> AppResult<Option<OutlierPdu>> {
    process_to_outlier_pdu_inner(
        remote_server,
        event_id,
        room_id,
        room_version,
        value,
        OutlierSource::Incoming,
        None,
    )
    .await
}

/// Verify and prepare a state/auth PDU fetched via `/state` for outlier storage,
/// including while a remote join is still in flight and the server is not yet
/// marked joined in `room_joined_servers`.
#[tracing::instrument(skip_all)]
pub(super) async fn process_to_outlier_pdu_for_state(
    remote_server: &ServerName,
    event_id: &EventId,
    room_id: &RoomId,
    room_version: &RoomVersionId,
    value: CanonicalJsonObject,
) -> AppResult<Option<OutlierPdu>> {
    process_to_outlier_pdu_inner(
        remote_server,
        event_id,
        room_id,
        room_version,
        value,
        OutlierSource::Snapshot,
        None,
    )
    .await
}

/// Verify a `/state` PDU while resolving earlier events in the same snapshot
/// from `staged` before falling back to the database.
#[tracing::instrument(skip_all)]
pub(super) async fn process_to_outlier_pdu_for_state_staged(
    remote_server: &ServerName,
    event_id: &EventId,
    room_id: &RoomId,
    room_version: &RoomVersionId,
    value: CanonicalJsonObject,
    staged: &HashMap<OwnedEventId, PduEvent>,
) -> AppResult<Option<OutlierPdu>> {
    process_to_outlier_pdu_inner(
        remote_server,
        event_id,
        room_id,
        room_version,
        value,
        OutlierSource::Snapshot,
        Some(staged),
    )
    .await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OutlierSource {
    Incoming,
    Join,
    Snapshot,
}

async fn process_to_outlier_pdu_inner(
    remote_server: &ServerName,
    event_id: &EventId,
    room_id: &RoomId,
    room_version: &RoomVersionId,
    mut value: CanonicalJsonObject,
    source: OutlierSource,
    staged: Option<&HashMap<OwnedEventId, PduEvent>>,
) -> AppResult<Option<OutlierPdu>> {
    if let Some((room_id, event_sn, event_data)) = event_datas::table
        .filter(event_datas::event_id.eq(event_id))
        .select((
            event_datas::room_id,
            event_datas::event_sn,
            event_datas::json_data,
        ))
        .first::<(OwnedRoomId, Seqnum, JsonValue)>(&mut crate::data::db())
        .await
        .optional()?
        && let Ok(val) = serde_json::from_value::<CanonicalJsonObject>(event_data.clone())
        && let Ok(pdu) = timeline::get_pdu(event_id).await
        && !pdu.soft_failed
        && !pdu.is_outlier
        && !pdu.rejected()
    {
        #[cfg(feature = "unstable-msc1763")]
        let val = {
            // Discard the snapshot read before the PDU loader applied retention.
            drop(val);
            timeline::get_pdu_json(event_id)
                .await?
                .ok_or_else(|| MatrixError::not_found("event payload not found"))?
        };
        return Ok(Some(OutlierPdu {
            pdu: pdu.into_inner(),
            json_data: val,
            soft_failed: false,
            policy_refused: false,
            remote_server: remote_server.to_owned(),
            room_id: room_id.to_owned(),
            room_version: room_version.to_owned(),
            event_sn: Some(event_sn),
        }));
    }

    // 1.1. Remove unsigned field
    value.remove("unsigned");

    crate::event::validate_pdu_dag_bounds(&value)?;
    crate::event::check_create_event_for_room(room_id, room_version, event_id, &value)?;

    let version_rules = crate::room::get_version_rules(room_version)?;
    let origin_server_ts = value.get("origin_server_ts").ok_or_else(|| {
        error!("invalid pdu, no origin_server_ts field");
        MatrixError::missing_param("invalid pdu, no origin_server_ts field")
    })?;

    let _origin_server_ts = {
        let ts = origin_server_ts
            .as_integer()
            .ok_or_else(|| MatrixError::invalid_param("origin_server_ts must be an integer"))?;

        UnixMillis(
            ts.try_into()
                .map_err(|_| MatrixError::invalid_param("time must be after the unix epoch"))?,
        )
    };
    let mut val = match crate::server_key::verify_event(&value, room_version).await {
        Ok(Verified::Signatures) => {
            // Redact
            warn!("calculated hash does not match: {}", event_id);
            let obj = match canonical_json::redact(value, &version_rules.redaction, None) {
                Ok(obj) => obj,
                Err(_) => return Err(MatrixError::invalid_param("redaction failed").into()),
            };

            // Snapshot retries update only the verdict for a cached PDU.
            if source != OutlierSource::Snapshot
                && timeline::get_pdu_json(event_id).await?.is_some()
            {
                return Err(MatrixError::invalid_param(
                    "event was redacted and we already knew about it",
                )
                .into());
            }
            obj
        }
        Ok(Verified::All) => value,
        Err(e) => {
            warn!("dropping bad event {}: {}  {value:#?}", event_id, e,);
            return Err(MatrixError::invalid_param("signature verification failed").into());
        }
    };

    // Now that we have checked the signature and hashes we can add the eventID and convert
    // to our PduEvent type
    val.insert(
        "event_id".to_owned(),
        CanonicalJsonValue::String(event_id.as_str().to_owned()),
    );

    let mut incoming_pdu = PduEvent::from_json_value(
        room_id,
        event_id,
        serde_json::to_value(&val).expect("`CanonicalJson` is a valid `JsonValue`"),
    )
    .map_err(|_| AppError::internal("event is not a valid PDU."))?;

    incoming_pdu.check_dag_bounds()?;
    check_room_id(room_id, &incoming_pdu)?;

    let server_joined = source != OutlierSource::Incoming
        || crate::room::is_server_joined(crate::config::server_name(), room_id).await?;
    if !server_joined {
        if let Some(_state_key) = incoming_pdu.state_key.as_deref()
            && incoming_pdu.event_ty == TimelineEventType::RoomMember
        // && state_key.ends_with(&*format!(":{}", crate::config::server_name()))
        {
            debug!("added pdu as outlier");
            return Ok(Some(OutlierPdu {
                pdu: incoming_pdu,
                json_data: val,
                soft_failed: false,
                policy_refused: false,
                remote_server: remote_server.to_owned(),
                room_id: room_id.to_owned(),
                room_version: room_version.to_owned(),
                event_sn: None,
            }));
        }
        return Ok(None);
    }

    let mut soft_failed = false;
    if source != OutlierSource::Snapshot {
        let (_, missing_prev_event_ids) =
            timeline::get_may_missing_pdus(room_id, &incoming_pdu.prev_events).await?;
        if !missing_prev_event_ids.is_empty() {
            warn!(
                "process event to outlier missing prev events {}: {:?}",
                incoming_pdu.event_id, missing_prev_event_ids
            );
            soft_failed = true;
        }
    }
    // A rejected predecessor does not reject its descendants. State resolution
    // uses the state before rejected predecessors without applying their updates, so
    // a later valid event can reconnect the room DAG.

    let (auth_events, missing_auth_event_ids) = if let Some(staged) = staged {
        let mut found = Vec::with_capacity(incoming_pdu.auth_events.len());
        let mut to_fetch = Vec::new();
        for id in &incoming_pdu.auth_events {
            if let Some(pdu) = staged.get(id) {
                found.push(SnPduEvent {
                    pdu: pdu.clone(),
                    event_sn: 0,
                    is_outlier: true,
                    soft_failed: false,
                    is_backfill: true,
                });
            } else {
                to_fetch.push(id.clone());
            }
        }
        if !to_fetch.is_empty() {
            let (db_found, missing) = timeline::get_may_missing_pdus(room_id, &to_fetch).await?;
            found.extend(db_found);
            (found, missing)
        } else {
            (found, Vec::new())
        }
    } else {
        timeline::get_may_missing_pdus(room_id, &incoming_pdu.auth_events).await?
    };
    if !missing_auth_event_ids.is_empty() {
        warn!(
            "process event to outlier missing auth events {}: {:?}",
            incoming_pdu.event_id, missing_auth_event_ids
        );
        soft_failed = true;
    }
    let rejected_auth_events = auth_events
        .iter()
        .filter_map(|pdu| {
            if pdu.rejected() {
                Some(pdu.event_id.clone())
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    if !rejected_auth_events.is_empty() {
        incoming_pdu.rejection_reason = Some(format!(
            "event's auth events rejected: {rejected_auth_events:?}"
        ))
    }

    let auth_events = auth_events
        .into_iter()
        .map(|auth_event| {
            (
                (
                    auth_event.event_ty.to_string().into(),
                    auth_event.state_key.clone().unwrap_or_default(),
                ),
                auth_event,
            )
        })
        .collect::<HashMap<(StateEventType, _), _>>();

    if incoming_pdu.rejection_reason.is_none()
        && let Some(reason) = validate_room_create_reference(
            room_id,
            &incoming_pdu,
            &version_rules,
            &auth_events,
            &missing_auth_event_ids,
            staged,
        )
        .await?
    {
        incoming_pdu.rejection_reason = Some(reason);
    }

    let mut authorised = false;
    if incoming_pdu.rejection_reason.is_none() {
        // Only /state supplies outliers without the timeline between them.
        // Live and send_join processing must still recover missing predecessors.
        let result = if source == OutlierSource::Snapshot {
            if soft_failed || auth_events.values().any(|auth| auth.soft_failed) {
                return Err(AppError::internal("incomplete snapshot auth chain"));
            }
            // Authorize snapshot outliers directly against their signed auth_events
            // rather than walking prev_events across a chain of frame-less outliers.
            check_event_auth(
                &incoming_pdu,
                &version_rules.authorization,
                AuthState::Declared(&auth_events, staged),
            )
            .await
        } else {
            auth_check(&incoming_pdu, &version_rules, None).await
        };
        if let Err(e) = result {
            match e {
                AppError::State(StateError::Forbidden(brief) | StateError::AuthEvent(brief)) => {
                    incoming_pdu.rejection_reason = Some(brief);
                }
                _ => {
                    soft_failed = true;
                }
            }
        } else {
            authorised = !soft_failed;
        }
    }

    // Never let an unauthorised PDU trigger a request to the Policy Server. Besides being
    // unnecessary, the request can occupy the shared federation semaphore until its
    // timeout. Events with missing DAG state are checked after recovery in
    // `OutlierPdu::process_pulled` instead.
    let policy_refused = authorised
        && !crate::room::policy::is_event_allowed(room_id, &mut val, &version_rules).await;

    Ok(Some(OutlierPdu {
        pdu: incoming_pdu,
        soft_failed,
        policy_refused,
        json_data: val,
        remote_server: remote_server.to_owned(),
        room_id: room_id.to_owned(),
        room_version: room_version.to_owned(),
        event_sn: None,
    }))
}

/// The soft-fail check: whether an event that passed authorisation against the state
/// at the event fails against the room's *current* state, and so must be kept out of
/// the timeline.
///
/// This is step 6 of the [checks on receipt of a PDU]: failing it is not a reason to
/// reject the event, which stays in the DAG so other events can still reference it.
///
/// [checks on receipt of a PDU]: https://spec.matrix.org/latest/server-server-api/#checks-performed-on-receipt-of-a-pdu
pub(crate) async fn fails_current_state_check(
    pdu: &PduEvent,
    room_version_id: &RoomVersionId,
) -> AppResult<bool> {
    let version_rules = crate::room::get_version_rules(room_version_id)?;
    match auth_check_against_current_state(pdu, &version_rules.authorization).await {
        Ok(()) => {}
        Err(AppError::State(StateError::Forbidden(_) | StateError::AuthEvent(_))) => {
            return Ok(true);
        }
        Err(e) => return Err(e),
    }
    match pdu.redacts_id(room_version_id) {
        None => Ok(false),
        Some(redact_id) => {
            Ok(!state::user_can_redact(&redact_id, &pdu.sender, &pdu.room_id, true).await?)
        }
    }
}

#[tracing::instrument(skip(incoming_pdu, json_data))]
pub async fn process_to_timeline_pdu(
    mut incoming_pdu: SnPduEvent,
    mut json_data: CanonicalJsonObject,
    remote_server: Option<&ServerName>,
) -> AppResult<()> {
    // Skip the PDU if we already have it as a timeline event
    if !incoming_pdu.is_outlier {
        return Ok(());
    }
    if incoming_pdu.rejected() {
        return Err(AppError::internal(
            "cannot process rejected event to timeline",
        ));
    }
    // An allowed outlier can be retried after the user enabled invite blocking.
    // Historical backfill remains part of the room DAG without applying a live
    // recipient preference retrospectively.
    if !incoming_pdu.is_backfill {
        crate::membership::ensure_incoming_invite_allowed(&incoming_pdu).await?;
    }
    // A soft-failed outlier had an incomplete DAG when it was first checked, so its
    // policy check was deferred. It is re-authorised below and only then checked against
    // the room's Policy Server. Policy refusals have a persisted rejection reason and
    // never reach this point.
    debug!("process to timeline event {}", incoming_pdu.event_id);
    let room_version_id = &room::get_version(&incoming_pdu.room_id).await?;
    let version_rules = crate::room::get_version_rules(room_version_id)?;

    // 10. Fetch missing state and auth chain events by calling /state_ids at backwards extremities
    //     doing all the checks in this list starting at 1. These are not timeline events.
    debug!("resolving state at event");
    // We process a room's incoming timeline events when we participate in it, or
    // when we hold an active MSC2444 peek on it (the resident forwards events to
    // us over /send; without this, a peek would only ever show the initial seed
    // and never update live).
    let server_joined =
        crate::room::is_server_joined(crate::config::server_name(), &incoming_pdu.room_id).await?
            || crate::data::room::peek::is_peeked(&incoming_pdu.room_id)
                .await
                .unwrap_or(false);

    if !server_joined && !incoming_pdu.is_backfill {
        if let Some(state_key) = incoming_pdu.state_key.clone().as_deref()
            && incoming_pdu.event_ty == TimelineEventType::RoomMember
            && state_key != incoming_pdu.sender().as_str() //????
            && state_key.ends_with(&*format!(":{}", crate::config::server_name()))
        {
            if incoming_pdu.soft_failed {
                // The outlier stage skipped the policy check for this event because its
                // DAG was incomplete. Without joined state there is normally no usable
                // policy, in which case this is a no-op.
                crate::room::policy::check_recovered_event(
                    &incoming_pdu,
                    &mut json_data,
                    &version_rules,
                )
                .await?;
                incoming_pdu.soft_failed = false;
            }
            // let state_at_incoming_event = state_at_incoming_degree_one(&incoming_pdu).await?;
            let state_at_incoming_event = resolve_state_at_incoming(&incoming_pdu, &version_rules)
                .await
                .ok()
                .flatten()
                .unwrap_or_default();

            // 13. Use state resolution to find new room state
            let state_lock = crate::room::lock_state(&incoming_pdu.room_id).await;
            // Now that the event has passed all auth it is added into the timeline.
            // We use the `state_at_event` instead of `state_after` so we accurately
            // represent the state for this event.
            debug!("compressing state at event");
            let mut compressed_state_ids_set = CompressedState::new();
            for (field_id, event_id) in state_at_incoming_event.iter() {
                compressed_state_ids_set.insert(state::compress_event(
                    &incoming_pdu.room_id,
                    *field_id,
                    crate::event::ensure_event_sn(&incoming_pdu.room_id, event_id)
                        .await?
                        .0,
                )?);
            }
            let compressed_state_ids = Arc::new(compressed_state_ids_set);
            // Persist the exact event-time state while this PDU is still an outlier.
            // `append_pdu` makes it queryable, so doing this afterwards would expose
            // a provisional current-room frame to concurrent visibility checks.
            state::set_event_state_before(
                &incoming_pdu.event_id,
                &incoming_pdu.room_id,
                Arc::clone(&compressed_state_ids),
            )
            .await?;
            debug!("preparing for stateres to derive new room state");

            // We also add state after incoming event to the fork states
            // let mut state_after = state_at_incoming_event.clone();

            let state_key_id =
                state::ensure_field_id(&incoming_pdu.event_ty.to_string().into(), state_key)
                    .await?;

            let compressed_event =
                state::compress_event(&incoming_pdu.room_id, state_key_id, incoming_pdu.event_sn)?;
            let mut new_room_state = CompressedState::new();
            new_room_state.insert(compressed_event);

            // Set the new room state to the resolved state under the cross-instance
            // room append lock, releasing the coordination connection before `append_pdu`.
            debug!("forcing new room state");
            let new_room_state = Arc::new(new_room_state);
            let applied = crate::data::coordination_connect()
                .transaction::<_, AppError, _>(async |conn| {
                    crate::data::room::timeline::lock_event_append(conn, &incoming_pdu.room_id)
                        .await?;
                    let DeltaInfo {
                        frame_id,
                        appended,
                        disposed,
                    } = state::save_state(&incoming_pdu.room_id, Arc::clone(&new_room_state))
                        .await?;

                    if incoming_pdu
                        .get_content::<RoomMemberEventContent>()?
                        .membership
                        == MembershipState::Leave
                    {
                        let target = UserId::parse(state_key)?;
                        if !state::force_state_for_invite_withdrawal(
                            &incoming_pdu.room_id,
                            frame_id,
                            appended,
                            disposed,
                            &target,
                            &incoming_pdu.sender,
                        )
                        .await?
                        {
                            return Ok(false);
                        }
                    } else {
                        state::force_state(&incoming_pdu.room_id, frame_id, appended, disposed)
                            .await?;
                    }
                    Ok(true)
                })
                .await?;
            if !applied {
                return Ok(());
            }

            debug!("appended incoming pdu");
            timeline::append_pdu(&incoming_pdu, json_data, &state_lock).await?;
            drop(state_lock);
        }
        return Ok(());
    }

    let state_at_incoming_event = resolve_state_at_incoming(&incoming_pdu, &version_rules).await?;
    let state_at_incoming_event = if let Some(state_at_incoming_event) = state_at_incoming_event {
        state_at_incoming_event
    } else if let Some(remote_server) = remote_server {
        fetch_and_process_missing_state(
            remote_server,
            &incoming_pdu.room_id,
            room_version_id,
            &incoming_pdu.event_id,
        )
        .await?
        .state_events
    } else {
        return Err(AppError::internal(
            "cannot process to timeline without state at event",
        ));
    };

    auth_check(
        &incoming_pdu,
        &version_rules,
        Some(&state_at_incoming_event),
    )
    .await?;

    if incoming_pdu.soft_failed {
        // The initial outlier check defers policy enforcement when DAG state is
        // missing. Only ask for a policy signature after the recovered auth check.
        crate::room::policy::check_recovered_event(&incoming_pdu, &mut json_data, &version_rules)
            .await?;
        incoming_pdu.soft_failed = false;
    }

    // 13. Acquire in-process room state lock first, then PostgreSQL `lock_event_append`
    // (matching `timeline::append_pdu`'s canonical lock order) so current-state soft-fail
    // checks, state resolution, and `force_state` serialize across instances without
    // holding a `COORDINATION_POOL` connection when `timeline::append_pdu` opens its own.
    let state_lock = crate::room::lock_state(&incoming_pdu.room_id).await;

    debug!("compressing state at event");
    let mut compressed_state_ids_set = CompressedState::new();
    for (field_id, event_id) in state_at_incoming_event.iter() {
        compressed_state_ids_set.insert(state::compress_event(
            &incoming_pdu.room_id,
            *field_id,
            crate::event::ensure_event_sn(&incoming_pdu.room_id, event_id)
                .await?
                .0,
        )?);
    }
    let compressed_state_ids = Arc::new(compressed_state_ids_set);
    // Store the resolved state before the event is promoted out of outlier storage.
    // This prevents visibility readers from ever observing the room's later resolved
    // state as a temporary event-time snapshot.
    state::set_event_state_before(
        &incoming_pdu.event_id,
        &incoming_pdu.room_id,
        Arc::clone(&compressed_state_ids),
    )
    .await?;

    if incoming_pdu.is_backfill {
        debug!("appended incoming backfilled pdu");
        timeline::append_pdu(&incoming_pdu, json_data, &state_lock).await?;
        drop(state_lock);
        return Ok(());
    }

    let event_id = incoming_pdu.event_id.clone();
    let (soft_fail, mut guards, state_res_check) = crate::data::coordination_connect()
        .transaction::<_, AppError, _>(async |conn| {
            crate::data::room::timeline::lock_event_append(conn, &incoming_pdu.room_id).await?;
            debug!("performing soft-fail check");
            if fails_current_state_check(&incoming_pdu, room_version_id).await? {
                debug!("calculating extremities for soft-failed event");
                let mut extremities: BTreeSet<_> =
                    state::get_forward_extremities(&incoming_pdu.room_id)
                        .await?
                        .into_iter()
                        .collect();
                extremities.retain(|prev_id| !incoming_pdu.prev_events.contains(prev_id));
                let extremities = extremities
                    .iter()
                    .map(Borrow::borrow)
                    .chain(once(event_id.borrow()));
                state::set_forward_extremities(&incoming_pdu.room_id, extremities, &state_lock)
                    .await?;
                state::update_backward_extremities(&incoming_pdu).await?;
                return Ok((true, Vec::new(), None));
            }

            if let Some(state_key) = &incoming_pdu.state_key {
                debug!("preparing for stateres to derive new room state");
                let mut state_after = state_at_incoming_event.clone();
                let state_key_id =
                    state::ensure_field_id(&incoming_pdu.event_ty.to_string().into(), state_key)
                        .await?;
                state_after.insert(state_key_id, incoming_pdu.event_id.clone());
                let (new_room_state, guards) =
                    resolve_state(&incoming_pdu.room_id, room_version_id, state_after.clone())
                        .await?;
                let incoming_compressed = state::compress_event(
                    &incoming_pdu.room_id,
                    state_key_id,
                    incoming_pdu.event_sn,
                )?;
                let incoming_won = new_room_state.contains(&incoming_compressed);

                debug!("forcing new room state");
                let DeltaInfo {
                    frame_id,
                    appended,
                    disposed,
                } = state::save_state(&incoming_pdu.room_id, new_room_state).await?;

                state::force_state(&incoming_pdu.room_id, frame_id, appended, disposed).await?;
                Ok((false, guards, Some((state_after, frame_id, incoming_won))))
            } else {
                Ok((false, Vec::new(), None))
            }
        })
        .await?;

    if soft_fail {
        // Soft fail, we keep the event as an outlier but don't add it to the timeline
        warn!("event was soft failed: {:?}", incoming_pdu);
        crate::room::pdu_metadata::mark_event_soft_failed(&incoming_pdu.event_id).await?;
        return Err(MatrixError::invalid_param("event has been soft failed").into());
    }

    debug!("appended incoming pdu");
    timeline::append_pdu(&incoming_pdu, json_data, &state_lock).await?;

    // If the incoming state event lost state resolution against current room state or
    // another instance committed a state change between `force_state` and `append_pdu`,
    // re-reconcile under `lock_event_append` so `rooms.state_frame_id` reflects StateRes v2.
    if let Some((state_after, forced_frame_id, incoming_won)) = state_res_check
        && (!incoming_won
            || crate::room::get_current_frame_id(&incoming_pdu.room_id).await?
                != Some(forced_frame_id))
    {
        let extra_guards = crate::data::coordination_connect()
            .transaction::<_, AppError, _>(async |conn| {
                crate::data::room::timeline::lock_event_append(conn, &incoming_pdu.room_id).await?;
                let (reconciled_state, extra_guards) =
                    resolve_state(&incoming_pdu.room_id, room_version_id, state_after).await?;
                let DeltaInfo {
                    frame_id,
                    appended,
                    disposed,
                } = state::save_state(&incoming_pdu.room_id, reconciled_state).await?;
                state::force_state(&incoming_pdu.room_id, frame_id, appended, disposed).await?;
                Ok(extra_guards)
            })
            .await?;
        guards.extend(extra_guards);
    }

    drop(guards);

    // Event has passed all auth/stateres checks
    drop(state_lock);
    Ok(())
}

pub async fn remote_timestamp_to_event(
    remote_servers: &[OwnedServerName],
    room_id: &RoomId,
    dir: Direction,
    ts: UnixMillis,
    exist: Option<&(OwnedEventId, UnixMillis)>,
) -> AppResult<(OwnedServerName, TimestampToEventResBody)> {
    async fn remote_event(
        remote_server: &ServerName,
        room_id: &RoomId,
        dir: Direction,
        ts: UnixMillis,
    ) -> AppResult<TimestampToEventResBody> {
        let request = timestamp_to_event_request(
            &remote_server.origin().await,
            TimestampToEventReqArgs {
                room_id: room_id.to_owned(),
                dir,
                ts,
            },
        )?
        .into_inner();
        let response = send_federation_request(remote_server, request, None).await?;
        let bytes = crate::utils::read_response_limited(response, 64 * 1024).await?;
        let res_body = serde_json::from_slice::<TimestampToEventResBody>(&bytes)?;
        Ok(res_body)
    }
    for remote_server in remote_servers {
        if let Ok(res_body) = remote_event(remote_server, room_id, dir, ts).await {
            if let Some((_exist_id, exist_ts)) = exist {
                match dir {
                    Direction::Forward => {
                        if res_body.origin_server_ts < *exist_ts {
                            return Ok((remote_server.to_owned(), res_body));
                        }
                    }
                    Direction::Backward => {
                        if res_body.origin_server_ts > *exist_ts {
                            return Ok((remote_server.to_owned(), res_body));
                        }
                    }
                }
            } else {
                return Ok((remote_server.to_owned(), res_body));
            };
        }
    }
    Err(AppError::internal(
        "failed to get timestamp to event from remote servers",
    ))
}

/// Authorises the event against the state before it (step 5 of the [checks on receipt
/// of a PDU]). A failure here means the event must be rejected.
///
/// The room's current state is deliberately not consulted: failing against it is only
/// a soft failure, see [`fails_current_state_check`].
///
/// [checks on receipt of a PDU]: https://spec.matrix.org/latest/server-server-api/#checks-performed-on-receipt-of-a-pdu
pub async fn auth_check(
    incoming_pdu: &PduEvent,
    version_rules: &RoomVersionRules,
    state_at_incoming_event: Option<&IndexMap<i64, OwnedEventId>>,
) -> AppResult<()> {
    let resolved;
    let state_at_incoming_event = if let Some(state_at_incoming_event) = state_at_incoming_event {
        state_at_incoming_event
    } else if let Some(state_at_incoming_event) =
        resolve_state_at_incoming(incoming_pdu, version_rules).await?
    {
        resolved = state_at_incoming_event;
        &resolved
    } else {
        return Err(AppError::internal(
            "cannot auth check event without state at event",
        ));
    };

    check_event_auth(
        incoming_pdu,
        &version_rules.authorization,
        AuthState::Resolved(state_at_incoming_event),
    )
    .await
}

enum AuthState<'a> {
    Resolved(&'a IndexMap<i64, OwnedEventId>),
    // Snapshot auth events are already keyed by (type, state_key). Converting
    // them to database field IDs and back costs multiple queries per lookup.
    Declared(
        &'a HashMap<(StateEventType, String), SnPduEvent>,
        Option<&'a HashMap<OwnedEventId, PduEvent>>,
    ),
}

async fn check_event_auth(
    incoming_pdu: &PduEvent,
    auth_rules: &AuthorizationRules,
    state: AuthState<'_>,
) -> AppResult<()> {
    let staged = match &state {
        AuthState::Resolved(_) => None,
        AuthState::Declared(_, staged) => *staged,
    };
    debug!("performing auth check");
    // 11. Check the auth of the event passes based on the state of the event
    event_auth::auth_check(
        auth_rules,
        incoming_pdu,
        &async |event_id| {
            if let AuthState::Declared(events, _) = &state
                && let Some(pdu) = events.values().find(|pdu| pdu.event_id == event_id)
            {
                return Ok(pdu.pdu.clone());
            }
            if let Some(pdu) = staged.and_then(|map| map.get(&event_id)) {
                return Ok(pdu.clone());
            }
            timeline::get_pdu(&event_id)
                .await
                .map(|e| e.into_inner())
                .map_err(|_| StateError::other("missing pdu in auth check event fetch"))
        },
        &async |k, s| {
            let event_id = match &state {
                AuthState::Resolved(ids) => {
                    let field = state::ensure_field_id(&k, &s).await.map_err(|_| {
                        StateError::other(format!(
                            "missing field id for state type: {k}, state_key: {s}"
                        ))
                    })?;
                    ids.get(&field)
                }
                AuthState::Declared(events, _) => {
                    if let Some(pdu) = events.get(&(k.clone(), s.clone())) {
                        if pdu.rejected()
                            || pdu.room_id != incoming_pdu.room_id
                            || pdu.event_id == incoming_pdu.event_id
                        {
                            return Err(StateError::NotFound(pdu.event_id.clone()));
                        }
                        return Ok(pdu.pdu.clone());
                    }
                    None
                }
            };
            match event_id {
                Some(event_id) if *event_id == incoming_pdu.event_id => {
                    // Never allow an event to authorise against an after-state
                    // snapshot containing itself, and do not silently coerce that
                    // bad snapshot into `Leave` -> permanent `Forbidden`.
                    warn!(
                        "resolved state before {} unexpectedly contains the event itself",
                        incoming_pdu.event_id
                    );
                    Err(StateError::NotFound(event_id.clone()))
                }
                Some(event_id) => match timeline::get_pdu(event_id).await {
                    Ok(pdu) if !pdu.rejected() && pdu.room_id == incoming_pdu.room_id => {
                        Ok(pdu.into_inner())
                    }
                    Ok(_) => Err(StateError::NotFound(event_id.clone())),
                    Err(e) => {
                        warn!("failed to get pdu {event_id} for state resolution: {}", e);
                        Err(StateError::NotFound(event_id.clone()))
                    }
                },
                None => {
                    if auth_rules.room_create_event_id_as_room_id && k == StateEventType::RoomCreate
                    {
                        let create_id =
                            EventId::parse(format!("${}", incoming_pdu.room_id.strip_sigil()))
                                .map_err(|_| StateError::other("invalid v12 room id"))?;
                        if let Some(create) = staged.and_then(|map| map.get(&create_id)) {
                            if create.rejected() || create.room_id != incoming_pdu.room_id {
                                return Err(StateError::NotFound(create_id));
                            }
                            return Ok(create.clone());
                        }
                        let create = timeline::get_pdu(&create_id)
                            .await
                            .map_err(|_| StateError::NotFound(create_id.clone()))?;
                        if create.rejected() || create.room_id != incoming_pdu.room_id {
                            return Err(StateError::NotFound(create_id));
                        }
                        return Ok(create.into_inner());
                    }
                    // Absence in the resolved event-time state is authoritative.
                    // Substituting current state would apply later memberships or
                    // power levels to historical authorization.
                    warn!(
                        "missing state for state type: {k}, state_key: {s}, room: {}",
                        incoming_pdu.room_id
                    );
                    Err(StateError::other(format!(
                        "missing state for state type: {k}, state_key: {s}, room: {}",
                        incoming_pdu.room_id
                    )))
                }
            }
        },
    )
    .await?;
    debug!("auth check succeeded");
    Ok(())
}

/// Authorises the event against the room's current state (step 6 of the checks on
/// receipt of a PDU).
async fn auth_check_against_current_state(
    incoming_pdu: &PduEvent,
    auth_rules: &AuthorizationRules,
) -> AppResult<()> {
    debug!("gathering auth events from current state");
    let auth_events = state::get_auth_events(
        &incoming_pdu.room_id,
        &incoming_pdu.event_ty,
        &incoming_pdu.sender,
        incoming_pdu.state_key.as_deref(),
        &incoming_pdu.content,
        auth_rules,
    )
    .await?;
    event_auth::auth_check(
        auth_rules,
        incoming_pdu,
        &async |event_id| {
            timeline::get_pdu(&event_id)
                .await
                .map(|e| e.into_inner())
                .map_err(|_| StateError::other("missing pdu in current state auth check"))
        },
        &async |k, s| {
            if let Some(pdu) = auth_events.get(&(k.clone(), s.to_string())).cloned() {
                return Ok(pdu.into_inner());
            }
            if auth_rules.room_create_event_id_as_room_id && k == StateEventType::RoomCreate {
                let pdu = crate::room::get_create(&incoming_pdu.room_id)
                    .await
                    .map_err(|_| StateError::other("missing create event"))?;
                if pdu.room_id != incoming_pdu.room_id {
                    Err(StateError::other("mismatched room id in create event"))
                } else {
                    Ok(pdu.into_inner().into_inner())
                }
            } else {
                Err(StateError::other(format!(
                    "missing current state event, event_type: {k}, state_key: {s}"
                )))
            }
        },
    )
    .await?;
    Ok(())
}

/// Returns Ok if the acl allows the server
pub async fn acl_check(server_name: &ServerName, room_id: &RoomId) -> AppResult<()> {
    let acl_event = match room::get_state(room_id, &StateEventType::RoomServerAcl, "", None).await {
        Ok(acl) => acl,
        Err(_) => return Ok(()),
    };

    let acl_event_content: RoomServerAclEventContent =
        match acl_event.get_content::<RoomServerAclEventContent>() {
            Ok(content) => content,
            Err(_) => {
                warn!("invalid ACL event");
                return Ok(());
            }
        };

    if acl_event_content.allow.is_empty() {
        // Ignore broken acl events
        return Ok(());
    }

    if acl_event_content.is_allowed(server_name) {
        Ok(())
    } else {
        info!(
            "server {} was denied by room ACL in {}",
            server_name, room_id
        );
        Err(MatrixError::forbidden("server was denied by room ACL", None).into())
    }
}

async fn validate_room_create_reference(
    room_id: &RoomId,
    incoming_pdu: &PduEvent,
    version_rules: &RoomVersionRules,
    auth_events: &HashMap<(StateEventType, String), SnPduEvent>,
    missing_auth_event_ids: &[OwnedEventId],
    staged: Option<&HashMap<OwnedEventId, PduEvent>>,
) -> AppResult<Option<String>> {
    let derived_create_id = if version_rules.authorization.room_create_event_id_as_room_id {
        EventId::parse(format!("${}", room_id.strip_sigil())).ok()
    } else {
        None
    };
    let known_create_id = if let Some(create) =
        derived_create_id.as_ref().and_then(|id| staged?.get(id))
        && create.event_ty == TimelineEventType::RoomCreate
    {
        Some(create.event_id.clone())
    } else {
        match crate::room::get_create(room_id).await {
            Ok(create) => Some(create.event_id.clone()),
            Err(_) => events::table
                .filter(events::room_id.eq(room_id))
                .filter(events::ty.eq("m.room.create"))
                .filter(events::state_key.eq(""))
                .filter(events::is_rejected.eq(false))
                .order_by(events::sn.asc())
                .select(events::id)
                .first::<OwnedEventId>(&mut crate::data::db())
                .await
                .optional()?,
        }
    };

    if incoming_pdu.event_ty == TimelineEventType::RoomCreate {
        if !incoming_pdu.auth_events.is_empty() {
            return Ok(Some(
                "m.room.create event must not have auth_events".to_owned(),
            ));
        }
        if version_rules.authorization.room_create_event_id_as_room_id
            && derived_create_id.as_ref() != Some(&incoming_pdu.event_id)
        {
            return Ok(Some(
                "incoming event refers to wrong create event".to_owned(),
            ));
        }
        if let Some(existing_create_id) = known_create_id
            && existing_create_id != incoming_pdu.event_id
        {
            return Ok(Some(
                "incoming event refers to wrong create event".to_owned(),
            ));
        }
        return Ok(None);
    }

    if version_rules.authorization.room_create_event_id_as_room_id {
        if auth_events.contains_key(&(StateEventType::RoomCreate, String::new()))
            || known_create_id
                .as_ref()
                .is_some_and(|cid| incoming_pdu.auth_events.contains(cid))
            || derived_create_id
                .as_ref()
                .is_some_and(|cid| incoming_pdu.auth_events.contains(cid))
        {
            return Ok(Some(
                "m.room.create must not be in auth_events for this room version".to_owned(),
            ));
        }
        return Ok(None);
    }

    match auth_events.get(&(StateEventType::RoomCreate, String::new())) {
        Some(auth_create) => {
            if let Some(expected_create_id) = &known_create_id
                && auth_create.event_id != *expected_create_id
            {
                return Ok(Some(
                    "incoming event refers to wrong create event".to_owned(),
                ));
            }
            Ok(None)
        }
        None => {
            if let Some(expected_create_id) = &known_create_id {
                if !incoming_pdu.auth_events.contains(expected_create_id) {
                    return Ok(Some(
                        "incoming event refers to wrong create event".to_owned(),
                    ));
                }
                Ok(None)
            } else if missing_auth_event_ids.is_empty() {
                Ok(Some(
                    "incoming event refers to wrong create event".to_owned(),
                ))
            } else {
                Ok(None)
            }
        }
    }
}

fn check_room_id(room_id: &RoomId, pdu: &PduEvent) -> AppResult<()> {
    if pdu.room_id != room_id {
        warn!("found event from room {} in room {}", pdu.room_id, room_id);
        return Err(MatrixError::invalid_param("Event has wrong room id").into());
    }
    Ok(())
}
