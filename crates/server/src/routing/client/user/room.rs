use std::collections::HashSet;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use salvo::prelude::*;

use crate::core::client::membership::{
    MutualRoomsReqArgs, MutualRoomsResBody, MutualRoomsUnstableReqArgs, MutualRoomsUnstableResBody,
    MutualRoomsV1ReqArgs, MutualRoomsV1ResBody,
};
use crate::core::{MatrixError, OwnedRoomId, RoomId, UserId};
use crate::{AppResult, AuthArgs, DepotExt, JsonResult, data, json_ok};

const MUTUAL_ROOMS_PAGE_SIZE: usize = 100;

async fn mutual_room_ids(
    authenticated_user: &UserId,
    target_user: &UserId,
) -> AppResult<Vec<OwnedRoomId>> {
    let our_rooms: HashSet<_> = data::user::joined_rooms(authenticated_user)
        .await?
        .into_iter()
        .collect();
    let their_rooms = data::user::joined_rooms(target_user).await?;

    Ok(their_rooms
        .into_iter()
        .filter(|room_id| our_rooms.contains(room_id))
        .collect())
}

fn encode_cursor(room_id: &RoomId) -> String {
    URL_SAFE_NO_PAD.encode(room_id.as_str())
}

fn validate_stable_target(authenticated_user: &UserId, target_user: &UserId) -> AppResult<()> {
    if authenticated_user == target_user {
        return Err(MatrixError::invalid_param(
            "`user_id` must not be the authenticated user's ID",
        )
        .into());
    }

    Ok(())
}

fn decode_cursor(cursor: &str) -> AppResult<OwnedRoomId> {
    let bytes = URL_SAFE_NO_PAD
        .decode(cursor)
        .map_err(|_| MatrixError::invalid_param("Invalid `from` token"))?;
    let room_id =
        String::from_utf8(bytes).map_err(|_| MatrixError::invalid_param("Invalid `from` token"))?;
    RoomId::parse(room_id).map_err(|_| MatrixError::invalid_param("Invalid `from` token").into())
}

fn paginate_mutual_rooms(
    mut joined: Vec<OwnedRoomId>,
    from: Option<&str>,
) -> AppResult<(u64, Vec<OwnedRoomId>, Option<String>)> {
    joined.sort_unstable_by(|left, right| left.as_str().cmp(right.as_str()));
    joined.dedup();

    let count = joined.len() as u64;
    let start = if let Some(cursor) = from {
        let cursor = decode_cursor(cursor)?;
        joined.partition_point(|room_id| room_id.as_str() <= cursor.as_str())
    } else {
        0
    };
    let end = start
        .saturating_add(MUTUAL_ROOMS_PAGE_SIZE)
        .min(joined.len());
    let page = joined[start..end].to_vec();
    let next_batch =
        (end < joined.len()).then(|| encode_cursor(page.last().expect("non-empty page")));

    Ok((count, page, next_batch))
}

/// Get a list of rooms that the authenticated user and another user are both
/// members of.
///
/// This implements MSC2666: Get rooms in common with another user.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn get_mutual_rooms(
    _aa: AuthArgs,
    args: MutualRoomsReqArgs,
    depot: &mut Depot,
) -> JsonResult<MutualRoomsResBody> {
    let authed = depot.authed_info()?;
    let joined = mutual_room_ids(authed.user_id(), &args.user_id).await?;
    let (_, joined, next_batch) = paginate_mutual_rooms(joined, args.batch_token.as_deref())?;

    json_ok(match next_batch {
        Some(token) => MutualRoomsResBody::with_token(joined, token),
        None => MutualRoomsResBody::new(joined),
    })
}

/// Get shared rooms using the current MSC2666 wire format.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn get_mutual_rooms_unstable(
    _aa: AuthArgs,
    args: MutualRoomsUnstableReqArgs,
    depot: &mut Depot,
) -> JsonResult<MutualRoomsUnstableResBody> {
    let authed = depot.authed_info()?;
    validate_stable_target(authed.user_id(), &args.user_id)?;
    let joined = mutual_room_ids(authed.user_id(), &args.user_id).await?;
    let (_, joined, next_batch) = paginate_mutual_rooms(joined, args.from.as_deref())?;
    json_ok(MutualRoomsUnstableResBody { joined, next_batch })
}

/// Get a paginated list of rooms shared by the authenticated user and another user.
///
/// This is the stable Matrix v1.19 form of MSC2666.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn get_mutual_rooms_v1(
    _aa: AuthArgs,
    args: MutualRoomsV1ReqArgs,
    depot: &mut Depot,
) -> JsonResult<MutualRoomsV1ResBody> {
    let authed = depot.authed_info()?;
    validate_stable_target(authed.user_id(), &args.user_id)?;
    let joined = mutual_room_ids(authed.user_id(), &args.user_id).await?;
    let (count, joined, next_batch) = paginate_mutual_rooms(joined, args.from.as_deref())?;

    json_ok(match next_batch {
        Some(token) => MutualRoomsV1ResBody::with_token(count, joined, token),
        None => MutualRoomsV1ResBody::new(count, joined),
    })
}

#[cfg(test)]
mod tests {
    use super::{
        MUTUAL_ROOMS_PAGE_SIZE, encode_cursor, paginate_mutual_rooms, validate_stable_target,
    };
    use crate::core::{OwnedRoomId, owned_room_id, owned_user_id};

    fn room(number: usize) -> OwnedRoomId {
        OwnedRoomId::try_from(format!("!room{number:03}:example.org")).unwrap()
    }

    #[test]
    fn stable_pagination_is_sorted_and_restart_safe() {
        let rooms = (0..MUTUAL_ROOMS_PAGE_SIZE + 2).rev().map(room).collect();
        let (count, first_page, next_batch) = paginate_mutual_rooms(rooms, None).unwrap();

        assert_eq!(count, (MUTUAL_ROOMS_PAGE_SIZE + 2) as u64);
        assert_eq!(first_page.len(), MUTUAL_ROOMS_PAGE_SIZE);
        assert_eq!(first_page.first().unwrap(), "!room000:example.org");
        assert_eq!(first_page.last().unwrap(), "!room099:example.org");

        let restarted_rooms = (0..MUTUAL_ROOMS_PAGE_SIZE + 2).map(room).collect();
        let (count, second_page, next_batch) =
            paginate_mutual_rooms(restarted_rooms, next_batch.as_deref()).unwrap();

        assert_eq!(count, (MUTUAL_ROOMS_PAGE_SIZE + 2) as u64);
        assert_eq!(second_page, vec![room(100), room(101)]);
        assert!(next_batch.is_none());
    }

    #[test]
    fn empty_and_single_page_results_do_not_return_a_cursor() {
        let (count, page, next_batch) = paginate_mutual_rooms(Vec::new(), None).unwrap();
        assert_eq!(count, 0);
        assert!(page.is_empty());
        assert!(next_batch.is_none());

        let (count, page, next_batch) =
            paginate_mutual_rooms(vec![room(0), room(0)], None).unwrap();
        assert_eq!(count, 1);
        assert_eq!(page, vec![room(0)]);
        assert!(next_batch.is_none());
    }

    #[test]
    fn cursor_survives_membership_changes_without_repeating_rooms() {
        let cursor = encode_cursor(&room(2));
        let rooms = vec![room(0), room(1), room(3), room(4)];
        let (_, page, _) = paginate_mutual_rooms(rooms, Some(&cursor)).unwrap();

        assert_eq!(page, vec![room(3), room(4)]);
    }

    #[test]
    fn invalid_cursor_is_rejected() {
        let error = paginate_mutual_rooms(vec![owned_room_id!("!room:example.org")], Some("%%%"))
            .unwrap_err();

        assert!(error.to_string().contains("Invalid `from` token"));
    }

    #[test]
    fn stable_endpoint_rejects_the_authenticated_user_as_target() {
        let user_id = owned_user_id!("@alice:example.org");

        assert!(validate_stable_target(&user_id, &user_id).is_err());
        assert!(
            validate_stable_target(&user_id, owned_user_id!("@bob:example.org").as_ref()).is_ok()
        );
    }

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_current_unstable_route_keeps_appservice_sender_identity() {
        use salvo::prelude::*;
        use salvo::test::{ResponseExt, TestClient};
        use serde_json::{Value, json};

        crate::test_database::init();
        crate::config::CONFIG.get_or_init(|| {
            serde_json::from_value(json!({
                "server_name": "mutual.example", "db": { "url": "unused-test-config" }
            }))
            .unwrap()
        });
        let registration = serde_json::from_value(json!({
            "id": "mutual-rooms-fixture", "url": null,
            "as_token": "mutual-rooms-token", "hs_token": "fixture-hs-token",
            "sender_localpart": "bridge",
            "namespaces": { "users": [], "aliases": [], "rooms": [] }
        }))
        .unwrap();
        crate::appservice::register_appservice(registration)
            .await
            .unwrap();
        let service = Service::new(
            Router::with_path("_matrix/client").push(crate::routing::client::unstable::router()),
        );
        let url = "http://localhost/_matrix/client/unstable/uk.half-shot.msc2666/user/mutual_rooms?user_id=%40outside%3Amutual.example";
        let missing_token = TestClient::get(url).send(&service).await;
        assert_eq!(missing_token.status_code, Some(StatusCode::UNAUTHORIZED));
        let mut response = TestClient::get(url)
            .add_header("Authorization", "Bearer mutual-rooms-token", true)
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::OK));
        assert_eq!(
            response.take_json::<Value>().await.unwrap(),
            json!({"joined": []})
        );
        // The target is deliberately outside the service's namespace. It must not
        // be provisioned or selected as the authenticated user.
        assert!(
            !crate::data::user::user_exists(&owned_user_id!("@outside:mutual.example"))
                .await
                .unwrap()
        );
        let mut invalid_cursor = TestClient::get(format!("{url}&from=%25%25%25"))
            .add_header("Authorization", "Bearer mutual-rooms-token", true)
            .send(&service)
            .await;
        assert_eq!(invalid_cursor.status_code, Some(StatusCode::BAD_REQUEST));
        assert_eq!(
            invalid_cursor.take_json::<Value>().await.unwrap()["errcode"],
            "M_INVALID_PARAM"
        );
        crate::appservice::unregister_appservice("mutual-rooms-fixture")
            .await
            .unwrap();
    }
}
