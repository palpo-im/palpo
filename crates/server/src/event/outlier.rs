use std::collections::HashMap;
use std::ops::{Deref, DerefMut};

use diesel::prelude::*;
use horme::RunQueryDsl;

use crate::core::events::TimelineEventType;
use crate::core::identifiers::*;
use crate::core::serde::{CanonicalJsonObject, RawJsonValue};
use crate::core::state::{Event, StateError};
use crate::core::{self, Seqnum, UnixMillis};
use crate::data::room::{DbEventData, NewDbEvent};
use crate::data::schema::*;
use crate::data::{connect, diesel_exists};
use crate::event::fetching::{
    MissingEventsRecovery, fetch_and_process_auth_chain, fetch_and_process_missing_events,
    fetch_and_process_missing_state, fetch_and_process_missing_state_by_ids,
};
use crate::event::handler::auth_check;
use crate::event::resolver::resolve_state_at_incoming;
use crate::event::{PduEvent, SnPduEvent, ensure_event_sn};
use crate::room::state::update_backward_extremities;
use crate::room::timeline;
use crate::utils::SeqnumQueueGuard;
use crate::{AppError, AppResult, MatrixError};

#[derive(Clone, Debug)]
pub struct OutlierPdu {
    pub pdu: PduEvent,
    pub json_data: CanonicalJsonObject,
    pub soft_failed: bool,
    /// The room's Policy Server (MSC4284) refused to vouch for this event.
    ///
    /// Kept apart from `soft_failed` because the DAG-recovery paths clear that flag once
    /// the event turns out to be well-formed and authorised, which a policy refusal has
    /// nothing to do with. It is folded in when the event is persisted, so no recovery
    /// path can promote a refused event to the timeline.
    pub policy_refused: bool,

    pub remote_server: OwnedServerName,
    pub room_id: OwnedRoomId,
    pub room_version: RoomVersionId,
    pub event_sn: Option<Seqnum>,
}

pub(crate) const POLICY_REFUSED_REASON: &str = "event refused by the room policy server";

fn rejection_reason_for_storage(
    rejection_reason: Option<String>,
    policy_refused: bool,
) -> Option<String> {
    rejection_reason.or_else(|| policy_refused.then(|| POLICY_REFUSED_REASON.to_owned()))
}

impl AsRef<PduEvent> for OutlierPdu {
    fn as_ref(&self) -> &PduEvent {
        &self.pdu
    }
}
impl AsMut<PduEvent> for OutlierPdu {
    fn as_mut(&mut self) -> &mut PduEvent {
        &mut self.pdu
    }
}
impl DerefMut for OutlierPdu {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.pdu
    }
}
impl Deref for OutlierPdu {
    type Target = PduEvent;

    fn deref(&self) -> &Self::Target {
        &self.pdu
    }
}

impl crate::core::state::Event for OutlierPdu {
    type Id = OwnedEventId;

    fn event_id(&self) -> &Self::Id {
        &self.event_id
    }

    fn room_id(&self) -> &RoomId {
        &self.room_id
    }

    fn sender(&self) -> &UserId {
        &self.sender
    }

    fn event_type(&self) -> &TimelineEventType {
        &self.event_ty
    }

    fn content(&self) -> &RawJsonValue {
        &self.content
    }

    fn origin_server_ts(&self) -> UnixMillis {
        self.origin_server_ts
    }

    fn state_key(&self) -> Option<&str> {
        self.state_key.as_deref()
    }

    fn prev_events(&self) -> &[Self::Id] {
        self.prev_events.deref()
    }

    fn auth_events(&self) -> &[Self::Id] {
        self.auth_events.deref()
    }

    fn redacts(&self) -> Option<&Self::Id> {
        self.redacts.as_ref()
    }

    fn rejected(&self) -> bool {
        self.pdu.rejected()
    }
}

impl OutlierPdu {
    pub async fn save_to_database(
        self,
        is_backfill: bool,
    ) -> AppResult<(SnPduEvent, CanonicalJsonObject, Option<SeqnumQueueGuard>)> {
        self.persist(is_backfill).await
    }

    /// Snapshot recovery may authorize a pending outlier, but must never
    /// replace a local redaction or turn a timeline event back into an outlier.
    pub(super) async fn save_for_snapshot(self) -> AppResult<()> {
        let room_id = self.room_id.clone();
        Self::save_snapshot_batch(&room_id, vec![self]).await
    }

    /// Persist a batch of verified `/state` snapshot outliers in a single
    /// database transaction so large auth chains do not incur thousands of
    /// sequential per-event commits.
    pub(super) async fn save_snapshot_batch(
        room_id: &RoomId,
        outliers: Vec<Self>,
    ) -> AppResult<()> {
        // Each bulk insert row binds 2 parameters; stay well below PostgreSQL's
        // 65,535-parameter limit per statement.
        const SNAPSHOT_BULK_INSERT_CHUNK_SIZE: usize = 10_000;

        if outliers.is_empty() {
            return Ok(());
        }
        let received_at = UnixMillis::now();
        let (guards, unauthorized) = connect()
            .transaction::<_, AppError, _>(async |conn| {
                let mut sn_map: HashMap<OwnedEventId, Seqnum> = HashMap::new();
                let mut guards: Vec<SeqnumQueueGuard> = Vec::new();
                let need_sn: Vec<OwnedEventId> = outliers
                    .iter()
                    .filter(|o| o.event_sn.is_none())
                    .map(|o| o.pdu.event_id.clone())
                    .collect();
                if !need_sn.is_empty() {
                    let existing = event_points::table
                        .filter(event_points::event_id.eq_any(&need_sn))
                        .select((event_points::event_id, event_points::event_sn))
                        .load::<(OwnedEventId, Seqnum)>(conn)
                        .await?;
                    for (id, sn) in existing {
                        sn_map.insert(id, sn);
                    }
                    let missing: Vec<_> = need_sn
                        .iter()
                        .filter(|id| !sn_map.contains_key(*id))
                        .collect();
                    if !missing.is_empty() {
                        for chunk in missing.chunks(SNAPSHOT_BULK_INSERT_CHUNK_SIZE) {
                            let rows: Vec<_> = chunk
                                .iter()
                                .map(|id| {
                                    (
                                        event_points::event_id.eq(*id),
                                        event_points::room_id.eq(room_id),
                                    )
                                })
                                .collect();
                            let inserted = diesel::insert_into(event_points::table)
                                .values(&rows)
                                .on_conflict_do_nothing()
                                .returning((event_points::event_id, event_points::event_sn))
                                .get_results::<(OwnedEventId, Seqnum)>(conn)
                                .await?;
                            for (id, sn) in inserted {
                                guards.push(crate::queue_seqnum(sn));
                                sn_map.insert(id, sn);
                            }
                        }
                        let still_missing: Vec<_> = need_sn
                            .iter()
                            .filter(|id| !sn_map.contains_key(*id))
                            .cloned()
                            .collect();
                        if !still_missing.is_empty() {
                            let raced = event_points::table
                                .filter(event_points::event_id.eq_any(&still_missing))
                                .select((event_points::event_id, event_points::event_sn))
                                .load::<(OwnedEventId, Seqnum)>(conn)
                                .await?;
                            for (id, sn) in raced {
                                sn_map.insert(id, sn);
                            }
                        }
                    }
                }

                let mut written_ids: Vec<OwnedEventId> = Vec::new();
                let mut unauthorized = false;
                for outlier in outliers {
                    let Self {
                        mut pdu,
                        json_data,
                        soft_failed,
                        policy_refused,
                        room_id: outlier_room_id,
                        event_sn,
                        ..
                    } = outlier;
                    let soft_failed = soft_failed || policy_refused;
                    pdu.rejection_reason =
                        rejection_reason_for_storage(pdu.rejection_reason, policy_refused);
                    if event_sn.is_some() {
                        if policy_refused {
                            diesel::update(events::table.filter(events::id.eq(&pdu.event_id)))
                                .set((
                                    events::is_rejected.eq(true),
                                    events::soft_failed.eq(true),
                                    events::rejection_reason.eq(&pdu.rejection_reason),
                                ))
                                .execute(conn)
                                .await?;
                            diesel::delete(
                                event_stickies::table
                                    .filter(event_stickies::event_id.eq(&pdu.event_id)),
                            )
                            .execute(conn)
                            .await?;
                        }
                        let (stored_rejected, stored_soft_failed, stored_reason) = events::table
                            .find(&pdu.event_id)
                            .select((
                                events::is_rejected,
                                events::soft_failed,
                                events::rejection_reason,
                            ))
                            .first::<(bool, bool, Option<String>)>(conn)
                            .await?;
                        if stored_rejected
                            || stored_soft_failed
                            || stored_reason.is_some()
                            || pdu.rejected()
                            || soft_failed
                        {
                            unauthorized = true;
                            break;
                        }
                        super::handler::remember_member_auth_with_conn(conn, &pdu, false).await?;
                        continue;
                    }
                    let event_sn = *sn_map
                        .get(&pdu.event_id)
                        .ok_or_else(|| AppError::internal("missing allocated event_sn"))?;
                    let is_rejected = pdu.rejected();
                    let effective_soft_failed = soft_failed || is_rejected;
                    let mut db_event = NewDbEvent::from_canonical_json_with_room_id(
                        &pdu.event_id,
                        event_sn,
                        &json_data,
                        true,
                        &outlier_room_id,
                    )?;
                    db_event.is_outlier = true;
                    db_event.soft_failed = effective_soft_failed;
                    db_event.is_rejected = is_rejected;
                    db_event.rejection_reason = pdu.rejection_reason.clone();
                    db_event.received_at = Some(received_at.0 as i64);

                    let inserted = diesel::insert_into(events::table)
                        .values(&db_event)
                        .on_conflict_do_nothing()
                        .execute(conn)
                        .await?;
                    if inserted == 0 {
                        // Conditional update also covers a concurrent insertion or
                        // promotion since the initial lookup. Preserve event_data,
                        // stream ordering, receipt time and derived metadata.
                        let pending = events::table
                            .find(&db_event.id)
                            .filter(events::room_id.eq(&outlier_room_id))
                            .filter(events::is_outlier.eq(true))
                            .filter(events::soft_failed.eq(true))
                            .filter(events::is_rejected.eq(false))
                            .filter(events::rejection_reason.is_null());
                        let changed = diesel::update(pending)
                            .set((
                                events::soft_failed.eq(effective_soft_failed),
                                events::is_rejected.eq(is_rejected),
                                events::rejection_reason.eq(&db_event.rejection_reason),
                            ))
                            .execute(conn)
                            .await?;
                        if changed != 0 && is_rejected {
                            diesel::delete(
                                event_stickies::table
                                    .filter(event_stickies::event_id.eq(&db_event.id)),
                            )
                            .execute(conn)
                            .await?;
                        }
                        // Recheck the durable verdict so a concurrent rejection of an
                        // auth-chain event stops staged descendants from being committed
                        // as authorized.
                        let (stored_rejected, stored_soft_failed, stored_reason) = events::table
                            .find(&db_event.id)
                            .select((
                                events::is_rejected,
                                events::soft_failed,
                                events::rejection_reason,
                            ))
                            .first::<(bool, bool, Option<String>)>(conn)
                            .await?;
                        if stored_rejected
                            || stored_soft_failed
                            || stored_reason.is_some()
                            || is_rejected
                            || effective_soft_failed
                        {
                            unauthorized = true;
                            break;
                        }
                        super::handler::remember_member_auth_with_conn(conn, &pdu, false).await?;
                        continue;
                    }

                    let internal_metadata = (pdu.event_ty == TimelineEventType::RoomMember
                        && !effective_soft_failed
                        && !is_rejected)
                        .then(|| serde_json::json!({"member_authorized": true}));
                    let event_data = DbEventData {
                        event_id: pdu.event_id.clone(),
                        event_sn,
                        room_id: pdu.room_id.clone(),
                        internal_metadata,
                        json_data: serde_json::to_value(&json_data)?,
                        format_version: None,
                    };
                    event_data.save_with_conn(conn).await?;
                    if !is_rejected {
                        crate::event::sticky::record_with_conn(conn, &pdu, event_sn, received_at)
                            .await?;
                    }
                    written_ids.push(pdu.event_id);
                    if is_rejected || effective_soft_failed {
                        unauthorized = true;
                        break;
                    }
                }

                if !written_ids.is_empty() {
                    for chunk in written_ids.chunks(SNAPSHOT_BULK_INSERT_CHUNK_SIZE) {
                        let rows: Vec<_> = chunk
                            .iter()
                            .map(|id| {
                                (
                                    event_backward_extremities::room_id.eq(room_id),
                                    event_backward_extremities::event_id.eq(id),
                                )
                            })
                            .collect();
                        diesel::insert_into(event_backward_extremities::table)
                            .values(&rows)
                            .on_conflict_do_nothing()
                            .execute(conn)
                            .await?;
                    }
                }
                Ok((guards, unauthorized))
            })
            .await?;
        drop(guards);
        if unauthorized {
            return Err(AppError::internal("unauthorized snapshot event"));
        }
        Ok(())
    }

    async fn persist(
        self,
        is_backfill: bool,
    ) -> AppResult<(SnPduEvent, CanonicalJsonObject, Option<SeqnumQueueGuard>)> {
        let Self {
            mut pdu,
            json_data,
            soft_failed,
            policy_refused,
            room_id,
            event_sn,
            ..
        } = self;
        let soft_failed = soft_failed || policy_refused;
        pdu.rejection_reason = rejection_reason_for_storage(pdu.rejection_reason, policy_refused);
        if let Some(event_sn) = event_sn {
            if policy_refused {
                // Existing outliers may be checked again after their auth arrives.
                // Persist the refusal as well as carrying it on the returned PDU.
                diesel::update(events::table.filter(events::id.eq(&pdu.event_id)))
                    .set((
                        events::is_rejected.eq(true),
                        events::soft_failed.eq(true),
                        events::rejection_reason.eq(&pdu.rejection_reason),
                    ))
                    .execute(&mut crate::data::db())
                    .await?;
                // A refused event is never promoted, so its sticky window can go too.
                diesel::delete(
                    event_stickies::table.filter(event_stickies::event_id.eq(&pdu.event_id)),
                )
                .execute(&mut crate::data::db())
                .await?;
            }
            return Ok((
                SnPduEvent {
                    pdu,
                    event_sn,
                    is_outlier: true,
                    soft_failed,
                    is_backfill,
                },
                json_data,
                None,
            ));
        }
        let (event_sn, event_guard) = ensure_event_sn(&room_id, &pdu.event_id).await?;
        let received_at = UnixMillis::now();
        let mut db_event = NewDbEvent::from_canonical_json_with_room_id(
            &pdu.event_id,
            event_sn,
            &json_data,
            is_backfill,
            &room_id,
        )?;
        db_event.is_outlier = true;
        db_event.soft_failed = soft_failed;
        db_event.is_rejected = pdu.rejected();
        db_event.rejection_reason = pdu.rejection_reason.clone();
        db_event.received_at = Some(received_at.0 as i64);
        let event_data = DbEventData {
            event_id: pdu.event_id.clone(),
            event_sn,
            room_id: pdu.room_id.clone(),
            internal_metadata: None,
            json_data: serde_json::to_value(&json_data)?,
            format_version: None,
        };
        // An outlier becomes queryable as soon as its JSON row commits. Keep metadata and
        // JSON together so feature-specific outlier indexes can share this transaction.
        let written = connect()
            .transaction::<_, AppError, _>(async |conn| {
                // Create the row before locking it so the lock below always has one to
                // take. A concurrent replay of the same event serialises against this
                // transaction either here, while the row is still uncommitted, or on the
                // lock once it is, so neither can merge onto a verdict it cannot see.
                let _inserted = diesel::insert_into(events::table)
                    .values(&db_event)
                    .on_conflict_do_nothing()
                    .execute(conn)
                    .await?;
                // A stored rejection is durable and a replay must never lift one. Auth
                // rejection follows from the event's immutable auth references, and an
                // MSC4284 refusal stays refused. A replay, however, carries no verdict of
                // its own whenever the DAG is momentarily incomplete: it leaves the event
                // unauthorised in `process_to_outlier_pdu`, which deliberately skips the
                // Policy Server request and so yields `policy_refused == false`. Letting
                // that overwrite the stored row would clear `is_rejected`, the only column
                // `timeline::stream` filters on, and hand a refused event to clients.
                let (was_rejected, stored_reason) = events::table
                    .find(&db_event.id)
                    .select((events::is_rejected, events::rejection_reason))
                    .for_update()
                    .first::<(bool, Option<String>)>(conn)
                    .await?;
                db_event.is_rejected |= was_rejected;
                // The first verdict wins; a later one can only supply a missing reason.
                db_event.rejection_reason = stored_reason.or(db_event.rejection_reason.take());
                // Both explicit rejection writers pair these columns, and the returned PDU
                // below reports the same. Keep the stored row from disagreeing with either.
                db_event.soft_failed |= db_event.is_rejected;
                // A re-saved outlier keeps its first receipt time; the sticky window must
                // be measured from that, not from this retransmission.
                let received_at = db_event
                    .save_with_conn(conn)
                    .await?
                    .and_then(|stored| u64::try_from(stored).ok())
                    .map_or(received_at, UnixMillis);
                event_data.save_with_conn(conn).await?;
                // A rejected event, including one the Policy Server refused, can never
                // reach the timeline, so it gets no sticky window.
                if !db_event.is_rejected {
                    crate::event::sticky::record_with_conn(conn, &pdu, event_sn, received_at)
                        .await?;
                }
                Ok(true)
            })
            .await?;
        // Report what was persisted rather than what this replay believed: a caller handed
        // a promoted PDU would append it to the timeline and undo the merge above.
        pdu.rejection_reason = db_event.rejection_reason;
        let soft_failed = soft_failed || db_event.is_rejected;
        let pdu = SnPduEvent {
            pdu,
            event_sn,
            is_outlier: true,
            soft_failed,
            is_backfill,
        };
        if written {
            update_backward_extremities(&pdu).await?;
        }
        Ok((pdu, json_data, event_guard))
    }

    /// Process a timeline PDU; internal import callers supply their context separately.
    pub async fn process_incoming(
        self,
        remote_server: &ServerName,
        is_backfill: bool,
    ) -> AppResult<(SnPduEvent, CanonicalJsonObject, Option<SeqnumQueueGuard>)> {
        self.process_incoming_with_context(remote_server, true, is_backfill)
            .await
    }

    pub(crate) async fn process_incoming_with_context(
        self,
        remote_server: &ServerName,
        is_timeline_event: bool,
        is_backfill: bool,
    ) -> AppResult<(SnPduEvent, CanonicalJsonObject, Option<SeqnumQueueGuard>)> {
        // A rejected event cannot become valid by fetching more predecessors:
        // event IDs and their auth references are immutable. Persist it without
        // issuing federation requests so later valid descendants can reconnect
        // to the last accepted state.
        if self.policy_refused || !self.soft_failed || self.rejected() {
            return self.save_to_database(is_backfill).await;
        }

        // Fetch any missing prev events doing all checks listed here starting at 1. These are
        // timeline events
        let recovery = fetch_and_process_missing_events(
            &self.remote_server,
            &self.room_id,
            &self.room_version,
            &self,
            is_backfill,
        )
        .await;
        self.finish_missing_events_recovery(remote_server, is_timeline_event, is_backfill, recovery)
            .await
    }

    async fn finish_missing_events_recovery(
        mut self,
        remote_server: &ServerName,
        is_timeline_event: bool,
        is_backfill: bool,
        recovery: AppResult<MissingEventsRecovery>,
    ) -> AppResult<(SnPduEvent, CanonicalJsonObject, Option<SeqnumQueueGuard>)> {
        let recovery = match recovery {
            Ok(recovery) => recovery,
            Err(e) => {
                if matches!(
                    e,
                    AppError::Data(_) | AppError::Diesel(_) | AppError::Pool(_)
                ) {
                    return Err(e);
                }
                if matches!(
                    &e,
                    AppError::Matrix(MatrixError {
                        kind: core::error::ErrorKind::BadJson,
                        ..
                    })
                ) {
                    self.rejection_reason = Some(format!("bad prev events: {}", e));
                    let _state_lock = crate::room::lock_state(&self.room_id).await;
                    return self.save_to_database(is_backfill).await;
                }
                self.soft_failed = true;
                MissingEventsRecovery::Incomplete
            }
        };
        if is_timeline_event
            && !is_backfill
            && recovery == MissingEventsRecovery::Incomplete
            && resolve_state_at_incoming(
                &self.pdu,
                &crate::room::get_version_rules(&self.room_version)?,
            )
            .await?
            .is_none()
        {
            // Do not turn an empty/partial get_missing_events result into
            // unsolicited /state requests or a published child. No verdict is
            // persisted: a later complete recovery can retry this live PDU.
            return Err(salvo::http::StatusError::service_unavailable()
                .brief("Missing predecessors could not be recovered")
                .into());
        }

        // PendingState permits recovery, not authorization: leave soft_failed
        // set so the existing pulled and timeline auth/state checks still run.
        self.process_pulled(remote_server, is_backfill).await
    }

    async fn any_auth_event_rejected(&self) -> AppResult<bool> {
        let query = events::table
            .filter(events::id.eq_any(&self.pdu.auth_events))
            .filter(events::is_rejected.eq(true));
        Ok(diesel_exists!(query, &mut crate::data::db())?)
    }
    pub async fn process_pulled(
        mut self,
        _remote_server: &ServerName,
        is_backfill: bool,
    ) -> AppResult<(SnPduEvent, CanonicalJsonObject, Option<SeqnumQueueGuard>)> {
        let version_rules = crate::room::get_version_rules(&self.room_version)?;

        if self.policy_refused || !self.soft_failed || self.rejected() {
            return self.save_to_database(is_backfill).await;
        }

        if self.any_auth_event_rejected().await?
            && let Err(e) = fetch_and_process_auth_chain(
                &self.remote_server,
                &self.room_id,
                &self.room_version,
                &self.pdu.event_id,
            )
            .await
        {
            if let AppError::HttpStatus(_) = e {
                self.soft_failed = true;
            } else {
                self.rejection_reason = Some("one or more auth events are rejected".to_string());
            }
            return self.save_to_database(is_backfill).await;
        }
        let (_prev_events, missing_prev_event_ids) =
            timeline::get_may_missing_pdus(&self.room_id, &self.pdu.prev_events).await?;

        if !missing_prev_event_ids.is_empty() {
            for event_id in &missing_prev_event_ids {
                let missing_events = match fetch_and_process_missing_state_by_ids(
                    &self.remote_server,
                    &self.room_id,
                    &self.room_version,
                    event_id,
                )
                .await
                {
                    Ok(missing_events) => {
                        self.soft_failed = !missing_events.is_empty();
                        missing_events
                    }
                    Err(e) => {
                        if let AppError::Matrix(MatrixError { ref kind, .. }) = e {
                            if *kind == core::error::ErrorKind::BadJson {
                                self.rejection_reason =
                                    Some(format!("failed to bad prev events: {}", e));
                            } else {
                                self.soft_failed = true;
                            }
                        } else {
                            self.soft_failed = true;
                        }
                        vec![]
                    }
                };
                if !missing_events.is_empty() {
                    for event_id in &missing_events {
                        if let Err(e) = fetch_and_process_auth_chain(
                            &self.remote_server,
                            &self.room_id,
                            &self.room_version,
                            event_id,
                        )
                        .await
                        {
                            warn!("error fetching auth chain for {}: {}", event_id, e);
                        }
                    }
                }
            }
        }

        if self.pdu.rejection_reason.is_none() {
            let state_at_incoming_event = if let Some(state_at_incoming_event) =
                resolve_state_at_incoming(&self.pdu, &version_rules).await?
            {
                Some(state_at_incoming_event)
            } else {
                if missing_prev_event_ids.is_empty() {
                    fetch_and_process_missing_state(
                        &self.remote_server,
                        &self.room_id,
                        &self.room_version,
                        &self.pdu.event_id,
                    )
                    .await
                    .ok()
                    .map(|r| r.state_events)
                } else {
                    None
                }
            };
            if let Err(e) =
                auth_check(&self.pdu, &version_rules, state_at_incoming_event.as_ref()).await
            {
                match e {
                    AppError::State(
                        StateError::Forbidden(brief) | StateError::AuthEvent(brief),
                    ) => {
                        self.pdu.rejection_reason = Some(brief);
                    }
                    _ => {
                        self.soft_failed = true;
                    }
                }
            } else {
                self.soft_failed = false;
                self.policy_refused = !crate::room::policy::is_event_allowed(
                    &self.room_id,
                    &mut self.json_data,
                    &version_rules,
                )
                .await;
            }
        }
        self.save_to_database(is_backfill).await
    }
}

#[cfg(test)]
#[path = "missing_events_tests.rs"]
mod missing_events_tests;

#[cfg(test)]
mod tests {
    use super::{POLICY_REFUSED_REASON, rejection_reason_for_storage};

    #[test]
    fn policy_refusal_is_persisted_as_a_rejection() {
        assert_eq!(
            rejection_reason_for_storage(None, true).as_deref(),
            Some(POLICY_REFUSED_REASON)
        );
        assert_eq!(
            rejection_reason_for_storage(Some("auth rejected".to_owned()), true).as_deref(),
            Some("auth rejected")
        );
        assert_eq!(rejection_reason_for_storage(None, false), None);
    }
}
