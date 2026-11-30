//! Shared room and client session for isolated delayed-event tests.
use salvo::prelude::*;
use salvo::test::{RequestBuilder, ResponseExt, TestClient};
use serde_json::{Value, json};

use crate::core::{OwnedDeviceId, OwnedRoomId, OwnedUserId, UnixMillis, UserId};
use crate::{config, data};

pub(crate) async fn send(service: &Service, request: RequestBuilder) -> (StatusCode, Value) {
    let router = service.router();
    tokio::spawn(async move {
        let mut response = request
            .add_header("Authorization", "Bearer delayed-body", true)
            .send(router)
            .await;
        let status = response.status_code.unwrap();
        let body = response.take_json().await.unwrap_or(Value::Null);
        (status, body)
    })
    .await
    .unwrap()
}
pub(crate) async fn ok(service: &Service, request: RequestBuilder) -> Value {
    let (status, body) = send(service, request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

pub(crate) fn run<F: Future<Output = ()>>(test: impl FnOnce() -> F + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(test())
        })
        .unwrap()
        .join()
        .unwrap();
}

pub(crate) async fn setup() -> (Service, OwnedUserId, OwnedRoomId) {
    crate::test_database::init();
    config::CONFIG
        .set(
            serde_json::from_value(json!({
                "server_name":"delayed-body.example", "db":{"url":"unused"},
                "auto_join_rooms":[], "delayed_events":{"enable":true},
                "rc_message":{"per_second":0.0,"burst":0}
            }))
            .unwrap(),
        )
        .unwrap();
    let user = UserId::parse("@owner:delayed-body.example").unwrap();
    data::user::create_user(&data::user::NewDbUser {
        id: user.clone(),
        ty: None,
        is_admin: false,
        is_guest: false,
        is_local: true,
        localpart: "owner".into(),
        server_name: user.server_name().to_owned(),
        appservice_id: None,
        created_at: UnixMillis::now(),
    })
    .await
    .unwrap();
    data::user::ensure_profile_exists(&user).await.unwrap();
    data::user::device::create_device(&user, &OwnedDeviceId::from("D"), "delayed-body", None, None)
        .await
        .unwrap();
    crate::user::get_push_rules(&user).await.unwrap();
    let service = Service::new(crate::routing::root());
    let created = ok(
        &service,
        TestClient::post("http://localhost/_matrix/client/v3/createRoom")
            .json(&json!({"room_version":"11", "preset":"public_chat"})),
    )
    .await;
    let room: OwnedRoomId = created["room_id"].as_str().unwrap().try_into().unwrap();
    (service, user, room)
}
