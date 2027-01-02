mod account;
mod admin;
mod appservice;
mod auth;
mod delayed_event;
mod device;
mod directory;
mod key;
mod oidc;
mod presence;
mod profile;
mod profile_query;
#[cfg(test)]
mod protocol_gaps_review_tests;
mod push_rule;
mod pusher;
mod register;
#[cfg(feature = "unstable-msc1763")]
mod retention;
mod room;
mod room_key;
#[cfg(test)]
mod route_rate_remote_media_review_tests;
mod rtc;
mod session;
pub mod sync_msc4186;
mod sync_v3;
#[cfg(feature = "sync-v4")]
mod sync_v4;
mod third_party;
mod to_device;
mod unstable;
mod user;
mod user_directory;
mod voip;

pub(crate) mod media;

use std::collections::{BTreeMap, BTreeSet};

use horme::RunQueryDsl;
use salvo::extract::*;
#[cfg(feature = "openapi")]
use salvo::oapi::ToParameters;
use salvo::prelude::*;
use serde::Deserialize;
use serde_json::json;

use crate::config;
use crate::core::client::discovery::capabilities::{
    AccountModerationCapability, Capabilities, CapabilitiesResBody, ChangePasswordCapability,
    ProfileFieldsCapability, RoomVersionStability, RoomVersionsCapability,
    ThirdPartyIdChangesCapability,
};
use crate::core::client::discovery::versions::{Server, VersionsResBody};
use crate::core::client::push::{Notification, NotificationsResBody};
use crate::core::client::search::{ResultCategories, SearchReqArgs, SearchReqBody, SearchResBody};
use crate::core::push::{Action, HighlightTweakValue, Tweak};
use crate::routing::prelude::*;

pub fn router() -> Router {
    router_inner()
}

fn router_inner() -> Router {
    let mut client = crate::routing::tagged(Router::with_path("client"), "client");
    for v in ["v3", "v1", "r0"] {
        client = client
            .push(
                Router::with_path(v)
                    .push(admin::authed_router())
                    .push(account::public_router())
                    .push(profile::public_router())
                    .push(register::public_router())
                    .push(session::public_router())
                    .push(directory::public_router())
                    .push(media::self_auth_router())
                    .push(
                        Router::with_path("publicRooms")
                            .hoop(optional_auth_by_access_token)
                            .hoop(hoops::limit_rate)
                            .get(room::get_public_rooms)
                            .post(room::get_filtered_public_rooms),
                    ),
            )
            .push(
                Router::with_path(v)
                    .hoop(hoops::auth_by_access_token)
                    .push(account::authed_router())
                    .push(register::authed_router())
                    .push(session::authed_router())
                    .push(device::authed_router())
                    .push(room_key::authed_router())
                    .push(room::authed_router())
                    .push(user::authed_router())
                    .push(directory::authed_router())
                    .push(user_directory::authed_router())
                    .push(key::authed_router())
                    .push(profile::authed_router())
                    .push(voip::authed_router())
                    .push(appservice::authed_router())
                    .push(third_party::authed_router())
                    .push(to_device::authed_router())
                    .push(auth::authed_router())
                    .push(pusher::authed_router())
                    .push(push_rule::authed_router())
                    .push(presence::authed_router())
                    .push(Router::with_path("joined_rooms").get(room::membership::joined_rooms))
                    .push(
                        Router::with_path("join/{room_id_or_alias}")
                            .post(room::membership::join_room_by_id_or_alias),
                    )
                    .push(
                        Router::with_path("createRoom")
                            .hoop(hoops::limit_rate)
                            .post(room::create_room),
                    )
                    .push(Router::with_path("notifications").get(get_notifications))
                    .push(Router::with_path("sync").get(sync_v3::sync_events_v3))
                    .push(
                        Router::with_path("dehydrated_device")
                            .get(device::dehydrated)
                            .put(device::upsert_dehydrated)
                            .delete(device::delete_dehydrated)
                            .push(
                                Router::with_path("{device_id}/events")
                                    .get(to_device::for_dehydrated)
                                    .post(to_device::for_dehydrated_legacy),
                            ),
                    ),
            )
            .push(
                Router::with_path(v)
                    .hoop(hoops::auth_by_access_token)
                    .push(
                        Router::with_path("search")
                            .hoop(hoops::limit_rate)
                            .post(search),
                    )
                    .push(Router::with_path("capabilities").get(get_capabilities))
                    .push(
                        Router::with_path("knock/{room_id_or_alias}")
                            .hoop(hoops::limit_rate)
                            .post(room::knock_room),
                    ),
            )
    }
    #[cfg(feature = "sync-v4")]
    let client = client.push(
        Router::with_path("v4/sync")
            .hoop(hoops::auth_by_access_token)
            .post(sync_v4::sync),
    );
    client
        .push(
            Router::with_path("v3")
                .hoop(hoops::auth_by_access_token)
                .hoop(hoops::limit_rate)
                .push(delayed_event::ScheduleDelayedEvent::V3.router()),
        )
        .push(
            Router::with_path("v1")
                .hoop(hoops::auth_by_access_token)
                .hoop(hoops::limit_rate)
                .push(delayed_event::management_router()),
        )
        .push(
            Router::with_path("v1/rtc/transports")
                .hoop(hoops::auth_by_access_token)
                .get(rtc::stable_transports),
        )
        .push(
            Router::with_path("v1").push(user::stable_v1_router()).push(
                Router::with_path("room_summary/{room_id_or_alias}")
                    .hoop(hoops::auth_by_access_token)
                    .hoop(hoops::limit_rate)
                    .get(room::summary::get_summary),
            ),
        )
        .push(Router::with_path("versions").get(supported_versions))
        .push(
            Router::with_path("v1/auth_metadata")
                .hoop(hoops::limit_rate)
                .get(unstable::auth_metadata),
        )
        .push(
            Router::with_path("oidc")
                .hoop(hoops::limit_rate)
                .push(Router::with_path("status").get(oidc::oidc_status))
                .push(Router::with_path("auth").get(oidc::oidc_auth))
                .push(Router::with_path("callback").get(oidc::oidc_callback))
                .push(Router::with_path("login").post(oidc::oidc_login)),
        )
        .push(unstable::router())
}

#[handler]
async fn optional_auth_by_access_token(
    aa: AuthArgs,
    req: &mut Request,
    depot: &mut Depot,
    res: &mut Response,
    ctrl: &mut FlowCtrl,
) {
    if aa.authorization.is_some() || aa.access_token.is_some() {
        hoops::auth_by_access_token
            .handle(req, depot, res, ctrl)
            .await;
    }
}

/// #POST /_matrix/client/r0/search
/// Searches rooms for messages.
///
/// - Only searches rooms the user is currently joined to, and only returns events the user may see
///   under the room's history visibility
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn search(
    _aa: AuthArgs,
    args: SearchReqArgs,
    body: JsonBody<SearchReqBody>,
    depot: &mut Depot,
) -> JsonResult<SearchResBody> {
    let authed = depot.authed_info()?;

    let Some(search_criteria) = body.search_categories.room_events.as_ref() else {
        return json_ok(SearchResBody::new(ResultCategories::new()));
    };
    let room_events = crate::event::search::search_pdus(
        authed.user_id(),
        authed.device_id(),
        search_criteria,
        args.next_batch.as_deref(),
    )
    .await?;
    json_ok(SearchResBody::new(ResultCategories { room_events }))
}

/// #GET /_matrix/client/r0/capabilities
/// Get information on the supported feature set and other relevent capabilities of this server.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
fn get_capabilities(_aa: AuthArgs, depot: &mut Depot) -> JsonResult<CapabilitiesResBody> {
    let mut available = BTreeMap::new();
    let conf = crate::config::get();
    let authed = depot.authed_info()?;
    let account_moderation = AccountModerationCapability::new(authed.is_admin(), authed.is_admin());
    for room_version in &*config::UNSTABLE_ROOM_VERSIONS {
        available.insert(room_version.clone(), RoomVersionStability::Unstable);
    }
    for room_version in &*config::STABLE_ROOM_VERSIONS {
        available.insert(room_version.clone(), RoomVersionStability::Stable);
    }
    let change_password_enabled = conf.enabled_delegated_auth().is_none();
    let mut capabilities = Capabilities {
        room_versions: RoomVersionsCapability {
            default: conf.default_room_version.clone(),
            available,
        },
        change_password: ChangePasswordCapability {
            enabled: change_password_enabled,
        },
        thirdparty_id_changes: ThirdPartyIdChangesCapability::new(false),
        profile_fields: Some(ProfileFieldsCapability::new(true)),
        account_moderation,
        ..Default::default()
    };
    #[cfg(feature = "unstable-msc4540")]
    {
        capabilities.admin = Some(
            crate::core::client::discovery::capabilities::AdminCapability {
                // Eligibility comes from the same provisioned account policy as enforcement,
                // rather than the scopes already granted to this token.
                allowed_scopes: if authed.is_admin() {
                    vec![crate::hoops::ADMIN_SCOPE.to_owned()]
                } else {
                    Vec::new()
                },
            },
        );
    }
    if conf.delayed_events.enable {
        let limits = json!({
            "max_delay_ms": conf.delayed_events.max_delay_ms,
            "max_scheduled": conf.delayed_events.max_scheduled,
        });
        capabilities
            .custom_capabilities
            .insert("m.delayed_events".to_owned(), limits.clone());
        capabilities
            .custom_capabilities
            .insert("org.matrix.msc4140.delayed_events".to_owned(), limits);
    }
    json_ok(CapabilitiesResBody { capabilities })
}

/// #GET /_matrix/client/versions
/// Get the versions of the specification and unstable features supported by this server.
///
/// - Versions take the form MAJOR.MINOR.PATCH
/// - Only the latest PATCH release will be reported for each MAJOR.MINOR value
/// - Unstable features are namespaced and may include version information in their name
///
/// Note: Unstable features are used while developing new features. Clients should avoid using
/// unstable features in their stable releases
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
fn supported_versions() -> JsonResult<VersionsResBody> {
    let mut body = supported_versions_body(config::get().delayed_events.enable);
    #[cfg(feature = "unstable-msc4560")]
    if config::get().enable_stripped_state {
        body.unstable_features
            .insert("org.continuwuity.msc4560".to_owned(), true);
    }
    if config::get().rtc.enabled {
        for flag in ["org.matrix.msc4143", "org.matrix.msc4143.stable"] {
            body.unstable_features.insert(flag.to_owned(), true);
        }
    }
    #[cfg(feature = "unstable-msc1763")]
    if crate::retention::enabled() {
        body.unstable_features
            .insert("org.matrix.msc1763".to_owned(), true);
    }
    body.unstable_features.insert(
        "org.palpo.registration.email_otp".to_owned(),
        config::get().registration_email.is_some(),
    );
    if config::get().enable_batch_profile_queries {
        body.unstable_features
            .insert("org.matrix.msc4536".to_owned(), true);
    }
    json_ok(body)
}

/// Client-Server specification versions whose behavior has been reviewed for
/// Palpo's `/versions` advertisement.
///
/// Keep this declaration independent from `MatrixVersion`: understanding a
/// protocol version for outgoing requests does not imply full server support.
const SUPPORTED_MATRIX_VERSIONS: &[&str] = &[
    "r0.5.0", "r0.6.0", "v1.1", "v1.2", "v1.3", "v1.4", "v1.5", "v1.6", "v1.7", "v1.8", "v1.9",
    "v1.10", "v1.11", "v1.12",
];

/// Builds the `/versions` body.
///
/// `delayed_events` is passed in rather than read from the global config so this stays a pure
/// function that unit tests can drive both ways.
fn supported_versions_body(delayed_events: bool) -> VersionsResBody {
    let mut unstable_features = BTreeMap::from_iter([
        ("org.matrix.e2e_cross_signing".to_owned(), true),
        ("org.matrix.msc2285.stable".to_owned(), true), /* private read receipts (https://github.com/matrix-org/matrix-spec-proposals/pull/2285) */
        ("uk.half-shot.msc2666.query_mutual_rooms".to_owned(), true), /* query mutual rooms (https://github.com/matrix-org/matrix-spec-proposals/pull/2666) */
        (
            "uk.half-shot.msc2666.query_mutual_rooms.stable".to_owned(),
            true,
        ),
        ("org.matrix.msc2836".to_owned(), true), /* threading/threads (https://github.com/matrix-org/matrix-spec-proposals/pull/2836) */
        ("org.matrix.msc2946".to_owned(), true), /* spaces/hierarchy summaries (https://github.com/matrix-org/matrix-spec-proposals/pull/2946) */
        ("org.matrix.msc3026.busy_presence".to_owned(), true), /* busy presence status (https://github.com/matrix-org/matrix-spec-proposals/pull/3026) */
        ("org.matrix.msc3827".to_owned(), true), /* filtering of /publicRooms by room type (https://github.com/matrix-org/matrix-spec-proposals/pull/3827) */
        ("org.matrix.msc3952_intentional_mentions".to_owned(), true), /* intentional mentions (https://github.com/matrix-org/matrix-spec-proposals/pull/3952) */
        ("org.matrix.msc3575".to_owned(), true), /* sliding sync (https://github.com/matrix-org/matrix-spec-proposals/pull/3575/files#r1588877046) */
        ("org.matrix.msc3916.stable".to_owned(), true), /* authenticated media (https://github.com/matrix-org/matrix-spec-proposals/pull/3916) */
        ("org.matrix.msc4180".to_owned(), true), /* stable flag for 3916 (https://github.com/matrix-org/matrix-spec-proposals/pull/4180) */
        ("uk.tcpip.msc4133".to_owned(), true), /* Extending User Profile API with Key:Value Pairs (https://github.com/matrix-org/matrix-spec-proposals/pull/4133) */
        ("uk.tcpip.msc4133.stable".to_owned(), true), // profile fields also use stable `/v3` routes
        ("us.cloke.msc4175".to_owned(), true), /* Profile field for user time zone (https://github.com/matrix-org/matrix-spec-proposals/pull/4175) */
        ("org.matrix.simplified_msc3575".to_owned(), true), /* Simplified Sliding sync (https://github.com/matrix-org/matrix-spec-proposals/pull/4186) */
        ("uk.timedout.msc4323".to_owned(), true),           // Account suspension and locking.
        ("org.matrix.msc4354".to_owned(), true), /* Sticky events (https://github.com/matrix-org/matrix-spec-proposals/pull/4354) */
        ("org.matrix.msc4380.stable".to_owned(), true), // Stable invite blocking.
        ("net.zemos.msc4383".to_owned(), true), /* Homeserver implementation metadata (https://github.com/matrix-org/matrix-spec-proposals/pull/4383) */
    ]);

    #[cfg(feature = "unstable-msc4494")]
    unstable_features.insert("uk.timedout.msc4494".to_owned(), true);

    if delayed_events {
        // delayed events (https://github.com/matrix-org/matrix-spec-proposals/pull/4140)
        unstable_features.insert("org.matrix.msc4140".to_owned(), true);
        unstable_features.insert("org.matrix.msc4140.stable".to_owned(), true);
    }

    #[cfg(feature = "unstable-msc4484")]
    unstable_features.insert("org.continuwuity.msc4484.unstable".to_owned(), true);

    // Selective presence is privacy-sensitive: advertising it while only part of the
    // behaviour exists would tell clients their presence is restricted when it is not, so
    // it is only advertised when the whole feature is compiled in.
    // Selective presence (https://github.com/matrix-org/matrix-spec-proposals/pull/4495)
    #[cfg(feature = "unstable-msc4495")]
    unstable_features.insert("org.continuwuity.presence_v2.msc4495".to_owned(), true);
    #[cfg(feature = "unstable-msc4532")]
    unstable_features.insert("org.continuwuity.presence_v2.msc4532".to_owned(), true);
    #[cfg(feature = "unstable-msc4559")]
    unstable_features.insert("org.continuwuity.presence_v2.msc4559".to_owned(), true);

    #[cfg(feature = "sync-v4")]
    {
        unstable_features.insert(
            crate::core::client::sync_events::v4::FEATURE_FLAG.to_owned(),
            true,
        );
        unstable_features.insert("org.matrix.msc4508.stable".to_owned(), true);
        unstable_features.insert("org.matrix.msc4538.stable".to_owned(), true);
        unstable_features.insert("org.matrix.msc4543.stable".to_owned(), true);
        unstable_features.insert("org.matrix.msc4548.stable".to_owned(), true);
        unstable_features.insert("org.matrix.msc4551.stable".to_owned(), true);
    }

    // Only advertised when the extension is actually compiled in, so a build without it
    // does not promise a sliding sync extension it will silently ignore.
    // Profile updates in sliding sync (https://github.com/matrix-org/matrix-spec-proposals/pull/4262)
    #[cfg(feature = "unstable-msc4262")]
    unstable_features.insert("org.matrix.msc4262".to_owned(), true);

    VersionsResBody {
        versions: SUPPORTED_MATRIX_VERSIONS
            .iter()
            .map(|version| (*version).to_owned())
            .collect(),
        unstable_features,
        server: Some(Server::new(
            "Palpo".to_owned(),
            crate::info::version().to_owned(),
        )),
    }
}

#[cfg(test)]
mod supported_versions_tests {
    use serde_json::{json, to_value as to_json_value};

    use super::{SUPPORTED_MATRIX_VERSIONS, supported_versions_body};

    #[test]
    fn sync_v4_flags_are_advertised_only_when_built_in() {
        let features = supported_versions_body(false).unstable_features;
        let expected = cfg!(feature = "sync-v4").then_some(true);
        for flag in [
            "org.matrix.simplified_msc3575.stable",
            "org.matrix.msc4508.stable",
            "org.matrix.msc4538.stable",
            "org.matrix.msc4543.stable",
            "org.matrix.msc4548.stable",
            "org.matrix.msc4551.stable",
        ] {
            assert_eq!(features.get(flag).copied(), expected, "flag {flag}");
        }
    }

    #[test]
    fn msc4484_is_advertised_only_when_built_in() {
        let advertised = supported_versions_body(false)
            .unstable_features
            .get("org.continuwuity.msc4484.unstable")
            .copied();
        assert_eq!(
            advertised,
            cfg!(feature = "unstable-msc4484").then_some(true)
        );
    }

    #[test]
    fn advertised_versions_are_explicitly_reviewed() {
        let body = supported_versions_body(false);

        assert_eq!(
            body.versions,
            SUPPORTED_MATRIX_VERSIONS
                .iter()
                .map(|version| (*version).to_owned())
                .collect::<Vec<_>>()
        );
        assert!(!body.versions.iter().any(|version| version == "v1.19"));
    }

    #[test]
    fn advertises_msc4133_profile_fields_on_the_stable_prefix() {
        let body = supported_versions_body(false);

        assert_eq!(body.unstable_features.get("uk.tcpip.msc4133"), Some(&true));
        assert_eq!(
            body.unstable_features.get("uk.tcpip.msc4133.stable"),
            Some(&true)
        );
    }

    #[test]
    fn includes_msc4383_server_metadata_and_feature_flag() {
        let body = supported_versions_body(false);
        let server = body.server.as_ref().unwrap();

        assert_eq!(body.unstable_features.get("net.zemos.msc4383"), Some(&true));
        assert_eq!(server.name, "Palpo");
        assert!(!server.version.is_empty());
        assert_eq!(
            to_json_value(server).unwrap(),
            json!({ "name": "Palpo", "version": server.version })
        );
    }

    /// MSC4140 is only advertised when delayed events are actually enabled.
    #[test]
    fn msc4140_flag_tracks_the_delayed_events_setting() {
        for flag in ["org.matrix.msc4140", "org.matrix.msc4140.stable"] {
            assert_eq!(
                supported_versions_body(false).unstable_features.get(flag),
                None
            );
            assert_eq!(
                supported_versions_body(true).unstable_features.get(flag),
                Some(&true)
            );
        }
    }

    /// MSC4262 is only promised when the sliding sync extension is compiled in, so a build
    /// without it does not advertise an extension it would silently ignore.
    #[test]
    fn msc4262_is_advertised_only_when_built_in() {
        let advertised = supported_versions_body(false)
            .unstable_features
            .get("org.matrix.msc4262")
            .copied();

        #[cfg(feature = "unstable-msc4262")]
        assert_eq!(advertised, Some(true));
        #[cfg(not(feature = "unstable-msc4262"))]
        assert_eq!(advertised, None);
    }

    #[test]
    fn membership_invite_blocking_is_advertised_only_when_enabled() {
        let body = supported_versions_body(false);
        let advertised = body.unstable_features.get("uk.timedout.msc4494");
        #[cfg(feature = "unstable-msc4494")]
        assert_eq!(advertised, Some(&true));
        #[cfg(not(feature = "unstable-msc4494"))]
        assert_eq!(advertised, None);
    }

    #[test]
    fn advertises_stable_mutual_rooms_endpoint() {
        let body = supported_versions_body(false);

        assert_eq!(
            body.unstable_features
                .get("uk.half-shot.msc2666.query_mutual_rooms.stable"),
            Some(&true)
        );
    }
}

#[cfg(test)]
mod router_tests {
    use salvo::http::{Method, Request};
    use salvo::routing::PathState;

    use super::router_inner;

    /// Resolve `path` against the client router without running any handler.
    async fn is_routed(method: Method, path: &str) -> bool {
        let router = router_inner();
        let mut req = Request::default();
        *req.method_mut() = method;
        let mut path_state = PathState::from_owned_path(path.to_owned());
        router.detect(&mut req, &mut path_state).await.is_some()
    }

    #[tokio::test]
    async fn current_delayed_event_routes_are_registered() {
        let prefix = "/client/unstable/org.matrix.msc4140";
        let schedule = "/rooms/!room:example.org/delayed_event/m.room.message/txn";
        for version in ["/client/v3", prefix] {
            assert!(is_routed(Method::PUT, &format!("{version}{schedule}")).await);
        }
        for version in ["/client/v1", "/client/r0"] {
            assert!(!is_routed(Method::PUT, &format!("{version}{schedule}")).await);
        }
        assert!(is_routed(Method::GET, "/client/v1/delayed_events/delay-id").await);
        assert!(is_routed(Method::POST, "/client/v1/delayed_events/delay-id/restart").await);
        assert!(is_routed(Method::GET, &format!("{prefix}/delayed_events/delay-id")).await);
        assert!(
            is_routed(
                Method::POST,
                &format!("{prefix}/delayed_events/delay-id/cancel")
            )
            .await
        );
    }

    #[tokio::test]
    async fn delete_devices_is_a_sibling_of_devices() {
        for version in ["v3", "r0"] {
            assert!(is_routed(Method::POST, &format!("/client/{version}/delete_devices")).await);
        }
        assert!(!is_routed(Method::POST, "/client/v3/devices/delete_devices").await);
    }

    #[tokio::test]
    async fn devices_endpoints_are_still_routed() {
        assert!(is_routed(Method::GET, "/client/v3/devices").await);
        assert!(is_routed(Method::GET, "/client/v3/devices/ABCDEF").await);
        assert!(is_routed(Method::PUT, "/client/v3/devices/ABCDEF").await);
        assert!(is_routed(Method::DELETE, "/client/v3/devices/ABCDEF").await);
    }

    #[tokio::test]
    async fn msc4133_profile_fields_are_served_on_the_unstable_prefix() {
        const FIELD: &str = "/client/unstable/uk.tcpip.msc4133/profile/@alice:example.org/chat.commet.profile_banner";

        assert!(
            is_routed(
                Method::GET,
                "/client/unstable/uk.tcpip.msc4133/profile/@alice:example.org"
            )
            .await
        );
        assert!(is_routed(Method::GET, FIELD).await);
        assert!(is_routed(Method::PUT, FIELD).await);
        assert!(is_routed(Method::DELETE, FIELD).await);
    }

    #[tokio::test]
    async fn standard_profile_fields_support_delete() {
        for field in ["displayname", "avatar_url"] {
            let path = format!("/client/v3/profile/@alice:example.org/{field}");
            assert!(is_routed(Method::PUT, &path).await);
            assert!(is_routed(Method::DELETE, &path).await);
        }
    }
}

#[cfg_attr(feature = "openapi", derive(ToParameters))]
#[cfg_attr(not(feature = "openapi"), derive(salvo::prelude::Extractible))]
#[cfg_attr(
    not(feature = "openapi"),
    salvo(extract(default_source(from = "query")))
)]
#[derive(Deserialize, Debug)]
struct NotificationsReqArgs {
    /// Pagination token given to retrieve the next set of events.
    #[cfg_attr(feature = "openapi", salvo(parameter(parameter_in = Query)))]
    #[serde(default)]
    from: Option<String>,

    /// Limit on the number of events to return in this request.
    #[cfg_attr(feature = "openapi", salvo(parameter(parameter_in = Query)))]
    #[serde(default)]
    limit: Option<usize>,

    /// Supply `"highlight"` to return only events with the highlight tweak set.
    #[cfg_attr(feature = "openapi", salvo(parameter(parameter_in = Query)))]
    #[serde(default)]
    only: Option<String>,
}

/// #GET /_matrix/client/v3/notifications
/// Paginate through the list of events that the user has been notified about.
#[cfg_attr(feature = "openapi", endpoint)]
#[cfg_attr(not(feature = "openapi"), salvo::handler)]
async fn get_notifications(
    _aa: AuthArgs,
    args: NotificationsReqArgs,
    depot: &mut Depot,
) -> JsonResult<NotificationsResBody> {
    let authed = depot.authed_info()?;
    let user_id = authed.user_id();
    let device_id = authed.device_id();

    let from_sn = match args.from.as_deref() {
        Some(token) => {
            let sn = token
                .parse::<i64>()
                .map_err(|_| MatrixError::invalid_param("Invalid pagination token."))?;
            Some(sn)
        }
        None => None,
    };

    let limit = args.limit.unwrap_or(20).min(100);
    if limit == 0 {
        return json_ok(NotificationsResBody::new(Vec::new()));
    }
    let only_highlight = args.only.as_deref() == Some("highlight");

    let batch_size = (limit + 1).clamp(32, 200);
    let mut scan_sn = from_sn;
    let mut seen_events = BTreeSet::new();
    let mut ruleset = None;
    let mut room_ctx_cache: BTreeMap<
        OwnedRoomId,
        (
            Option<crate::core::events::room::power_levels::RoomPowerLevels>,
            u64,
        ),
    > = BTreeMap::new();
    let mut collected: Vec<(i64, Notification)> = Vec::with_capacity(limit + 1);

    #[allow(clippy::redundant_field_names)]
    #[derive(diesel::QueryableByName)]
    struct SeenReceipt {
        #[diesel(sql_type = diesel::sql_types::Bool)]
        seen: bool,
    }

    #[allow(clippy::redundant_field_names)]
    #[derive(diesel::QueryableByName)]
    struct NotificationCandidateRow {
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        event_sn: i64,
        #[diesel(sql_type = diesel::sql_types::Text)]
        room_id: String,
        #[diesel(sql_type = diesel::sql_types::Text)]
        event_id: String,
        #[diesel(sql_type = diesel::sql_types::Text)]
        profile_tag: String,
        #[diesel(sql_type = diesel::sql_types::Text)]
        actions_json: String,
        #[diesel(sql_type = diesel::sql_types::Bool)]
        highlight: bool,
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
        thread_id: Option<String>,
    }

    while collected.len() <= limit {
        let rows = diesel::sql_query(
            "WITH combined AS ( \
                 SELECT \
                     s.created_at AS event_sn, \
                     s.value->>'room_id' AS room_id, \
                     s.value->>'event_id' AS event_id, \
                     COALESCE(s.value->>'profile_tag', '') AS profile_tag, \
                     COALESCE((s.value->'actions')::text, '[]') AS actions_json, \
                     (s.session_type = 'notification_highlight' \
                      OR COALESCE((s.value->>'highlight')::boolean, false)) AS highlight, \
                     NULLIF(s.value->>'thread_id', '') AS thread_id \
                 FROM user_sessions AS s \
                 WHERE s.user_id = $1 \
                   AND s.session_type IN ('notification', 'notification_highlight') \
                   AND ($2::bigint IS NULL OR s.created_at < $2) \
                   AND (NOT $3 OR s.session_type = 'notification_highlight' \
                        OR COALESCE((s.value->>'highlight')::boolean, false)) \
                 UNION ALL \
                 SELECT \
                     a.event_sn AS event_sn, \
                     a.room_id AS room_id, \
                     a.event_id AS event_id, \
                     a.profile_tag AS profile_tag, \
                     a.actions::text AS actions_json, \
                     a.highlight AS highlight, \
                     a.thread_id AS thread_id \
                 FROM event_push_actions AS a \
                 WHERE a.user_id = $1 \
                   AND ($2::bigint IS NULL OR a.event_sn < $2) \
                   AND (CASE WHEN $3 THEN a.highlight ELSE (a.notify OR a.highlight) END) \
             ), \
             dedup AS ( \
                 SELECT DISTINCT ON (c.event_sn, c.event_id) \
                     c.event_sn, \
                     c.room_id, \
                     c.event_id, \
                     c.profile_tag, \
                     c.actions_json, \
                     c.highlight, \
                     c.thread_id \
                 FROM combined AS c \
                 INNER JOIN events AS e ON e.id = c.event_id \
                 WHERE c.room_id IS NOT NULL \
                   AND c.event_id IS NOT NULL \
                   AND NOT e.is_redacted \
                   AND NOT e.is_rejected \
                   AND NOT e.is_outlier \
                   AND NOT e.soft_failed \
                   AND NOT EXISTS ( \
                       SELECT 1 FROM event_retention_expired AS exp WHERE exp.event_id = e.id \
                   ) \
                   AND NOT COALESCE(( \
                       SELECT ru.forgotten \
                       FROM room_users AS ru \
                       WHERE ru.user_id = $1 AND ru.room_id = c.room_id \
                       ORDER BY ru.id DESC \
                       LIMIT 1 \
                   ), false) \
                 ORDER BY c.event_sn DESC, c.event_id DESC, c.highlight DESC \
             ) \
             SELECT event_sn, room_id, event_id, profile_tag, actions_json, highlight, thread_id \
             FROM dedup \
             ORDER BY event_sn DESC, event_id DESC \
             LIMIT $4",
        )
        .bind::<diesel::sql_types::Text, _>(user_id.as_str())
        .bind::<diesel::sql_types::Nullable<diesel::sql_types::BigInt>, _>(scan_sn)
        .bind::<diesel::sql_types::Bool, _>(only_highlight)
        .bind::<diesel::sql_types::BigInt, _>(batch_size as i64)
        .load::<NotificationCandidateRow>(&mut crate::data::db())
        .await?;

        if rows.is_empty() {
            break;
        }
        let exhausted = rows.len() < batch_size;
        if let Some(last) = rows.last() {
            scan_sn = Some(last.event_sn);
        }

        for candidate in rows {
            let event_sn = candidate.event_sn;
            let Ok(room_id) = RoomId::parse(&candidate.room_id) else {
                continue;
            };
            let Ok(event_id) = EventId::parse(&candidate.event_id) else {
                continue;
            };
            let profile_tag = candidate.profile_tag;
            let highlight = candidate.highlight;
            let thread_id = candidate
                .thread_id
                .as_deref()
                .and_then(|s| EventId::parse(s).ok());
            if !seen_events.insert(event_id.clone()) {
                continue;
            }
            let Ok(mut pdu) = crate::room::timeline::get_pdu(&event_id).await else {
                continue;
            };
            if pdu.room_id != room_id || pdu.is_outlier || pdu.soft_failed {
                continue;
            }
            if !pdu.user_can_see(user_id).await.unwrap_or(false) {
                continue;
            }
            pdu.load_thread_summary_for(user_id).await;
            let event = pdu.to_sync_room_event_for(user_id, device_id);

            let mut actions = serde_json::from_str::<Vec<Action>>(&candidate.actions_json)
                .ok()
                .unwrap_or_default();
            if actions.is_empty() {
                if ruleset.is_none() {
                    ruleset = Some(crate::user::get_push_rules(user_id).await?.global);
                }
                if !room_ctx_cache.contains_key(&room_id) {
                    let pls = crate::room::get_power_levels(&room_id).await.ok();
                    let members = crate::room::joined_member_count(&room_id)
                        .await
                        .unwrap_or(0);
                    room_ctx_cache.insert(room_id.clone(), (pls, members));
                }
                if let (Some(rules), Some((Some(pls), members))) =
                    (ruleset.as_ref(), room_ctx_cache.get(&room_id))
                    && let Ok(evaluated) = crate::data::user::pusher::get_actions(
                        user_id, rules, pls, &event, &room_id, *members,
                    )
                    .await
                    && !evaluated.is_empty()
                {
                    actions = evaluated.to_vec();
                }
                if actions.is_empty() {
                    actions.push(Action::Notify);
                    if highlight {
                        actions.push(Action::SetTweak(Tweak::Highlight(HighlightTweakValue::Yes)));
                    }
                }
            }

            let scope = thread_id.as_deref().map_or("main", EventId::as_str);
            let read = diesel::sql_query(
                "SELECT EXISTS (SELECT 1 FROM event_receipts \
                 WHERE user_id = $1 AND room_id = $2 AND event_sn >= $3 \
                 AND ty IN ('m.read', 'm.read.private') \
                 AND COALESCE(json_data->>'thread_id', '') IN ('', $4)) AS seen",
            )
            .bind::<diesel::sql_types::Text, _>(user_id.as_str())
            .bind::<diesel::sql_types::Text, _>(room_id.as_str())
            .bind::<diesel::sql_types::BigInt, _>(event_sn)
            .bind::<diesel::sql_types::Text, _>(scope)
            .get_result::<SeenReceipt>(&mut crate::data::db())
            .await
            .map(|r| r.seen)
            .unwrap_or(false);

            collected.push((
                event_sn,
                Notification {
                    actions,
                    event,
                    profile_tag: (!profile_tag.is_empty()).then_some(profile_tag),
                    read,
                    room_id,
                    ts: pdu.origin_server_ts,
                },
            ));
            if collected.len() > limit {
                break;
            }
        }
        if exhausted {
            break;
        }
    }

    let has_more = collected.len() > limit;
    if has_more {
        collected.truncate(limit);
    }
    let next_token = if has_more {
        collected.last().map(|(sn, _)| sn.to_string())
    } else {
        None
    };
    let notifications = collected.into_iter().map(|(_, n)| n).collect();
    json_ok(NotificationsResBody {
        next_token,
        notifications,
    })
}
