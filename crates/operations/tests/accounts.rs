use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use palpo_operations::matrix::Matrix;
use palpo_operations::store::Store;
use palpo_operations::{accounts, api, now_ms};
use reqwest::Method;
use salvo::conn::Acceptor;
use salvo::prelude::*;
use salvo::test::{ResponseExt, TestClient};
use serde_json::{Value, json};

#[derive(Default)]
struct Homeserver {
    room: Option<Vec<Value>>,
    events: BTreeMap<String, Value>,
    transactions: BTreeMap<String, (String, Value)>,
    timeline: Vec<Value>,
    users: BTreeMap<String, Value>,
    devices: BTreeMap<String, String>,
    registration_calls: usize,
    pause_registration: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    unsupported_registration: bool,
    revoke_during_uiaa: bool,
    lose_registration: bool,
    lose_notification: bool,
    slow_notifications: bool,
    history_unavailable: bool,
    lose_create: bool,
}
impl Homeserver {
    fn state(&mut self, kind: &str, key: &str, content: Value) {
        let events = self.room.as_mut().unwrap();
        events.retain(|e| e["type"] != kind || e["state_key"] != key);
        events.push(json!({"type":kind,"state_key":key,"content":content}));
    }
    fn event(&mut self, content: Value, sender: &str) -> Value {
        let id = format!("$event_{}", self.events.len());
        let event =
            json!({"event_id":id,"type":"m.room.message","sender":sender,"content":content});
        self.events.insert(id, event.clone());
        self.timeline.push(event.clone());
        event
    }
}
fn decoded(s: &str) -> String {
    s.replace("%40", "@")
        .replace("%3A", ":")
        .replace("%3a", ":")
        .replace("%21", "!")
        .replace("%24", "$")
        .replace("%23", "#")
}
#[handler]
async fn matrix_fixture(req: &mut Request, depot: &mut Depot, res: &mut Response) {
    let path = decoded(req.uri().path());
    let token = req
        .headers()
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default()
        .strip_prefix("Bearer ")
        .unwrap_or_default()
        .to_owned();
    let body = if matches!(*req.method(), Method::POST | Method::PUT) {
        req.parse_json::<Value>().await.unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let shared = depot.get_typed::<Arc<Mutex<Homeserver>>>().unwrap();
    if path.contains("/send/m.room.message/") && shared.lock().unwrap().slow_notifications {
        // Advance only during delivery. Keep real time while waiting on sockets.
        tokio::time::pause();
        tokio::time::advance(std::time::Duration::from_millis(2500)).await;
        tokio::time::resume();
    }
    if path == "/_matrix/client/v3/register" {
        let pause = shared.lock().unwrap().pause_registration.take();
        if let Some((started, release)) = pause {
            started.notify_one();
            release.notified().await;
        }
    }
    let mut s = shared.lock().unwrap();
    let actor = match token.as_str() {
        "bot-secret" => "@signup:example.test",
        "admin-secret" => "@admin:example.test",
        "owner-secret" => "@owner:example.test",
        "other-secret" => "@other:example.test",
        "new-session-secret" => "@alice:example.test",
        _ => "",
    };
    let mut status = StatusCode::OK;
    let value = if path == "/_matrix/client/v3/register" {
        s.registration_calls += 1;
        if s.unsupported_registration {
            status = StatusCode::UNAUTHORIZED;
            json!({"session":"uiaa","flows":[]})
        } else if body["auth"].is_null() {
            if s.revoke_during_uiaa {
                s.users.get_mut("@admin:example.test").unwrap()["admin"] = json!(false);
            }
            status = StatusCode::UNAUTHORIZED;
            json!({"session":"uiaa","flows":[{"stages":["m.login.registration_token"]}]})
        } else if body["auth"]["token"] != "registration-secret"
            || body["auth"]["session"] != "uiaa"
        {
            status = StatusCode::FORBIDDEN;
            json!({"errcode":"M_FORBIDDEN"})
        } else {
            assert!(body["admin"].is_null());
            assert!(body["password"].as_str().unwrap().len() >= 12);
            let id = format!("@{}:example.test", body["username"].as_str().unwrap());
            let device = body["device_id"].as_str().unwrap().to_owned();
            s.users.insert(id.clone(), json!({"admin":false}));
            s.devices.insert(id.clone(), device.clone());
            if s.lose_registration {
                s.lose_registration = false;
                status = StatusCode::BAD_GATEWAY;
                json!({"errcode":"lost_reply"})
            } else {
                json!({"user_id":id,"device_id":device,"access_token":"new-session-secret"})
            }
        }
    } else if actor.is_empty() {
        status = StatusCode::UNAUTHORIZED;
        json!({})
    } else if path.ends_with("/account/whoami") {
        json!({"user_id":actor})
    } else if path == "/_palpo/admin/v1/appservices" {
        if s.users
            .get(actor)
            .is_some_and(|u| u["admin"] == true && u["locked"] != true)
        {
            json!([])
        } else {
            status = StatusCode::FORBIDDEN;
            json!({})
        }
    } else if path.starts_with("/_palpo/admin/v2/users/") {
        assert_eq!(token, "admin-secret");
        s.users
            .get(path.rsplit('/').next().unwrap())
            .cloned()
            .unwrap_or_else(|| {
                status = StatusCode::NOT_FOUND;
                json!({})
            })
    } else if path.starts_with("/_palpo/admin/v1/whois/") {
        let device = s.devices.get(path.rsplit('/').next().unwrap()).cloned();
        json!({"devices":device.map(|d|json!({d:{}})).unwrap_or(json!({}))})
    } else if path.contains("/directory/room/") {
        if s.room.is_some() {
            json!({"room_id":"!accounts:example.test"})
        } else {
            status = StatusCode::NOT_FOUND;
            json!({})
        }
    } else if path.ends_with("/createRoom") {
        assert!(s.room.is_none());
        s.room = Some(Vec::new());
        s.state(
            "m.room.member",
            "@signup:example.test",
            json!({"membership":"join"}),
        );
        s.state(
            "m.room.member",
            "@admin:example.test",
            json!({"membership":"invite"}),
        );
        s.state("m.room.join_rules", "", json!({"join_rule":"invite"}));
        s.state(
            "m.room.history_visibility",
            "",
            body["initial_state"][0]["content"].clone(),
        );
        if s.lose_create {
            s.lose_create = false;
            status = StatusCode::BAD_GATEWAY;
            json!({})
        } else {
            json!({"room_id":"!accounts:example.test"})
        }
    } else if path.ends_with("/state") {
        json!(s.room)
    } else if path.contains("/state/m.room.history_visibility") {
        s.state("m.room.history_visibility", "", body);
        json!({"event_id":"$history"})
    } else if path.contains("/send/m.room.message/") {
        let txn = path.rsplit('/').next().unwrap();
        if let Some((id, original)) = s.transactions.get(txn) {
            assert_eq!(original, &body, "retry changed a Matrix transaction body");
            json!({"event_id":id})
        } else {
            let event = s.event(body.clone(), actor);
            let id = event["event_id"].as_str().unwrap().to_owned();
            s.transactions.insert(txn.to_owned(), (id.clone(), body));
            if s.lose_notification {
                s.lose_notification = false;
                status = StatusCode::BAD_GATEWAY;
                json!({})
            } else {
                json!({"event_id":id})
            }
        }
    } else if path.ends_with("/messages") {
        assert_eq!(req.query::<String>("dir").as_deref(), Some("f"));
        if s.history_unavailable {
            res.status_code(StatusCode::BAD_GATEWAY);
            res.render(Json(json!({})));
            return;
        }
        let start = req.query::<usize>("from").unwrap_or(0);
        let end = (start + 100).min(s.timeline.len());
        json!({"chunk":s.timeline[start..end],"end":end.to_string()})
    } else if path.contains("/event/") {
        s.events
            .get(path.rsplit('/').next().unwrap())
            .cloned()
            .unwrap_or_else(|| {
                status = StatusCode::NOT_FOUND;
                json!({})
            })
    } else if path.ends_with("/displayname") || path.ends_with("/logout") {
        json!({})
    } else {
        panic!("unhandled Matrix path: {path}");
    };
    res.status_code(status);
    res.render(Json(value));
}
fn config() -> accounts::Configuration {
    serde_json::from_value(json!({"botMxid":"@signup:example.test","botToken":"bot-secret","adminToken":"admin-secret","approvers":["@admin:example.test"],"passwordKey":"12".repeat(32),"registrationToken":"registration-secret"})).unwrap()
}
fn applicant(name: &str) -> Value {
    json!({"id":if name=="alice"{"a".repeat(32)}else{"b".repeat(32)},"receipt":"c".repeat(64),"username":name,"password":"signup fixture password!","displayName":"Test applicant","reason":"Fixture approval"})
}
struct Fixture {
    app: Arc<api::App>,
    service: Service,
    server: Arc<Mutex<Homeserver>>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Fixture {
    async fn new() -> Self {
        let server = Arc::new(Mutex::new(Homeserver::default()));
        server
            .lock()
            .unwrap()
            .users
            .insert("@admin:example.test".into(), json!({"admin":true}));
        server
            .lock()
            .unwrap()
            .users
            .insert("@other:example.test".into(), json!({"admin":true}));
        let router = Router::new()
            .hoop(affix_state::inject(server.clone()))
            .push(
                Router::with_path("{**rest}")
                    .get(matrix_fixture)
                    .post(matrix_fixture)
                    .put(matrix_fixture),
            );
        let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
        let addr = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();
        let task = tokio::spawn(async move {
            Server::new(acceptor).serve(router).await;
        });
        let app = api::App::new(
            Matrix::new(
                &format!("http://{addr}"),
                "example.test".to_owned().try_into().unwrap(),
            )
            .unwrap(),
            Store::memory().unwrap(),
            "https://operations.test",
            900000,
        )
        .unwrap()
        .with_accounts(config())
        .unwrap();
        let service = Service::new(api::router(app.clone()));
        Self {
            app,
            service,
            server,
            task,
        }
    }
    async fn prepared() -> Self {
        let f = Self::new().await;
        accounts::tick(&f.app).await.unwrap();
        f.server.lock().unwrap().state(
            "m.room.member",
            "@admin:example.test",
            json!({"membership":"join"}),
        );
        f
    }
    async fn post(&self, path: &str, input: Value, bearer: Option<&str>) -> (StatusCode, Value) {
        let mut builder = TestClient::post(format!("https://operations.test{path}")).add_header(
            "host",
            "operations.test",
            true,
        );
        if let Some(bearer) = bearer {
            builder = builder.add_header("authorization", format!("Bearer {bearer}"), true);
        }
        let mut response = builder.json(&input).send(&self.service).await;
        (
            response.status_code.unwrap_or(StatusCode::OK),
            response.take_json().await.unwrap(),
        )
    }
    async fn row(&self, id: &str) -> Value {
        self.app.store.lock().await.read().unwrap()["accountAccess"]["requests"][id].clone()
    }
    async fn pending(&self, name: &str) -> Value {
        let input = applicant(name);
        let result = self
            .post("/api/account-requests", input.clone(), None)
            .await;
        assert_eq!(result.0, StatusCode::ACCEPTED, "{result:?}");
        accounts::tick(&self.app).await.unwrap();
        let row = self.row(input["id"].as_str().unwrap()).await;
        assert_eq!(row["status"], "pending");
        row
    }
    fn decision(&self, row: &Value, decision: &str) -> Value {
        json!({"msgtype":"m.text","body":decision,"org.octos.approval_response":{"request_id":row["id"],"source_event_id":row["sourceEventId"],"tool_args_digest":row["digest"],"decision":decision},"m.relates_to":{"m.in_reply_to":{"event_id":row["sourceEventId"]}}})
    }
    async fn session(&self, token: &str, services: Vec<&str>) -> String {
        let (status, value) = self
            .post(
                "/_palpo/miniapp/v1/session",
                json!({"appId":api::APP_ID,"bundleDigest":"d".repeat(64),"services":services}),
                Some(token),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        value["sessionToken"].as_str().unwrap().to_owned()
    }
    async fn call(&self, token: &str, service: &str, args: Value) -> (StatusCode, Value) {
        self.post(
            "/_palpo/miniapp/v1/call",
            json!({"service":service,"args":args}),
            Some(token),
        )
        .await
    }
    async fn due(&self, id: &str) {
        self.app
            .store
            .lock()
            .await
            .transaction(|s| {
                s["accountAccess"]["requests"][id]["nextAttemptAt"] = json!(0);
                Ok(())
            })
            .unwrap();
    }
    async fn restart(&mut self) {
        let snapshot = self.app.store.lock().await.read().unwrap();
        let mut store = Store::memory().unwrap();
        store
            .transaction(|s| {
                *s = snapshot;
                Ok(())
            })
            .unwrap();
        self.app = api::App::new(
            self.app.matrix.clone(),
            store,
            "https://operations.test",
            900000,
        )
        .unwrap()
        .with_accounts(config())
        .unwrap();
        self.service = Service::new(api::router(self.app.clone()));
    }
}

#[tokio::test]
async fn signup_requires_bound_native_verdict_then_erases_password() {
    let f = Fixture::prepared().await;
    let input = applicant("alice");
    let row = f.pending("alice").await;
    let id = row["id"].as_str().unwrap();
    assert_eq!(f.server.lock().unwrap().registration_calls, 0);
    let state = f.app.store.lock().await.read().unwrap().to_string();
    for secret in [
        "signup fixture password!",
        "registration-secret",
        "admin-secret",
        "bot-secret",
        &"c".repeat(64),
        &"12".repeat(32),
    ] {
        assert!(!state.contains(secret));
    }
    let session = f
        .session(
            "admin-secret",
            vec!["palpo.accounts.list", "palpo.accounts.open"],
        )
        .await;
    let opened = f
        .call(&session, "palpo.accounts.open", json!({"requestId":id}))
        .await;
    assert_eq!(opened.0, StatusCode::OK, "{opened:?}");
    assert_eq!(opened.1["eventId"], row["sourceEventId"]);
    assert_eq!(f.row(id).await["status"], "pending");
    f.server
        .lock()
        .unwrap()
        .event(f.decision(&row, "approve"), "@admin:example.test");
    accounts::tick(&f.app).await.unwrap();
    assert_eq!(f.row(id).await["status"], "approved");
    assert_eq!(f.server.lock().unwrap().registration_calls, 0);
    accounts::tick(&f.app).await.unwrap();
    let done = f.row(id).await;
    assert_eq!(done["status"], "registered");
    assert!(done["password"].is_null());
    assert!(done["resultEventId"].is_string());
    assert_eq!(f.server.lock().unwrap().registration_calls, 2);
    assert_eq!(
        f.post("/api/account-requests", input.clone(), None).await.0,
        StatusCode::ACCEPTED
    );
    assert_eq!(
        f.post(
            "/api/account-requests/status",
            json!({"id":id,"receipt":input["receipt"]}),
            None
        )
        .await
        .1["request"]["status"],
        "registered"
    );
    accounts::tick(&f.app).await.unwrap();
    assert_eq!(f.server.lock().unwrap().registration_calls, 2);
    assert!(
        !f.app
            .store
            .lock()
            .await
            .read()
            .unwrap()
            .to_string()
            .contains("new-session-secret")
    );
}

#[tokio::test]
async fn slow_notifications_leave_time_for_history_and_resume_without_duplicates() {
    let f = Fixture::prepared().await;
    for i in 0..25 {
        let mut input = applicant(&format!("applicant{i}"));
        input["id"] = json!(format!("{i:032x}"));
        let (status, response) = f.post("/api/account-requests", input, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{response}");
    }
    f.server.lock().unwrap().slow_notifications = true;
    accounts::tick(&f.app).await.unwrap();
    let sent = f.server.lock().unwrap().timeline.len();
    assert!(
        (1..=12).contains(&sent),
        "sent {sent} before polling history"
    );
    assert_eq!(
        f.app.store.lock().await.read().unwrap()["accountAccess"]["cursor"],
        sent.to_string()
    );
    let signup = applicant("alice");
    assert_eq!(
        f.post("/api/account-requests", signup, None).await.0,
        StatusCode::ACCEPTED
    );

    f.server.lock().unwrap().slow_notifications = false;
    accounts::tick(&f.app).await.unwrap();
    assert_eq!(f.server.lock().unwrap().timeline.len(), 26);
    for i in 0..25 {
        assert_eq!(f.row(&format!("{i:032x}")).await["status"], "pending");
    }
}

#[tokio::test]
async fn history_outage_blocks_signups_until_the_next_successful_pass() {
    let f = Fixture::prepared().await;
    let row = f.pending("alice").await;
    f.server
        .lock()
        .unwrap()
        .event(f.decision(&row, "approve"), "@admin:example.test");
    f.server.lock().unwrap().history_unavailable = true;
    assert!(accounts::tick(&f.app).await.is_err());
    assert_eq!(
        f.post("/api/account-requests", applicant("bob"), None)
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        f.row(row["id"].as_str().unwrap()).await["status"],
        "pending"
    );

    f.server.lock().unwrap().history_unavailable = false;
    accounts::tick(&f.app).await.unwrap();
    assert_eq!(
        f.row(row["id"].as_str().unwrap()).await["status"],
        "approved"
    );
    assert_eq!(
        f.post("/api/account-requests", applicant("bob"), None)
            .await
            .0,
        StatusCode::ACCEPTED
    );
    accounts::tick(&f.app).await.unwrap();
    accounts::tick(&f.app).await.unwrap();
    assert_eq!(
        f.row(row["id"].as_str().unwrap()).await["status"],
        "registered"
    );
    // One registration challenge and one authenticated completion.
    assert_eq!(f.server.lock().unwrap().registration_calls, 2);
}

#[tokio::test]
async fn signup_reconciles_lost_create_notice_and_registration_across_restart() {
    let mut f = Fixture::new().await;
    f.server.lock().unwrap().lose_create = true;
    assert!(accounts::tick(&f.app).await.is_err());
    f.restart().await;
    accounts::tick(&f.app).await.unwrap();
    f.server.lock().unwrap().state(
        "m.room.member",
        "@admin:example.test",
        json!({"membership":"join"}),
    );
    let input = applicant("alice");
    let id = input["id"].as_str().unwrap();
    assert_eq!(
        f.post("/api/account-requests", input.clone(), None).await.0,
        StatusCode::ACCEPTED
    );
    f.server.lock().unwrap().lose_notification = true;
    accounts::tick(&f.app).await.unwrap();
    assert_eq!(f.row(id).await["status"], "notification_pending");
    f.restart().await;
    f.due(id).await;
    accounts::tick(&f.app).await.unwrap();
    let row = f.row(id).await;
    assert_eq!(row["status"], "pending");
    assert_eq!(f.server.lock().unwrap().transactions.len(), 1);
    f.server
        .lock()
        .unwrap()
        .event(f.decision(&row, "approve"), "@admin:example.test");
    accounts::tick(&f.app).await.unwrap();
    f.server.lock().unwrap().lose_registration = true;
    accounts::tick(&f.app).await.unwrap();
    assert_eq!(f.row(id).await["status"], "registering");
    f.restart().await;
    f.due(id).await;
    accounts::tick(&f.app).await.unwrap();
    assert_eq!(f.row(id).await["status"], "registered");
    assert_eq!(f.server.lock().unwrap().registration_calls, 2);
}

#[tokio::test]
async fn signup_refuses_forged_and_revoked_approvals_and_private_room_changes() {
    let f = Fixture::prepared().await;
    let row = f.pending("alice").await;
    let id = row["id"].as_str().unwrap();
    let mut wrong = f.decision(&row, "approve");
    wrong["org.octos.approval_response"]["tool_args_digest"] = json!("forged");
    f.server.lock().unwrap().event(wrong, "@admin:example.test");
    f.server
        .lock()
        .unwrap()
        .event(f.decision(&row, "approve"), "@other:example.test");
    accounts::tick(&f.app).await.unwrap();
    assert_eq!(f.row(id).await["status"], "pending");
    f.server.lock().unwrap().state(
        "m.room.member",
        "@intruder:example.test",
        json!({"membership":"join"}),
    );
    let cursor = f.app.store.lock().await.read().unwrap()["accountAccess"]["cursor"].clone();
    f.server
        .lock()
        .unwrap()
        .event(f.decision(&row, "approve"), "@admin:example.test");
    assert!(accounts::tick(&f.app).await.is_err());
    assert_eq!(
        f.app.store.lock().await.read().unwrap()["accountAccess"]["cursor"],
        cursor
    );
    f.server.lock().unwrap().state(
        "m.room.member",
        "@intruder:example.test",
        json!({"membership":"leave"}),
    );
    accounts::tick(&f.app).await.unwrap();
    assert_eq!(f.row(id).await["status"], "approved");
    f.server
        .lock()
        .unwrap()
        .users
        .get_mut("@admin:example.test")
        .unwrap()["admin"] = json!(false);
    assert!(accounts::tick(&f.app).await.is_err());
    assert_eq!(f.server.lock().unwrap().registration_calls, 0);
    assert_eq!(f.row(id).await["status"], "approved");
}

#[tokio::test]
async fn signup_does_not_adopt_an_existing_account_without_original_device_proof() {
    let f = Fixture::prepared().await;
    let row = f.pending("alice").await;
    let id = row["id"].as_str().unwrap();
    f.server
        .lock()
        .unwrap()
        .event(f.decision(&row, "approve"), "@admin:example.test");
    accounts::tick(&f.app).await.unwrap();
    f.app
        .store
        .lock()
        .await
        .transaction(|s| {
            s["accountAccess"]["requests"][id]["attempted"] = json!(true);
            Ok(())
        })
        .unwrap();
    f.server
        .lock()
        .unwrap()
        .users
        .insert("@alice:example.test".into(), json!({"admin":false}));
    f.server
        .lock()
        .unwrap()
        .devices
        .insert("@alice:example.test".into(), "different-device".into());
    accounts::tick(&f.app).await.unwrap();
    assert_eq!(f.row(id).await["status"], "name_unavailable");
    assert!(f.row(id).await["password"].is_null());
    assert_eq!(f.server.lock().unwrap().registration_calls, 0);
}

#[tokio::test]
async fn signup_rechecks_approver_after_registration_challenge() {
    let f = Fixture::prepared().await;
    let row = f.pending("alice").await;
    let id = row["id"].as_str().unwrap();
    f.server
        .lock()
        .unwrap()
        .event(f.decision(&row, "approve"), "@admin:example.test");
    accounts::tick(&f.app).await.unwrap();
    f.server.lock().unwrap().revoke_during_uiaa = true;
    accounts::tick(&f.app).await.unwrap();
    assert_eq!(f.row(id).await["lastError"], "account_approver_revoked");
    assert_eq!(f.row(id).await["status"], "registration_failed");
    assert!(f.row(id).await["password"].is_null());
    assert_eq!(f.server.lock().unwrap().registration_calls, 1);
    assert!(
        !f.server
            .lock()
            .unwrap()
            .users
            .contains_key("@alice:example.test")
    );
}

#[tokio::test]
async fn history_is_paginated_and_only_active_requests_count_against_capacity() {
    let f = Fixture::prepared().await;
    f.app
        .store
        .lock()
        .await
        .transaction(|s| {
            for i in 0..5200 {
                let id = format!("{i:032x}");
                let status = if i < 5000 { "rejected" } else { "pending" };
                s["accountAccess"]["requests"][&id] = json!({"id":id,"status":status});
            }
            Ok(())
        })
        .unwrap();
    let input = applicant("alice");
    let (status, body) = f.post("/api/account-requests", input.clone(), None).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body["code"], "account_queue_full");
    f.app
        .store
        .lock()
        .await
        .transaction(|s| {
            let requests = s["accountAccess"]["requests"].as_object_mut().unwrap();
            assert_eq!(requests.len(), 200);
            requests.get_mut(&format!("{:032x}", 5000)).unwrap()["status"] = json!("expired");
            Ok(())
        })
        .unwrap();
    assert_eq!(
        f.post("/api/account-requests", input, None).await.0,
        StatusCode::ACCEPTED
    );
    let session = f.session("admin-secret", vec!["palpo.accounts.list"]).await;
    let (_, first) = f.call(&session, "palpo.accounts.list", json!({})).await;
    assert_eq!(first["requests"].as_array().unwrap().len(), 200);
    // The first two pages contain only archived receipts.
    assert_eq!(first["worker"]["activeRequests"], 200);
    assert_eq!(first["worker"]["awaitingDecision"], 199);
    assert_eq!(first["worker"]["pendingResults"], 0);
    assert_eq!(first["next"], format!("{:032x}", 199));
    let (_, second) = f
        .call(
            &session,
            "palpo.accounts.list",
            json!({"after":first["next"]}),
        )
        .await;
    assert_eq!(second["requests"][0]["id"], format!("{:032x}", 200));
    assert_eq!(second["worker"]["activeRequests"], 200);
}

#[tokio::test]
async fn worker_progress_distinguishes_idle_history_outages_and_pending_results() {
    let mut f = Fixture::prepared().await;
    let session = f.session("admin-secret", vec!["palpo.accounts.list"]).await;
    let (_, empty) = f.call(&session, "palpo.accounts.list", json!({})).await;
    assert!(empty["worker"]["lastSuccessfulPassAtMs"].is_u64());
    assert!(empty["worker"]["oldestActiveAgeMs"].is_null());
    let row = f.pending("alice").await;
    f.app
        .store
        .lock()
        .await
        .transaction(|s| {
            let access = &mut s["accountAccess"];
            access["lastCursorChangeAtMs"] = json!(1);
            access["lastSuccessfulPassAtMs"] = json!(1);
            access["requests"][row["id"].as_str().unwrap()]["createdAt"] = json!(1);
            Ok(())
        })
        .unwrap();
    accounts::tick(&f.app).await.unwrap();
    let (_, idle) = f.call(&session, "palpo.accounts.list", json!({})).await;
    let worker = &idle["worker"];
    assert_eq!(worker["activeRequests"], 1);
    assert_eq!(worker["awaitingDecision"], 1);
    assert!(worker["oldestActiveAgeMs"].as_u64().unwrap() > 0);
    assert_eq!(worker["lastCursorChangeAtMs"], 1);
    assert!(worker["lastSuccessfulPassAtMs"].as_u64().unwrap() > 1);
    assert!(worker.get("cursor").is_none());
    f.server.lock().unwrap().state(
        "m.room.member",
        "@intruder:example.test",
        json!({"membership":"join"}),
    );
    assert!(accounts::tick(&f.app).await.is_err());
    f.restart().await;
    let session = f.session("admin-secret", vec!["palpo.accounts.list"]).await;
    let (_, failed) = f.call(&session, "palpo.accounts.list", json!({})).await;
    assert_eq!(failed["ready"], false);
    assert_eq!(
        failed["worker"]["lastSuccessfulPassAtMs"],
        worker["lastSuccessfulPassAtMs"]
    );
    assert_eq!(failed["worker"]["lastCursorChangeAtMs"], 1);
    f.server.lock().unwrap().state(
        "m.room.member",
        "@intruder:example.test",
        json!({"membership":"leave"}),
    );
    f.server
        .lock()
        .unwrap()
        .event(f.decision(&row, "deny"), "@admin:example.test");
    accounts::tick(&f.app).await.unwrap();
    let (_, recovered) = f.call(&session, "palpo.accounts.list", json!({})).await;
    assert_eq!(recovered["ready"], true);
    assert_eq!(recovered["worker"]["activeRequests"], 0);
    assert_eq!(recovered["worker"]["pendingResults"], 1);
    assert!(recovered["worker"]["oldestActiveAgeMs"].is_null());
    assert!(
        recovered["worker"]["lastCursorChangeAtMs"]
            .as_u64()
            .unwrap()
            > 1
    );
    accounts::tick(&f.app).await.unwrap();
    let (_, drained) = f.call(&session, "palpo.accounts.list", json!({})).await;
    assert_eq!(drained["worker"]["pendingResults"], 0);
    let public: Value = TestClient::get("https://operations.test/api/account-access")
        .add_header("host", "operations.test", true)
        .send(&f.service)
        .await
        .take_json()
        .await
        .unwrap();
    assert_eq!(public["ready"], true);
    assert!(public.get("worker").is_none());
}

#[tokio::test]
async fn unsupported_registration_is_terminal_and_replays_the_original_receipt() {
    let mut f = Fixture::prepared().await;
    let row = f.pending("alice").await;
    let id = row["id"].as_str().unwrap();
    f.server
        .lock()
        .unwrap()
        .event(f.decision(&row, "approve"), "@admin:example.test");
    accounts::tick(&f.app).await.unwrap();
    f.server.lock().unwrap().unsupported_registration = true;
    accounts::tick(&f.app).await.unwrap();
    assert_eq!(f.row(id).await["status"], "registration_failed");
    assert!(f.row(id).await["password"].is_null());
    accounts::tick(&f.app).await.unwrap();
    f.restart().await;
    accounts::tick(&f.app).await.unwrap();
    assert_eq!(f.server.lock().unwrap().registration_calls, 1);
    let (_, retry) = f
        .post("/api/account-requests", applicant("alice"), None)
        .await;
    assert_eq!(retry["request"]["status"], "registration_failed");
    let mut changed = applicant("alice");
    changed["reason"] = json!("different");
    assert_eq!(
        f.post("/api/account-requests", changed, None).await.0,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn registration_timeout_budget_switches_to_proof_only_and_keeps_receipts_responsive() {
    let f = Fixture::prepared().await;
    let row = f.pending("alice").await;
    let id = row["id"].as_str().unwrap();
    f.server
        .lock()
        .unwrap()
        .event(f.decision(&row, "approve"), "@admin:example.test");
    accounts::tick(&f.app).await.unwrap();
    f.app
        .store
        .lock()
        .await
        .transaction(|s| {
            s["accountAccess"]["requests"][id]["retryCount"] = json!(7);
            Ok(())
        })
        .unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    f.server.lock().unwrap().pause_registration = Some((started.clone(), release.clone()));
    f.server.lock().unwrap().lose_registration = true;
    let app = f.app.clone();
    let worker = tokio::spawn(async move { accounts::tick(&app).await });
    let timeout = std::time::Duration::from_secs(3);
    tokio::time::timeout(timeout, started.notified())
        .await
        .unwrap();
    let (status, body) = tokio::time::timeout(
        timeout,
        f.post(
            "/api/account-requests/status",
            json!({"id":id, "receipt":"c".repeat(64)}),
            None,
        ),
    )
    .await
    .unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["request"]["status"], "registering");
    release.notify_one();
    worker.await.unwrap().unwrap();
    let checking = f.row(id).await;
    assert_eq!(checking["status"], "reconciling");
    assert!(checking["password"].is_null());
    f.due(id).await;
    accounts::tick(&f.app).await.unwrap();
    assert_eq!(f.row(id).await["status"], "registered");
    assert_eq!(f.server.lock().unwrap().registration_calls, 2);
}

#[tokio::test]
async fn registration_cannot_complete_if_the_request_expires_during_uiaa() {
    let f = Fixture::prepared().await;
    let row = f.pending("alice").await;
    let id = row["id"].as_str().unwrap();
    f.server
        .lock()
        .unwrap()
        .event(f.decision(&row, "approve"), "@admin:example.test");
    accounts::tick(&f.app).await.unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    f.server.lock().unwrap().pause_registration = Some((started.clone(), release.clone()));
    let app = f.app.clone();
    let worker = tokio::spawn(async move { accounts::tick(&app).await });
    tokio::time::timeout(std::time::Duration::from_secs(3), started.notified())
        .await
        .unwrap();
    f.app
        .store
        .lock()
        .await
        .transaction(|s| {
            s["accountAccess"]["requests"][id]["expiresAt"] = json!(now_ms() - 1);
            Ok(())
        })
        .unwrap();
    release.notify_one();
    worker.await.unwrap().unwrap();
    let done = f.row(id).await;
    assert_eq!(done["status"], "expired");
    assert!(done["password"].is_null());
    assert_eq!(f.server.lock().unwrap().registration_calls, 1);
}

#[tokio::test]
async fn signup_rejection_expiry_and_history_upgrade_preserve_terminal_decisions() {
    let mut f = Fixture::prepared().await;
    let row = f.pending("alice").await;
    let id = row["id"].as_str().unwrap();
    f.server.lock().unwrap().state(
        "m.room.history_visibility",
        "",
        json!({"history_visibility":"joined"}),
    );
    f.restart().await;
    accounts::tick(&f.app).await.unwrap();
    let replaced = f.row(id).await;
    assert_ne!(replaced["sourceEventId"], row["sourceEventId"]);
    assert_eq!(
        replaced["supersededSourceEventIds"][0],
        row["sourceEventId"]
    );
    f.server
        .lock()
        .unwrap()
        .event(f.decision(&row, "approve"), "@admin:example.test");
    accounts::tick(&f.app).await.unwrap();
    assert_eq!(f.row(id).await["status"], "pending");
    f.server
        .lock()
        .unwrap()
        .event(f.decision(&replaced, "deny"), "@admin:example.test");
    accounts::tick(&f.app).await.unwrap();
    assert_eq!(f.row(id).await["status"], "rejected");
    assert!(f.row(id).await["password"].is_null());
    let bob = f.pending("bob").await;
    let bob_id = bob["id"].as_str().unwrap();
    f.app
        .store
        .lock()
        .await
        .transaction(|s| {
            s["accountAccess"]["requests"][bob_id]["expiresAt"] = json!(now_ms() - 1);
            Ok(())
        })
        .unwrap();
    f.server
        .lock()
        .unwrap()
        .event(f.decision(&bob, "approve"), "@admin:example.test");
    accounts::tick(&f.app).await.unwrap();
    assert_eq!(f.row(bob_id).await["status"], "expired");
    assert!(f.row(bob_id).await["password"].is_null());
    assert_eq!(f.server.lock().unwrap().registration_calls, 0);
}

#[tokio::test]
async fn signup_navigation_requires_exact_grant_current_admin_and_original_card() {
    let f = Fixture::prepared().await;
    let row = f.pending("alice").await;
    let args = json!({"requestId":row["id"]});
    let readonly = f.session("admin-secret", vec!["palpo.accounts.list"]).await;
    assert_eq!(
        f.call(&readonly, "palpo.accounts.open", args.clone())
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    for actor in ["owner-secret", "other-secret"] {
        let session = f.session(actor, vec!["palpo.accounts.open"]).await;
        assert_eq!(
            f.call(&session, "palpo.accounts.open", args.clone())
                .await
                .0,
            StatusCode::FORBIDDEN
        );
    }
    let session = f.session("admin-secret", vec!["palpo.accounts.open"]).await;
    assert_eq!(
        f.call(
            &session,
            "palpo.accounts.open",
            json!({"requestId":row["id"],"roomId":"!forged:example.test"})
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    let event_id = row["sourceEventId"].as_str().unwrap();
    let source = f.server.lock().unwrap().events[event_id].clone();
    for key in ["tool_args_digest", "request_id", "tool_name"] {
        f.server.lock().unwrap().events.get_mut(event_id).unwrap()["content"]["org.octos.approval_request"]
            [key] = json!("forged");
        assert_eq!(
            f.call(&session, "palpo.accounts.open", args.clone())
                .await
                .0,
            StatusCode::CONFLICT
        );
        f.server
            .lock()
            .unwrap()
            .events
            .insert(event_id.into(), source.clone());
    }
    f.server.lock().unwrap().state(
        "m.room.encryption",
        "",
        json!({"algorithm":"m.megolm.v1.aes-sha2"}),
    );
    assert_eq!(
        f.call(&session, "palpo.accounts.open", args).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(f.server.lock().unwrap().registration_calls, 0);
}

#[tokio::test]
async fn retired_workflow_capabilities_and_routes_are_unavailable() {
    let f = Fixture::new().await;
    for service in [
        "palpo.fleets.install",
        "palpo.inbox.decide",
        "palpo.catalog.list",
        "palpo.requests.create",
        "palpo.agents.control",
    ] {
        let (status, _) = f
            .post(
                "/_palpo/miniapp/v1/session",
                json!({"appId":api::APP_ID,"bundleDigest":"d".repeat(64),"services":[service]}),
                Some("admin-secret"),
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{service}");
    }
    for path in [
        "/_palpo/miniapp/v1/association-start",
        "/_palpo/miniapp/v1/association-status",
        "/_palpo/miniapp/v1/association-request",
    ] {
        assert_eq!(
            f.post(path, json!({}), Some("admin-secret")).await.0,
            StatusCode::NOT_FOUND
        );
    }
    for path in [
        "/api/fleet/v2/hf_00000000000000000000000000000000/poll",
        "/api/relay/v2/hf_00000000000000000000000000000000/_matrix/app/v1/transactions/retired",
    ] {
        let response = TestClient::get(format!("https://operations.test{path}"))
            .send(&f.service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::NOT_FOUND));
    }
    assert_eq!(f.server.lock().unwrap().registration_calls, 0);
}

#[tokio::test]
async fn account_sessions_keep_scopes_revalidation_and_independent_disconnect() {
    let f = Fixture::prepared().await;
    let session = f
        .session(
            "admin-secret",
            vec![
                "palpo.accounts.list",
                "palpo.session.open",
                "palpo.session.disconnect",
            ],
        )
        .await;
    let (status, identity) = f.call(&session, "palpo.session.open", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(identity["features"], json!({"accounts":true}));
    assert_eq!(
        identity["services"],
        json!([
            "palpo.accounts.list",
            "palpo.session.open",
            "palpo.session.disconnect",
        ])
    );
    assert_eq!(
        f.call(&session, "palpo.accounts.list", json!({})).await.0,
        StatusCode::OK
    );
    f.server
        .lock()
        .unwrap()
        .users
        .insert("@admin:example.test".into(), json!({"admin":false}));
    assert_eq!(
        f.call(&session, "palpo.accounts.list", json!({})).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        f.call(&session, "palpo.session.disconnect", json!({}))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        f.call(&session, "palpo.session.open", json!({})).await.0,
        StatusCode::UNAUTHORIZED
    );
    // Disconnect revoked only the app session; the same Matrix token is usable.
    let fresh = f.session("admin-secret", vec!["palpo.session.open"]).await;
    assert_eq!(
        f.call(&fresh, "palpo.session.open", json!({})).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn signup_public_receipts_changes_origins_and_rate_limits_fail_closed() {
    let f = Fixture::new().await;
    let input = applicant("alice");
    assert_eq!(
        f.post("/api/account-requests", input.clone(), None).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    accounts::tick(&f.app).await.unwrap();
    assert_eq!(
        f.post("/api/account-requests", input.clone(), None).await.0,
        StatusCode::ACCEPTED
    );
    let mut changed = input.clone();
    changed["password"] = json!("different password!");
    assert_eq!(
        f.post("/api/account-requests", changed, None).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        f.post(
            "/api/account-requests/status",
            json!({"id":input["id"],"receipt":"d".repeat(64)}),
            None
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    let response = TestClient::post("https://operations.test/api/account-requests")
        .add_header("host", "operations.test", true)
        .add_header("origin", "https://foreign.test", true)
        .json(&input)
        .send(&f.service)
        .await;
    assert_eq!(response.status_code, Some(StatusCode::FORBIDDEN));
    for i in 0..30 {
        let mut response = TestClient::post("https://operations.test/api/account-requests")
            .add_header("host", "operations.test", true)
            .add_header("x-forwarded-for", format!("10.0.0.{i}"), true)
            .json(&input)
            .send(&f.service)
            .await;
        if i == 29 {
            assert_eq!(response.status_code, Some(StatusCode::TOO_MANY_REQUESTS));
            assert_eq!(
                response.take_json::<Value>().await.unwrap()["code"],
                "account_rate_limited"
            );
        }
    }
}
