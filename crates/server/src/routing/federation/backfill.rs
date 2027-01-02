use std::collections::{BTreeMap, HashSet};

use diesel::prelude::*;
use horme::RunQueryDsl;
use indexmap::IndexMap;
use salvo::prelude::*;

use crate::core::UnixMillis;
use crate::core::federation::backfill::{BackfillReqArgs, BackfillResBody};
use crate::data::schema::*;
use crate::room::{state, timeline};
use crate::routing::prelude::*;

pub fn router() -> Router {
    Router::with_path("backfill/{room_id}").get(get_backfill)
}

/// #GET /_matrix/federation/v1/backfill/{room_id}
/// Retrieves events from before the sender joined the room, if the room's
/// history visibility allows.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn get_backfill(
    _aa: AuthArgs,
    args: BackfillReqArgs,
    depot: &mut Depot,
) -> JsonResult<BackfillResBody> {
    let origin = depot.origin()?;
    debug!("got backfill request from: {}", origin);
    crate::federation::access_check(origin, &args.room_id, None).await?;

    const MAX_BACKFILL_LIMIT: usize = 100;
    const MAX_BACKFILL_SCAN: usize = 500;
    let limit = args.limit.min(MAX_BACKFILL_LIMIT);

    // Federation backfill includes the requested seeds. Starting at their
    // parents skips the missing extremity itself at every page boundary.
    let seeds = events::table
        .filter(events::id.eq_any(&args.v))
        .filter(events::room_id.eq(&args.room_id))
        .select((events::id, events::depth))
        .load::<(OwnedEventId, i64)>(&mut crate::data::db())
        .await?;

    let mut queue = BTreeMap::new();
    let mut seen = HashSet::new();
    for (seed_id, seed_depth) in seeds {
        if seen.insert(seed_id.clone()) {
            queue.insert((seed_depth, seed_id.clone()), seed_id);
        }
    }

    let mut events = IndexMap::with_capacity(limit);
    let mut scanned = 0usize;
    while !queue.is_empty() && events.len() < limit && scanned < MAX_BACKFILL_SCAN {
        let Some((_depth, event_id)) = queue.pop_last() else {
            break;
        };
        scanned += 1;
        let mut prev_ids = event_edges::table
            .filter(event_edges::event_id.eq(&event_id))
            .select(event_edges::prev_id)
            .load::<OwnedEventId>(&mut crate::data::db())
            .await?;
        prev_ids.retain(|p| !events.contains_key(p) && !seen.contains(p));
        if !events.contains_key(&event_id)
            && let Ok((pdu, data)) = timeline::get_pdu_and_data(&event_id).await
            && state::server_can_see_event(origin, &args.room_id, &pdu.event_id).await?
        {
            events.insert(
                event_id.clone(),
                crate::sending::convert_to_outgoing_federation_event(data).await,
            );
        }
        if !prev_ids.is_empty() && seen.len() < MAX_BACKFILL_SCAN {
            let prevs = events::table
                .filter(events::id.eq_any(&prev_ids))
                .filter(events::room_id.eq(&args.room_id))
                .select((events::id, events::depth))
                .load::<(OwnedEventId, i64)>(&mut crate::data::db())
                .await?;
            for (prev_id, prev_depth) in prevs {
                if seen.len() >= MAX_BACKFILL_SCAN {
                    break;
                }
                if seen.insert(prev_id.clone()) {
                    queue.insert((prev_depth, prev_id.clone()), prev_id);
                }
            }
        }
    }
    json_ok(BackfillResBody {
        origin: config::get().server_name.to_owned(),
        origin_server_ts: UnixMillis::now(),
        pdus: events.into_values().collect(),
    })
}
