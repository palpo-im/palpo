use salvo::extract::*;
use salvo::prelude::*;

use crate::core::client::tag::{OperateTagReqArgs, TagsResBody, UpsertTagReqBody};
use crate::core::events::RoomAccountDataEventType;
use crate::core::events::tag::TagEventContent;
use crate::core::user::UserRoomReqArgs;
use crate::{AuthArgs, DepotExt, EmptyResult, JsonResult, MatrixError, data, empty_ok, json_ok};

/// #GET /_matrix/client/v3/user/{user_id}/rooms/{room_id}/tags
/// Returns tags on the room.
///
/// - Gets the tag event of the room account data.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn list_tags(
    _aa: AuthArgs,
    args: UserRoomReqArgs,
    depot: &mut Depot,
) -> JsonResult<TagsResBody> {
    let authed = depot.authed_info()?;
    if args.user_id != authed.user_id() {
        return Err(MatrixError::forbidden("Cannot access tags for another user", None).into());
    }

    let user_data_content = data::user::get_data::<TagEventContent>(
        authed.user_id(),
        Some(&args.room_id),
        &RoomAccountDataEventType::Tag.to_string(),
    )
    .await
    .unwrap_or_default();

    json_ok(TagsResBody {
        tags: user_data_content.tags,
    })
}

/// #PUT /_matrix/client/v3/user/{user_id}/rooms/{room_id}/tags/{tag}
/// Adds a tag to the room.
///
/// - Inserts the tag into the tag event of the room account data.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn upsert_tag(
    _aa: AuthArgs,
    args: OperateTagReqArgs,
    body: JsonBody<UpsertTagReqBody>,
    depot: &mut Depot,
) -> EmptyResult {
    let authed = depot.authed_info()?;
    if args.user_id != authed.user_id() {
        return Err(MatrixError::forbidden("Cannot modify tags for another user", None).into());
    }

    let mut user_data_content = data::user::get_data::<TagEventContent>(
        authed.user_id(),
        Some(&args.room_id),
        &RoomAccountDataEventType::Tag.to_string(),
    )
    .await
    .unwrap_or_default();

    user_data_content
        .tags
        .insert(args.tag.clone().into(), body.tag_info.clone());

    crate::data::user::set_data(
        authed.user_id(),
        Some(args.room_id.clone()),
        &RoomAccountDataEventType::Tag.to_string(),
        serde_json::to_value(user_data_content).expect("to json value always works"),
    )
    .await?;
    empty_ok()
}

/// #DELETE /_matrix/client/v3/user/{user_id}/rooms/{room_id}/tags/{tag}
/// Deletes a tag from the room.
///
/// - Removes the tag from the tag event of the room account data.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
pub(super) async fn delete_tag(
    _aa: AuthArgs,
    args: OperateTagReqArgs,
    depot: &mut Depot,
) -> EmptyResult {
    let authed = depot.authed_info()?;
    if args.user_id != authed.user_id() {
        return Err(MatrixError::forbidden("Cannot modify tags for another user", None).into());
    }

    let mut user_data_content = crate::data::user::get_data::<TagEventContent>(
        authed.user_id(),
        Some(&args.room_id),
        &RoomAccountDataEventType::Tag.to_string(),
    )
    .await
    .unwrap_or_default();

    user_data_content.tags.remove(&args.tag.clone().into());

    crate::data::user::set_data(
        authed.user_id(),
        Some(args.room_id.clone()),
        &RoomAccountDataEventType::Tag.to_string(),
        serde_json::to_value(user_data_content).expect("to json value always works"),
    )
    .await?;
    empty_ok()
}

#[cfg(test)]
mod tests {
    use salvo::prelude::*;
    use salvo::test::{ResponseExt, TestClient};
    use serde_json::{Value, json};

    use crate::core::{OwnedDeviceId, UserId};

    #[tokio::test]
    #[ignore = "requires an empty dedicated PALPO_TEST_DATABASE_URL"]
    async fn database_room_tags_use_user_routes_flat_body_and_auth() {
        crate::test_database::init();
        crate::config::CONFIG.get_or_init(|| {
            serde_json::from_value(json!({
                "server_name": "tags.example",
                "db": {"url": "unused-test-config"},
                "ip_range_denylist": [],
            }))
            .unwrap()
        });
        let service = Service::new(crate::routing::root());

        let alice = UserId::parse(format!("@tag_alice:{}", crate::config::server_name())).unwrap();
        let bob = UserId::parse(format!("@tag_bob:{}", crate::config::server_name())).unwrap();
        for (user, token) in [(&alice, "tag-alice-tok"), (&bob, "tag-bob-tok")] {
            crate::data::user::create_user(&crate::data::user::NewDbUser {
                id: user.clone(),
                ty: None,
                is_admin: false,
                is_guest: false,
                is_local: true,
                localpart: user.localpart().to_owned(),
                server_name: user.server_name().to_owned(),
                appservice_id: None,
                created_at: crate::core::UnixMillis::now(),
            })
            .await
            .unwrap();
            let dev: OwnedDeviceId = "D".into();
            crate::data::user::device::create_device(user, &dev, token, None, None)
                .await
                .unwrap();
        }

        let mut create_res = TestClient::post("http://localhost/_matrix/client/v3/createRoom")
            .add_header("Authorization", "Bearer tag-alice-tok", true)
            .json(&json!({"name": "Tag Room"}))
            .send(&service)
            .await;
        assert_eq!(create_res.status_code, Some(StatusCode::OK));
        let room_id = create_res.take_json::<Value>().await.unwrap()["room_id"]
            .as_str()
            .unwrap()
            .to_owned();

        // PUT with flat TagInfo body on v3 user route.
        let put_res = TestClient::put(format!(
            "http://localhost/_matrix/client/v3/user/{alice}/rooms/{room_id}/tags/m.favourite"
        ))
        .add_header("Authorization", "Bearer tag-alice-tok", true)
        .json(&json!({"order": 0.25}))
        .send(&service)
        .await;
        assert_eq!(put_res.status_code, Some(StatusCode::OK));

        // PUT with empty flat body on r0 user route.
        let put_empty = TestClient::put(format!(
            "http://localhost/_matrix/client/r0/user/{alice}/rooms/{room_id}/tags/u.custom"
        ))
        .add_header("Authorization", "Bearer tag-alice-tok", true)
        .json(&json!({}))
        .send(&service)
        .await;
        assert_eq!(put_empty.status_code, Some(StatusCode::OK));

        // GET returns both tags.
        let mut get_res = TestClient::get(format!(
            "http://localhost/_matrix/client/v3/user/{alice}/rooms/{room_id}/tags"
        ))
        .add_header("Authorization", "Bearer tag-alice-tok", true)
        .send(&service)
        .await;
        assert_eq!(get_res.status_code, Some(StatusCode::OK));
        let body = get_res.take_json::<Value>().await.unwrap();
        assert_eq!(body["tags"]["m.favourite"]["order"], 0.25, "{body}");
        assert!(body["tags"]["u.custom"].is_object(), "{body}");

        // Another user must receive 403 M_FORBIDDEN on GET, PUT, and DELETE.
        let other_get = TestClient::get(format!(
            "http://localhost/_matrix/client/v3/user/{alice}/rooms/{room_id}/tags"
        ))
        .add_header("Authorization", "Bearer tag-bob-tok", true)
        .send(&service)
        .await;
        assert_eq!(other_get.status_code, Some(StatusCode::FORBIDDEN));

        let other_put = TestClient::put(format!(
            "http://localhost/_matrix/client/v3/user/{alice}/rooms/{room_id}/tags/m.lowpriority"
        ))
        .add_header("Authorization", "Bearer tag-bob-tok", true)
        .json(&json!({}))
        .send(&service)
        .await;
        assert_eq!(other_put.status_code, Some(StatusCode::FORBIDDEN));

        let other_del = TestClient::delete(format!(
            "http://localhost/_matrix/client/v3/user/{alice}/rooms/{room_id}/tags/m.favourite"
        ))
        .add_header("Authorization", "Bearer tag-bob-tok", true)
        .send(&service)
        .await;
        assert_eq!(other_del.status_code, Some(StatusCode::FORBIDDEN));

        // Unauthenticated request must receive 401.
        let unauth = TestClient::get(format!(
            "http://localhost/_matrix/client/v3/user/{alice}/rooms/{room_id}/tags"
        ))
        .send(&service)
        .await;
        assert_eq!(unauth.status_code, Some(StatusCode::UNAUTHORIZED));

        // DELETE removes the tag.
        let del_res = TestClient::delete(format!(
            "http://localhost/_matrix/client/v3/user/{alice}/rooms/{room_id}/tags/m.favourite"
        ))
        .add_header("Authorization", "Bearer tag-alice-tok", true)
        .send(&service)
        .await;
        assert_eq!(del_res.status_code, Some(StatusCode::OK));

        let mut after_del = TestClient::get(format!(
            "http://localhost/_matrix/client/v3/user/{alice}/rooms/{room_id}/tags"
        ))
        .add_header("Authorization", "Bearer tag-alice-tok", true)
        .send(&service)
        .await;
        assert_eq!(after_del.status_code, Some(StatusCode::OK));
        let body = after_del.take_json::<Value>().await.unwrap();
        assert!(body["tags"].get("m.favourite").is_none(), "{body}");
        assert!(body["tags"]["u.custom"].is_object(), "{body}");
    }
}
