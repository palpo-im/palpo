//! Cursor-based MSC4360 pagination over a fixed publication interval.
use std::collections::{BTreeMap, BTreeSet};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use diesel::prelude::*;
use diesel::sql_types::{Array, BigInt, Bool, Text};
use horme::RunQueryDsl;
use ring::hmac;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::core::client::thread_updates::{
    PaginatedThreadUpdate, ThreadUpdatesReqArgs, ThreadUpdatesResBody,
};
use crate::core::identifiers::*;
use crate::core::serde::RawJson;
use crate::event::{BatchToken, SyncPosition};
use crate::{AppResult, MatrixError, SnPduEvent, data, room};

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Window {
    upper: i64,
    lower: i64,
    before: i64,
}

fn invalid() -> MatrixError {
    MatrixError::invalid_param("Invalid thread update position")
}

fn signing_key() -> hmac::Key {
    hmac::Key::new(
        hmac::HMAC_SHA256,
        &*crate::config::keypair().derive_secret(b"palpo/thread-updates/v1"),
    )
}

fn encode(w: Window, user: &UserId, device: &DeviceId) -> AppResult<String> {
    let bytes = serde_json::to_vec(&(user, device, w))?;
    let sig = hmac::sign(&signing_key(), &bytes);
    Ok(format!(
        "u1.{}.{}",
        URL_SAFE_NO_PAD.encode(bytes),
        URL_SAFE_NO_PAD.encode(sig)
    ))
}
fn decode(token: &str, user: &UserId, device: &DeviceId) -> AppResult<Window> {
    if token.len() > 2048 {
        return Err(invalid().into());
    }
    let (value, sig) = token
        .strip_prefix("u1.")
        .and_then(|s| s.split_once('.'))
        .ok_or_else(invalid)?;
    let value = URL_SAFE_NO_PAD.decode(value).map_err(|_| invalid())?;
    let sig = URL_SAFE_NO_PAD.decode(sig).map_err(|_| invalid())?;
    hmac::verify(&signing_key(), &value, &sig).map_err(|_| invalid())?;
    let (owner, dev, w): (OwnedUserId, OwnedDeviceId, Window) =
        serde_json::from_slice(&value).map_err(|_| invalid())?;
    if owner != user || dev != device {
        return Err(invalid().into());
    }
    Ok(w)
}

fn lower(token: &str) -> AppResult<i64> {
    if let Ok(BatchToken::Publication { stream_ordering }) = token.parse()
        && stream_ordering >= 0
    {
        return Ok(stream_ordering);
    }
    let legacy: SyncPosition = token.parse().map_err(|_| invalid())?;
    if legacy.event_sn < 0 {
        return Err(invalid().into());
    }
    Ok(legacy.event_sn)
}

#[derive(QueryableByName)]
struct Change {
    #[diesel(sql_type=Text)]
    root_id: OwnedEventId,
    #[diesel(sql_type=Text)]
    room_id: OwnedRoomId,
    #[diesel(sql_type=BigInt)]
    published_sn: i64,
}

#[derive(QueryableByName)]
struct Activity {
    #[diesel(sql_type=Text)]
    event_id: OwnedEventId,
    #[diesel(sql_type=BigInt)]
    published_sn: i64,

    #[diesel(sql_type=Bool)]
    direct_reply: bool,
}

async fn visible(id: &EventId, room: &RoomId, user: &UserId) -> AppResult<Option<SnPduEvent>> {
    let pdu = match room::timeline::get_pdu(id).await {
        Ok(pdu) => pdu,
        Err(e) if e.is_not_found() => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok((pdu.room_id == room
        && !pdu.is_outlier
        && !pdu.soft_failed
        && pdu.user_can_see(user).await?
        && !crate::event::is_ignored_sender_pdu(&pdu, user).await)
        .then_some(pdu))
}

async fn render(
    change: &Change,
    w: Window,
    user: &UserId,
    device: &DeviceId,
    delivered: Option<&BTreeSet<OwnedEventId>>,
) -> AppResult<Option<(i64, PaginatedThreadUpdate)>> {
    let Some(root) = visible(&change.root_id, &change.room_id, user).await? else {
        return Ok(None);
    };
    let mut newest = None;
    let mut missing = false;
    let mut latest_reply = None;
    let mut reply_count = 0u64;
    let mut participated = root.sender == user;
    let mut missed = 0;
    let mut latest_missed_reply = None;
    let mut before = w.upper;
    // Stream a thread in bounded query batches. Count only replies this reader can see.
    loop {
        let rows=diesel::sql_query("SELECT a.event_id,a.published_sn,a.direct_reply
          FROM thread_activity a
          WHERE a.room_id=$1 AND a.root_id=$2 AND a.published_sn<$3 ORDER BY a.published_sn DESC LIMIT 128")
            .bind::<Text,_>(&change.room_id).bind::<Text,_>(&change.root_id).bind::<BigInt,_>(before)
            .load::<Activity>(&mut data::db()).await?;
        let more = rows.len() == 128;
        for a in rows {
            before = a.published_sn;
            let in_window = a.published_sn >= w.lower;
            if !in_window && !a.direct_reply {
                continue;
            }
            let Some(event) = visible(&a.event_id, &change.room_id, user).await? else {
                continue;
            };
            if in_window {
                newest.get_or_insert(a.published_sn);
                missing |= delivered.is_none_or(|ids| !ids.contains(&a.event_id));
            }
            if a.direct_reply {
                participated |= event.sender == user;
                reply_count += 1;
                if latest_reply.is_none() {
                    latest_reply = Some(event.to_message_like_event_without_transaction_id());
                }
                if in_window {
                    missed += 1;
                    latest_missed_reply.get_or_insert(a.published_sn);
                }
            }
        }
        if !more {
            break;
        }
    }
    if !missing {
        return Ok(None);
    }
    let (Some(pos), Some(latest)) = (newest, latest_reply) else {
        return Ok(None);
    };
    let mut wire: serde_json::Value =
        serde_json::from_str(root.to_sync_room_event_for(user, Some(device)).as_str())?;
    let relations = &mut wire["unsigned"]["m.relations"];
    if !relations.is_object() {
        *relations = json!({});
    }
    relations["m.thread"] =
        json!({"latest_event":latest,"count":reply_count,"current_user_participated":participated});
    let mut update = PaginatedThreadUpdate::new(RawJson::from_value(&wire)?);
    if missed > 1 {
        update.prev_batch = latest_missed_reply.map(|n| BatchToken::new_publication(n).to_string());
    }
    Ok(Some((pos, update)))
}

pub(crate) async fn page(
    user: &UserId,
    device: &DeviceId,
    args: ThreadUpdatesReqArgs,
) -> AppResult<ThreadUpdatesResBody> {
    args.validate()?;
    let requested = args.to.as_deref().map(lower).transpose()?;
    let w = if let Some(from) = args.from.as_deref() {
        let mut w = decode(from, user, device)?;
        if let Some(to) = requested {
            // A client may supply its previous sync position when it first follows
            // a sync spill cursor. Subsequent pages keep the narrower interval.
            w.lower = w.lower.max(to);
        }
        w
    } else {
        let upper = crate::event::sticky::curr_sn_after_sync_writes(user, device)
            .await?
            .saturating_add(1);
        let lower = requested.unwrap_or_default();
        Window {
            upper,
            lower,
            before: upper,
        }
    };
    let limit = args.limit.map(u64::from).unwrap_or(100).min(100) as usize;
    scan(user, device, w, limit, None).await
}

pub(crate) async fn for_sync(
    user: &UserId,
    device: &DeviceId,
    since: i64,
    upper: i64,
    config: &crate::core::client::thread_updates::ThreadsConfig,
    rooms: &BTreeMap<OwnedRoomId, crate::core::client::sync_events::v5::SyncRoom>,
) -> AppResult<crate::core::client::thread_updates::Threads> {
    let mut delivered = BTreeSet::new();
    if config.enabled && since < upper && !config.include_roots {
        for event in rooms.values().flat_map(|r| &r.timeline) {
            if let Some(id) = event.get_field::<OwnedEventId>("event_id")? {
                delivered.insert(id);
            }
        }
    }
    for_sync_delivered(user, device, since, upper, config, &delivered).await
}

pub(crate) async fn for_sync_delivered(
    user: &UserId,
    device: &DeviceId,
    since: i64,
    upper: i64,
    config: &crate::core::client::thread_updates::ThreadsConfig,
    delivered: &BTreeSet<OwnedEventId>,
) -> AppResult<crate::core::client::thread_updates::Threads> {
    use crate::core::client::thread_updates::{ThreadUpdate, Threads};
    let mut result = Threads::new();
    if !config.enabled || since >= upper {
        return Ok(result);
    }
    let limit = config.limit.map(u64::from).unwrap_or(100).clamp(1, 100) as usize;
    let page = scan(
        user,
        device,
        Window {
            upper,
            lower: since,
            before: upper,
        },
        limit,
        (!config.include_roots).then_some(delivered),
    )
    .await?;
    result.prev_batch = page.next_batch;
    for (room, threads) in page.chunk {
        for (id, item) in threads {
            let mut update = ThreadUpdate::new();
            update.thread_root = config.include_roots.then_some(item.thread_root);
            update.prev_batch = item.prev_batch;
            result
                .updates
                .entry(room.clone())
                .or_default()
                .insert(id, update);
        }
    }
    Ok(result)
}

async fn scan(
    user: &UserId,
    device: &DeviceId,
    mut w: Window,
    limit: usize,
    delivered: Option<&BTreeSet<OwnedEventId>>,
) -> AppResult<ThreadUpdatesResBody> {
    let joined = data::user::joined_rooms(user).await?;
    let mut response = ThreadUpdatesResBody::default();
    if joined.is_empty() {
        return Ok(response);
    }
    let mut found = 0;
    let mut last_returned = w.before;
    let mut checked = BTreeMap::new();
    for _ in 0..4 {
        let changes = diesel::sql_query(
            "SELECT a.root_id,a.room_id,a.published_sn FROM thread_activity a
          WHERE a.room_id=ANY($1) AND a.published_sn<$2 AND a.published_sn>=$3
          AND EXISTS(SELECT 1 FROM thread_activity r WHERE r.room_id=a.room_id
           AND r.root_id=a.root_id AND r.direct_reply AND r.published_sn<$4)
          ORDER BY a.published_sn DESC LIMIT 128",
        )
        .bind::<Array<Text>, _>(&joined)
        .bind::<BigInt, _>(w.before)
        .bind::<BigInt, _>(w.lower)
        .bind::<BigInt, _>(w.upper)
        .load::<Change>(&mut data::db())
        .await?;
        let more = changes.len() == 128;
        for c in changes {
            w.before = c.published_sn;
            if !checked.contains_key(&c.root_id) {
                checked.insert(
                    c.root_id.clone(),
                    render(&c, w, user, device, delivered).await?,
                );
            }
            let Some(Some((pos, _))) = checked.get(&c.root_id) else {
                continue;
            };
            if *pos != c.published_sn || !room::user::is_joined(user, &c.room_id).await? {
                continue;
            }
            if found == limit {
                w.before = last_returned;
                response.next_batch = Some(encode(w, user, device)?);
                return Ok(response);
            }
            let (_, update) = checked.get_mut(&c.root_id).unwrap().take().unwrap();
            response
                .chunk
                .entry(c.room_id)
                .or_default()
                .insert(c.root_id, update);
            found += 1;
            last_returned = c.published_sn;
        }
        if !more {
            return Ok(response);
        }
    }
    response.next_batch = Some(encode(w, user, device)?);
    Ok(response)
}
