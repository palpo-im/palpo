use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::core::client::room::IncludeThreads;
use crate::core::events::relation::BundledThread;
use crate::core::identifiers::*;
use crate::core::serde::CanonicalJsonValue;
use crate::data::room::DbThread;
use crate::room::timeline;
use crate::{AppResult, MatrixError, SnPduEvent, data};

mod pagination;
#[cfg(feature = "unstable-msc4360")]
pub(crate) mod updates;

const THREAD_SCAN_BUDGET: usize = 512;
const THREAD_SCAN_BATCH: usize = 128;

#[derive(Serialize, Deserialize)]
pub(crate) struct ThreadCursor {
    room_id: OwnedRoomId,
    last_sn: i64,
    pub(crate) event_id: OwnedEventId,
}

impl ThreadCursor {
    fn parse(token: &str, room_id: &RoomId) -> Result<Self, MatrixError> {
        let invalid = || MatrixError::invalid_param("Invalid thread pagination token.");
        if token.len() > 4096 {
            return Err(invalid());
        }
        let bytes = URL_SAFE_NO_PAD
            .decode(token.strip_prefix("t1.").ok_or_else(invalid)?)
            .map_err(|_| invalid())?;
        let cursor: Self = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        if cursor.room_id != room_id || cursor.last_sn < 0 {
            return Err(invalid());
        }
        Ok(cursor)
    }

    #[cfg(test)]
    fn encode(&self) -> String {
        format!(
            "t1.{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(self).expect("thread cursor serializes"))
        )
    }
}

pub(crate) async fn parse_cursor(
    token: &str,
    room: &RoomId,
    user: &UserId,
    include: &IncludeThreads,
) -> AppResult<ThreadCursor> {
    if token.starts_with("t2.") {
        return pagination::decode(token, room, user, include);
    }
    let cursor = ThreadCursor::parse(token, room)?;
    let root = match timeline::get_pdu(&cursor.event_id).await {
        Ok(pdu) => pdu,
        Err(error) if error.is_not_found() => return Err(pagination::invalid()),
        Err(error) => return Err(error),
    };
    if root.room_id != room || !root.user_can_see(user).await? {
        return Err(pagination::invalid());
    }
    // Legacy tokens contain a visible anchor and its activity at issuance. A
    // later reply may have moved threads.last_sn, so validate the historical
    // activity by its indexed sequence rather than comparing mutable state.
    let activity_id = {
        use diesel::prelude::*;
        use horme::{OptionalExtension as _, RunQueryDsl};

        use crate::data::schema::event_points;

        // Match the existing (room_id, event_sn) index. An attacker-chosen
        // legacy position must not cause a scan of the global event stream.
        event_points::table
            .filter(event_points::room_id.eq(room))
            .filter(event_points::event_sn.eq(cursor.last_sn))
            .select(event_points::event_id)
            .first::<OwnedEventId>(&mut crate::data::db())
            .await
            .optional()?
    }
    .ok_or_else(pagination::invalid)?;
    let activity = match timeline::get_pdu(&activity_id).await {
        Ok(pdu) => pdu,
        Err(error) if error.is_not_found() => return Err(pagination::invalid()),
        Err(error) => return Err(error),
    };
    let content: serde_json::Value = serde_json::from_str(activity.content.get())?;
    if activity.room_id != room
        || (activity.event_id != root.event_id
            && !(content["m.relates_to"]["rel_type"] == "m.thread"
                && content["m.relates_to"]["event_id"] == root.event_id.as_str()))
    {
        return Err(pagination::invalid());
    }
    Ok(cursor)
}

pub async fn get_threads(
    room_id: &RoomId,
    user_id: &UserId,
    include: &IncludeThreads,
    limit: i64,
    from_token: Option<&str>,
) -> AppResult<(Vec<(OwnedEventId, SnPduEvent)>, Option<String>)> {
    if !(1..=100).contains(&limit) {
        return Err(MatrixError::invalid_param("Thread limit must be between 1 and 100.").into());
    }
    let cursor = if let Some(token) = from_token {
        Some(parse_cursor(token, room_id, user_id, include).await?)
    } else {
        None
    };
    let mut scan_cursor = cursor;
    let mut visible = Vec::with_capacity((limit + 1) as usize);
    let mut examined = 0;
    let mut exhausted = false;
    // A private room may have arbitrarily many invisible roots. Bound the total
    // visibility work, not just each query, and encrypt internal continuation.
    'scan: while examined < THREAD_SCAN_BUDGET {
        let batch_limit = THREAD_SCAN_BATCH.min(THREAD_SCAN_BUDGET - examined);
        let items = data::room::list_threads(
            room_id,
            scan_cursor.as_ref().map(|c| (c.last_sn, &*c.event_id)),
            batch_limit as i64,
            matches!(include, IncludeThreads::Participated).then_some(user_id),
        )
        .await?;
        let last_batch = items.len() < batch_limit;
        for (event_id, last_sn) in items {
            examined += 1;
            scan_cursor = Some(ThreadCursor {
                room_id: room_id.to_owned(),
                last_sn,
                event_id: event_id.clone(),
            });
            let mut pdu = timeline::get_pdu(&event_id).await?;
            if !pdu.user_can_see(user_id).await? {
                continue;
            }
            pdu.load_thread_summary_for(user_id).await;
            visible.push((event_id, last_sn, pdu));
            if visible.len() as i64 > limit {
                break 'scan;
            }
        }
        if last_batch {
            exhausted = true;
            break;
        }
    }
    let has_more = visible.len() as i64 > limit;
    visible.truncate(limit as usize);
    let next_cursor = if has_more {
        // Restart after the last RETURNED visible root, not after lookahead.
        // Otherwise the next page would lose that unreturned visible event.
        visible.last().map(|(event_id, last_sn, _)| ThreadCursor {
            room_id: room_id.to_owned(),
            last_sn: *last_sn,
            event_id: event_id.clone(),
        })
    } else if !exhausted {
        scan_cursor
    } else {
        None
    };
    let next_token = next_cursor
        .map(|cursor| pagination::encode(cursor, room_id, user_id, include))
        .transpose()?;
    let events = visible
        .into_iter()
        .map(|(event_id, _, pdu)| (event_id, pdu))
        .collect();
    Ok((events, next_token))
}

pub async fn add_to_thread(thread_id: &EventId, pdu: &SnPduEvent) -> AppResult<()> {
    let (root_pdu, mut root_pdu_json) = timeline::get_pdu_and_data(thread_id).await?;
    // A relation holds within one room: an event of another room is no reply in this thread.
    if root_pdu.room_id != pdu.room_id {
        return Ok(());
    }

    if let CanonicalJsonValue::Object(unsigned) = root_pdu_json
        .entry("unsigned".to_owned())
        .or_insert_with(|| CanonicalJsonValue::Object(Default::default()))
    {
        if let Some(mut relations) = unsigned
            .get("m.relations")
            .and_then(|r| r.as_object())
            .and_then(|r| r.get("m.thread"))
            .and_then(|relations| {
                serde_json::from_value::<BundledThread>(relations.clone().into()).ok()
            })
        {
            // Thread already existed
            relations.count += 1;
            relations.latest_event = pdu.to_message_like_event_without_transaction_id();

            let content = serde_json::to_value(relations).expect("to_value always works");

            unsigned.insert(
                "m.relations".to_owned(),
                json!({ "m.thread": content })
                    .try_into()
                    .expect("thread is valid json"),
            );
        } else {
            // New thread
            let relations = BundledThread {
                latest_event: pdu.to_message_like_event_without_transaction_id(),
                count: 1,
                // This shared bundle is recipient-neutral. Serialization fills
                // the authenticated user's participation from trusted relations.
                current_user_participated: false,
            };

            let content = serde_json::to_value(relations).expect("to_value always works");

            unsigned.insert(
                "m.relations".to_owned(),
                json!({ "m.thread": content })
                    .try_into()
                    .expect("thread is valid json"),
            );
        }

        timeline::replace_pdu(thread_id, &root_pdu_json).await?;
    }

    data::room::set_event_thread_id(&pdu.event_id, thread_id).await?;

    data::room::upsert_thread(DbThread {
        event_id: root_pdu.event_id.clone(),
        event_sn: root_pdu.event_sn,
        room_id: root_pdu.room_id.clone(),
        last_id: pdu.event_id.clone(),
        last_sn: pdu.event_sn,
    })
    .await?;
    Ok(())
}

/// Prepare updated thread-root `event_datas` payloads when `redacted_pdu` is embedded
/// in a thread root's persisted `unsigned.m.relations.m.thread.latest_event`.
pub(crate) async fn prepare_scrubbed_thread_roots(
    redacted_pdu: &SnPduEvent,
) -> AppResult<Vec<(OwnedEventId, serde_json::Value)>> {
    use std::collections::BTreeSet;

    use diesel::prelude::*;
    use horme::{OptionalExtension as _, RunQueryDsl};

    use crate::core::serde::to_canonical_object;
    use crate::data::schema::{event_datas, event_points, event_relations, threads};

    let mut candidate_roots = BTreeSet::new();
    if let Some(Some(root_id)) = event_points::table
        .find(&redacted_pdu.event_id)
        .select(event_points::thread_id)
        .first::<Option<OwnedEventId>>(&mut data::db())
        .await
        .optional()?
    {
        candidate_roots.insert(root_id);
    }
    for root_id in threads::table
        .filter(threads::room_id.eq(&redacted_pdu.room_id))
        .filter(threads::last_id.eq(&redacted_pdu.event_id))
        .select(threads::event_id)
        .load::<OwnedEventId>(&mut data::db())
        .await?
    {
        candidate_roots.insert(root_id);
    }
    for root_id in event_relations::table
        .filter(event_relations::room_id.eq(&redacted_pdu.room_id))
        .filter(event_relations::child_id.eq(&redacted_pdu.event_id))
        .filter(event_relations::rel_type.eq("m.thread"))
        .select(event_relations::event_id)
        .load::<OwnedEventId>(&mut data::db())
        .await?
    {
        candidate_roots.insert(root_id);
    }

    if candidate_roots.is_empty() {
        return Ok(Vec::new());
    }

    let scrubbed_latest: serde_json::Value = serde_json::from_str(
        redacted_pdu
            .to_message_like_event_without_transaction_id()
            .as_str(),
    )?;
    let mut updates = Vec::new();
    for root_id in candidate_roots {
        let Some((room_id, mut root_json)) = event_datas::table
            .filter(event_datas::event_id.eq(&root_id))
            .select((event_datas::room_id, event_datas::json_data))
            .first::<(OwnedRoomId, serde_json::Value)>(&mut data::db())
            .await
            .optional()?
        else {
            continue;
        };
        if room_id != redacted_pdu.room_id {
            continue;
        }
        let matches_latest = root_json
            .pointer("/unsigned/m.relations/m.thread/latest_event/event_id")
            .and_then(|v| v.as_str())
            == Some(redacted_pdu.event_id.as_str());
        if !matches_latest {
            continue;
        }
        root_json["unsigned"]["m.relations"]["m.thread"]["latest_event"] = scrubbed_latest.clone();
        let canonical = to_canonical_object(&root_json)
            .map(|obj| serde_json::to_value(obj).expect("CanonicalJsonObject serializes"))
            .unwrap_or(root_json);
        updates.push((root_id, canonical));
    }
    Ok(updates)
}

/// Collect thread roots in `room_id` that reference `expired_event_id` before its
/// relation and thread-point rows are cleared by message retention.
#[cfg(feature = "unstable-msc1763")]
pub(crate) async fn collect_affected_thread_roots_with_conn(
    conn: &mut diesel_async::AsyncPgConnection,
    room_id: &RoomId,
    expired_event_id: &EventId,
) -> AppResult<std::collections::BTreeSet<OwnedEventId>> {
    use std::collections::BTreeSet;

    use diesel::prelude::*;
    use horme::{OptionalExtension as _, RunQueryDsl};

    use crate::data::schema::{event_points, event_relations, threads};

    let mut candidate_roots = BTreeSet::new();
    if let Some(Some(root_id)) = event_points::table
        .find(expired_event_id)
        .select(event_points::thread_id)
        .first::<Option<OwnedEventId>>(conn)
        .await
        .optional()?
    {
        candidate_roots.insert(root_id);
    }
    for root_id in threads::table
        .filter(threads::room_id.eq(room_id))
        .filter(threads::last_id.eq(expired_event_id))
        .select(threads::event_id)
        .load::<OwnedEventId>(conn)
        .await?
    {
        candidate_roots.insert(root_id);
    }
    for root_id in event_relations::table
        .filter(event_relations::room_id.eq(room_id))
        .filter(event_relations::child_id.eq(expired_event_id))
        .filter(event_relations::rel_type.eq("m.thread"))
        .select(event_relations::event_id)
        .load::<OwnedEventId>(conn)
        .await?
    {
        candidate_roots.insert(root_id);
    }

    diesel::update(event_points::table.find(expired_event_id))
        .set(event_points::thread_id.eq(None::<OwnedEventId>))
        .execute(conn)
        .await?;

    Ok(candidate_roots)
}

/// Recompute affected thread roots' `threads` index rows and persisted
/// `unsigned.m.relations.m.thread` bundles after an expired reply's `event_relations`
/// have been removed inside the retention transaction.
#[cfg(feature = "unstable-msc1763")]
pub(crate) async fn refresh_thread_roots_after_expiry_with_conn(
    conn: &mut diesel_async::AsyncPgConnection,
    room_id: &RoomId,
    expired_event_id: &EventId,
    candidate_roots: std::collections::BTreeSet<OwnedEventId>,
    cutoff_ts: Option<u64>,
) -> AppResult<()> {
    use std::collections::HashSet;

    use diesel::prelude::*;
    use horme::{OptionalExtension as _, RunQueryDsl};

    use crate::AppError;
    use crate::core::UnixMillis;
    use crate::core::serde::to_canonical_object;
    use crate::data::schema::{
        event_datas, event_forward_extremities, event_relations, events, threads,
    };

    if candidate_roots.is_empty() {
        return Ok(());
    }

    #[derive(QueryableByName)]
    struct RootExpired {
        #[diesel(sql_type = diesel::sql_types::Bool)]
        expired: bool,
    }

    let forward_tips: HashSet<OwnedEventId> = if cutoff_ts.is_some() {
        event_forward_extremities::table
            .filter(event_forward_extremities::room_id.eq(room_id))
            .select(event_forward_extremities::event_id)
            .load::<OwnedEventId>(conn)
            .await?
            .into_iter()
            .collect()
    } else {
        HashSet::new()
    };

    for root_id in candidate_roots {
        if root_id.as_str() == expired_event_id.as_str() {
            continue;
        }
        let surviving_candidates = event_relations::table
            .inner_join(
                events::table.on(events::id
                    .eq(event_relations::child_id)
                    .and(events::room_id.eq(event_relations::room_id))),
            )
            .filter(event_relations::room_id.eq(room_id))
            .filter(event_relations::event_id.eq(&root_id))
            .filter(event_relations::rel_type.eq("m.thread"))
            .filter(events::is_outlier.eq(false))
            .filter(events::soft_failed.eq(false))
            .filter(events::is_rejected.eq(false))
            .filter(diesel::dsl::sql::<diesel::sql_types::Bool>(
                "NOT EXISTS (SELECT 1 FROM event_retention_expired WHERE event_retention_expired.event_id = event_relations.child_id)",
            ))
            .order_by(event_relations::child_sn.desc())
            .select((
                event_relations::child_id,
                event_relations::child_sn,
                events::origin_server_ts,
                events::stream_ordering,
            ))
            .load::<(OwnedEventId, i64, UnixMillis, i64)>(conn)
            .await?;

        let surviving: Vec<(OwnedEventId, i64, i64)> = surviving_candidates
            .into_iter()
            .filter(|(cid, _, ts, _)| {
                cutoff_ts.is_none_or(|c| ts.get() > c || forward_tips.contains(cid))
            })
            .map(|(cid, csn, _, stream_ord)| (cid, csn, stream_ord))
            .collect();

        let root_is_expired = diesel::sql_query(
            "SELECT EXISTS(SELECT 1 FROM event_retention_expired WHERE event_id = $1) AS expired",
        )
        .bind::<diesel::sql_types::Text, _>(root_id.as_str())
        .get_result::<RootExpired>(conn)
        .await?
        .expired;

        if let Some((latest_id, latest_sn, latest_stream_ord)) = surviving.first() {
            if let Some(root_sn) = events::table
                .find(&root_id)
                .select(events::sn)
                .first::<i64>(conn)
                .await
                .optional()?
            {
                diesel::insert_into(threads::table)
                    .values(DbThread {
                        event_id: root_id.clone(),
                        event_sn: root_sn,
                        room_id: room_id.to_owned(),
                        last_id: latest_id.clone(),
                        last_sn: *latest_sn,
                    })
                    .on_conflict(threads::event_id)
                    .do_update()
                    .set((
                        threads::last_id.eq(latest_id),
                        threads::last_sn.eq(*latest_sn),
                    ))
                    .execute(conn)
                    .await?;
            }

            if !root_is_expired
                && let Some((root_room_id, mut root_json)) = event_datas::table
                    .filter(event_datas::event_id.eq(&root_id))
                    .select((event_datas::room_id, event_datas::json_data))
                    .first::<(OwnedRoomId, serde_json::Value)>(conn)
                    .await
                    .optional()?
                && root_room_id.as_str() == room_id.as_str()
                && let Some(latest_json) = event_datas::table
                    .filter(event_datas::event_id.eq(latest_id))
                    .select(event_datas::json_data)
                    .first::<serde_json::Value>(conn)
                    .await
                    .optional()?
            {
                let latest_pdu = SnPduEvent::from_json_value(
                    room_id,
                    latest_id,
                    *latest_sn,
                    latest_json,
                    false,
                    false,
                    *latest_stream_ord < 0,
                )
                .map_err(|_| AppError::internal("invalid surviving thread reply pdu in db"))?;
                let bundled = BundledThread {
                    latest_event: latest_pdu.to_message_like_event_without_transaction_id(),
                    count: surviving.len() as u64,
                    current_user_participated: false,
                };
                let bundled_val =
                    serde_json::to_value(bundled).expect("BundledThread always serializes");
                if !root_json["unsigned"].is_object() {
                    root_json["unsigned"] = json!({});
                }
                if !root_json["unsigned"]["m.relations"].is_object() {
                    root_json["unsigned"]["m.relations"] = json!({});
                }
                root_json["unsigned"]["m.relations"]["m.thread"] = bundled_val;
                let canonical = to_canonical_object(&root_json)
                    .map(|obj| serde_json::to_value(obj).expect("CanonicalJsonObject serializes"))
                    .unwrap_or(root_json);
                diesel::update(event_datas::table.filter(event_datas::event_id.eq(&root_id)))
                    .set(event_datas::json_data.eq(canonical))
                    .execute(conn)
                    .await?;
            }
        } else {
            diesel::delete(
                threads::table
                    .filter(threads::room_id.eq(room_id))
                    .filter(threads::event_id.eq(&root_id)),
            )
            .execute(conn)
            .await?;

            if !root_is_expired
                && let Some((root_room_id, mut root_json)) = event_datas::table
                    .filter(event_datas::event_id.eq(&root_id))
                    .select((event_datas::room_id, event_datas::json_data))
                    .first::<(OwnedRoomId, serde_json::Value)>(conn)
                    .await
                    .optional()?
                && root_room_id.as_str() == room_id.as_str()
            {
                let mut changed = false;
                if let Some(unsigned_obj) = root_json
                    .get_mut("unsigned")
                    .and_then(|u| u.as_object_mut())
                {
                    let remove_relations = if let Some(relations_obj) = unsigned_obj
                        .get_mut("m.relations")
                        .and_then(|r| r.as_object_mut())
                    {
                        if relations_obj.remove("m.thread").is_some() {
                            changed = true;
                        }
                        relations_obj.is_empty()
                    } else {
                        false
                    };
                    if remove_relations {
                        unsigned_obj.remove("m.relations");
                    }
                    if unsigned_obj.is_empty()
                        && let Some(top_obj) = root_json.as_object_mut()
                    {
                        top_obj.remove("unsigned");
                    }
                }
                if changed {
                    let canonical = to_canonical_object(&root_json)
                        .map(|obj| {
                            serde_json::to_value(obj).expect("CanonicalJsonObject serializes")
                        })
                        .unwrap_or(root_json);
                    diesel::update(event_datas::table.filter(event_datas::event_id.eq(&root_id)))
                        .set(event_datas::json_data.eq(canonical))
                        .execute(conn)
                        .await?;
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod pagination_tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn thread_cursors_validate_version_room_and_position() {
        let room = crate::core::room_id!("!thread:example.test");
        let cursor = ThreadCursor {
            room_id: room.to_owned(),
            last_sn: 100,
            event_id: crate::core::event_id!("$root").to_owned(),
        };
        let decoded = ThreadCursor::parse(&cursor.encode(), room).unwrap();
        assert_eq!(decoded.last_sn, 100);
        assert_eq!(decoded.event_id, cursor.event_id);
        assert!(
            ThreadCursor::parse(
                &cursor.encode(),
                crate::core::room_id!("!other:example.test")
            )
            .is_err()
        );
        for token in ["99", "t2.invalid", "t1.???", "t1.e30"] {
            assert!(ThreadCursor::parse(token, room).is_err());
        }
        let negative = ThreadCursor {
            last_sn: -1,
            ..cursor
        };
        assert!(ThreadCursor::parse(&negative.encode(), room).is_err());
    }

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_thread_activity_pagination_has_no_gaps_or_duplicates() {
        crate::test_database::init();
        let room = crate::core::room_id!("!thread-pagination:example.test");
        let fixtures = [
            ("$oldest-root", 10, 100),
            ("$middle-root", 20, 90),
            ("$newest-root", 30, 80),
            ("$tie-z", 40, 80),
        ];
        for (root, event_sn, last_sn) in fixtures {
            let event_id = EventId::parse(root).unwrap();
            data::room::upsert_thread(DbThread {
                event_id: event_id.clone(),
                event_sn,
                room_id: room.to_owned(),
                last_id: EventId::parse(format!("$reply{last_sn}-{event_sn}")).unwrap(),
                last_sn,
            })
            .await
            .unwrap();
        }
        let mut token: Option<String> = None;
        let mut seen = Vec::new();
        loop {
            let cursor = token
                .as_deref()
                .map(|token| ThreadCursor::parse(token, room).unwrap());
            let page = data::room::list_threads(
                room,
                cursor.as_ref().map(|c| (c.last_sn, &*c.event_id)),
                1,
                None,
            )
            .await
            .unwrap();
            let Some((id, last_sn)) = page.first() else {
                break;
            };
            seen.push(id.to_string());
            token = Some(
                ThreadCursor {
                    room_id: room.to_owned(),
                    event_id: id.clone(),
                    last_sn: *last_sn,
                }
                .encode(),
            );
            if seen.len() == 1 {
                // A new reply in an already returned thread must not make it
                // reappear when the client follows its previous cursor.
                data::room::upsert_thread(DbThread {
                    event_id: id.clone(),
                    event_sn: 10,
                    room_id: room.to_owned(),
                    last_id: crate::core::event_id!("$new-reply").to_owned(),
                    last_sn: 110,
                })
                .await
                .unwrap();
            }
            assert!(
                seen.len() <= fixtures.len(),
                "pagination does not terminate"
            );
        }
        assert_eq!(
            seen,
            ["$oldest-root", "$middle-root", "$tie-z", "$newest-root"]
        );
        assert_eq!(seen.iter().collect::<HashSet<_>>().len(), fixtures.len());
    }
}
