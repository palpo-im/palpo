//! `POST /_matrix/client/unstable/org.matrix.msc3575/sync` ([MSC])
//!
//! Get all new events in a sliding window of rooms since the last sync or a
//! given point in time.
//!
//! [MSC]: https://github.com/matrix-org/matrix-doc/blob/kegan/sync-v3/proposals/3575-sync.md

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

#[cfg(feature = "openapi")]
use salvo::prelude::*;
use serde::de::Error as _;
use serde::{Deserialize, Serialize};

use super::UnreadNotificationsCount;
use crate::device::DeviceLists;
use crate::directory::RoomTypeFilter;
use crate::events::receipt::SyncReceiptEvent;
use crate::events::typing::SyncTypingEvent;
use crate::events::{
    AnyGlobalAccountDataEvent, AnyRoomAccountDataEvent, AnyStrippedStateEvent, AnySyncStateEvent,
    AnySyncTimelineEvent, AnyToDeviceEvent, StateEventType,
};
use crate::identifiers::*;
#[cfg(feature = "unstable-msc4262")]
use crate::profile::{ProfileFieldName, UserProfileUpdate};
use crate::serde::duration::opt_ms;
use crate::serde::{RawJson, deserialize_cow_str};
use crate::state::TypeStateKey;
use crate::{OwnedMxcUri, Seqnum};

#[derive(Copy, Clone, Debug)]
pub struct SyncInfo<'a> {
    pub sender_id: &'a UserId,
    pub device_id: &'a DeviceId,
    pub since_sn: Seqnum,
    pub req_body: &'a SyncEventsReqBody,
}

pub type KnownRooms = BTreeMap<String, BTreeMap<OwnedRoomId, Seqnum>>;

#[derive(Clone, Debug)]
pub struct TodoRoom {
    pub required_state: BTreeSet<TypeStateKey>,
    pub timeline_limit: usize,
    pub room_since_sn: Seqnum,
    pub include_heroes: bool,
}
impl TodoRoom {
    pub fn new(
        required_state: BTreeSet<TypeStateKey>,
        timeline_limit: usize,
        room_since_sn: Seqnum,
    ) -> Self {
        Self {
            required_state,
            timeline_limit,
            room_since_sn,
            include_heroes: false,
        }
    }
}
pub type TodoRooms = BTreeMap<OwnedRoomId, TodoRoom>;

// const METADATA: Metadata = metadata! {
//     method: POST,
//     rate_limited: false,
//     authentication: AccessToken,
//     history: {
//        unstable =>
// "/_matrix/client/unstable/org.matrix.simplified_msc3575/sync",        // 1.4
// => "/_matrix/client/v5/sync",     }
// };

#[cfg_attr(feature = "openapi", derive(ToParameters))]
#[cfg_attr(not(feature = "openapi"), derive(salvo::prelude::Extractible))]
#[cfg_attr(
    not(feature = "openapi"),
    salvo(extract(default_source(from = "query")))
)]
#[derive(Deserialize, Debug)]
pub struct SyncEventsReqArgs {
    /// A point in time to continue a sync from.
    ///
    /// Should be a token from the `pos` field of a previous `/sync`
    /// response.
    #[cfg_attr(feature = "openapi", salvo(parameter(parameter_in = Query)))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pos: Option<String>,

    /// The maximum time to poll before responding to this request.
    #[cfg_attr(feature = "openapi", salvo(parameter(parameter_in = Query, value_type = Option<u64>)))]
    #[serde(with = "opt_ms", default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<Duration>,
}
/// Request type for the `sync` endpoint.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Deserialize, Clone, Debug)]
pub struct SyncEventsReqBody {
    /// Per-device availability for revised social presence.
    #[cfg(feature = "unstable-msc4532")]
    #[serde(default)]
    pub set_presence: crate::presence::PresenceState,
    /// A unique string identifier for this connection to the server.
    ///
    /// Optional. If this is missing, only one sliding sync connection can be
    /// made to the server at any one time. Clients need to set this to
    /// allow more than one connection concurrently, so the server can
    /// distinguish between connections. This is NOT STICKY and must be
    /// provided with every request, if your client needs more than one
    /// concurrent connection.
    ///
    /// Limitation: it must not contain more than 16 chars, due to it being
    /// required with every request.
    #[serde(
        default,
        deserialize_with = "deserialize_connection_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub conn_id: Option<String>,

    /// Allows clients to know what request params reached the server,
    /// functionally similar to txn IDs on /send for events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub txn_id: Option<String>,

    /// The list configurations of rooms we are interested in mapped by
    /// name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub lists: BTreeMap<String, ReqList>,

    /// Specific rooms and event types that we want to receive events from.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub room_subscriptions: BTreeMap<OwnedRoomId, RoomSubscription>,

    /// Specific rooms we no longer want to receive events from.
    #[serde(default, skip_serializing_if = "<[_]>::is_empty")]
    pub unsubscribe_rooms: Vec<OwnedRoomId>,

    /// Extensions API.
    #[serde(default, skip_serializing_if = "ExtensionsConfig::is_empty")]
    pub extensions: ExtensionsConfig,
}

/// Response type for the `sync` endpoint.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Serialize, Default, Debug)]
pub struct SyncEventsResBody {
    /// Matches the `txn_id` sent by the request. Please see
    /// [`Request::txn_id`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub txn_id: Option<String>,

    /// The token to supply in the `pos` param of the next `/sync` request.
    pub pos: String,

    /// Updates on the order of rooms, mapped by the names we asked for.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub lists: BTreeMap<String, SyncList>,

    /// The updates on rooms.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rooms: BTreeMap<OwnedRoomId, SyncRoom>,

    /// Extensions API.
    #[serde(default, skip_serializing_if = "Extensions::is_empty")]
    pub extensions: Extensions,
}
impl SyncEventsResBody {
    /// Creates a new `Response` with the given pos.
    pub fn new(pos: String) -> Self {
        Self {
            pos,
            ..Default::default()
        }
    }
    /// Returns `true` if the response contains no meaningful changes for the client.
    ///
    /// List counts and static extension metadata are not treated as incremental
    /// updates for long-polling decisions.
    pub fn is_empty_for_long_poll(&self) -> bool {
        (self.rooms.is_empty()
            || self.rooms.iter().all(|(_id, r)| {
                r.timeline.is_empty() && r.required_state.is_empty() && r.invite_state.is_none()
            }))
            && self.extensions.is_empty_for_long_poll()
            && self.txn_id.is_none()
    }
}
/// Type of operation for sliding window list updates.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op")]
pub enum SyncListOp {
    /// Full replacement of rooms in the given range.
    #[serde(rename = "SYNC")]
    Sync {
        /// The inclusive range [start, end].
        range: (usize, usize),
        /// The room IDs in this range.
        room_ids: Vec<OwnedRoomId>,
    },
    /// Insert a room at the given index, shifting subsequent rooms right.
    #[serde(rename = "INSERT")]
    Insert {
        /// The index to insert at.
        index: usize,
        /// The room ID to insert.
        room_id: OwnedRoomId,
    },
    /// Delete the room at the given index, shifting subsequent rooms left.
    #[serde(rename = "DELETE")]
    Delete {
        /// The index to delete.
        index: usize,
    },
    /// Invalidate the given range — client should forget those entries.
    #[serde(rename = "INVALIDATE")]
    Invalidate {
        /// The inclusive range [start, end].
        range: (usize, usize),
    },
}

/// A sliding sync response updated list (see [`super::Response::lists`]).
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct SyncList {
    /// The total number of rooms found for this list.
    pub count: usize,

    /// The sliding list operations to apply.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ops: Vec<SyncListOp>,
}

/// A sliding sync response updated room (see [`super::Response::rooms`]).
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct SyncRoom {
    /// The name as calculated by the server.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,

    /// The avatar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<OwnedMxcUri>,

    /// Whether it is an initial response.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initial: Option<bool>,

    /// Whether it is a direct room.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_dm: Option<bool>,

    /// If this is `Some(_)`, this is a not-yet-accepted invite containing
    /// the given stripped state events.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invite_state: Option<Vec<RawJson<AnyStrippedStateEvent>>>,

    /// Number of unread notifications.
    #[serde(
        flatten,
        default,
        skip_serializing_if = "UnreadNotificationsCount::is_empty"
    )]
    pub unread_notifications: UnreadNotificationsCount,

    /// Message-like events and live state events.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub timeline: Vec<RawJson<AnySyncTimelineEvent>>,

    /// State events as configured by the request.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_state: Vec<RawJson<AnySyncStateEvent>>,

    /// The `prev_batch` allowing you to paginate through the messages
    /// before the given ones.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prev_batch: Option<String>,

    /// True if the number of events returned was limited by the limit on
    /// the filter.
    #[serde(default, skip_serializing_if = "crate::serde::is_default")]
    pub limited: bool,

    /// The number of users with membership of `join`, including the
    /// client’s own user ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub joined_count: Option<i64>,

    /// The number of users with membership of `invite`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invited_count: Option<i64>,

    /// The number of timeline events which have just occurred and are not
    /// historical.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub num_live: Option<i64>,

    /// The bump stamp of the room.
    ///
    /// It can be interpreted as a “recency stamp” or “streaming order
    /// index”. For example, consider `roomA` with `bump_stamp = 2`, `roomB`
    /// with `bump_stamp = 1` and `roomC` with `bump_stamp = 0`. If `roomC`
    /// receives an update, its `bump_stamp` will be 3.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bump_stamp: Option<i64>,

    /// Heroes of the room, if requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heroes: Option<Vec<SyncRoomHero>>,
}

/// Filter for a sliding sync list, set at request.
///
/// All fields are applied with AND operators, hence if `is_dm`  is `true` and
/// `is_encrypted` is `true` then only encrypted DM rooms will be returned. The
/// absence of fields implies no filter on that criteria: it does NOT imply
/// `false`.
///
/// Filters are considered _sticky_, meaning that the filter only has to be
/// provided once and their parameters 'sticks' for future requests until a new
/// filter overwrites them.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ReqListFilters {
    /// Whether to return invited Rooms, only joined rooms or both.
    ///
    /// Flag which only returns rooms the user is currently invited to. If
    /// unset, both invited and joined rooms are returned. If false, no
    /// invited rooms are returned. If true, only invited rooms are
    /// returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_invite: Option<bool>,

    /// Whether to return DM rooms, only non-DM rooms or both.
    ///
    /// If unset, both DM and non-DM rooms are returned. If true, only DM
    /// rooms are returned. If false, only non-DM rooms are returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_dm: Option<bool>,

    /// Whether to return encrypted rooms, only unencrypted rooms or both.
    ///
    /// If unset, both encrypted and unencrypted rooms are returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_encrypted: Option<bool>,

    /// Only list rooms of these create-types, or all.
    ///
    /// This can be used to filter to only spaces.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub room_types: Vec<RoomTypeFilter>,

    /// Only list rooms that are not of these create-types, or all.
    ///
    /// Same as "room_types" but inverted. This can be used to filter out spaces
    /// from the room list.
    #[serde(default, skip_serializing_if = "<[_]>::is_empty")]
    pub not_room_types: Vec<RoomTypeFilter>,
}

/// Sliding Sync Request for each list.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ReqList {
    /// The ranges of rooms we're interested in.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ranges: Vec<(usize, usize)>,

    /// The details to be included per room
    #[serde(flatten)]
    pub room_details: RoomDetailsConfig,

    /// Request a stripped variant of membership events for the users used
    /// to calculate the room name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include_heroes: Option<bool>,

    /// Filters to apply to the list before sorting.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filters: Option<ReqListFilters>,
}

/// Configuration for requesting room details.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RoomDetailsConfig {
    /// Required state for each room returned. An array of event type and state
    /// key tuples.
    ///
    /// Note that elements of this array are NOT sticky so they must be
    /// specified in full when they are changed. Sticky.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_state: Vec<(StateEventType, String)>,

    /// The maximum number of timeline events to return per room. Sticky.
    pub timeline_limit: usize,
}

/// Configuration for old rooms to include
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct IncludeOldRooms {
    /// Required state for each room returned. An array of event type and state
    /// key tuples.
    ///
    /// Note that elements of this array are NOT sticky so they must be
    /// specified in full when they are changed. Sticky.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_state: Vec<(StateEventType, String)>,

    /// The maximum number of timeline events to return per room. Sticky.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeline_limit: Option<usize>,
}

/// Sliding sync request room subscription (see
/// [`super::Request::room_subscriptions`]).
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RoomSubscription {
    /// Required state for each returned room. An array of event type and
    /// state key tuples.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_state: Vec<(StateEventType, String)>,

    /// The maximum number of timeline events to return per room.
    #[serde(deserialize_with = "deserialize_subscription_timeline_limit")]
    pub timeline_limit: i64,

    /// Include the room heroes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include_heroes: Option<bool>,
}

fn deserialize_connection_id<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let id = Option::<String>::deserialize(deserializer)?;
    if id.as_ref().is_some_and(|id| id.chars().count() > 16) {
        return Err(D::Error::custom(
            "conn_id must contain at most 16 characters",
        ));
    }
    // The database represents both missing and empty IDs as the same key.
    Ok(id.filter(|id| !id.is_empty()))
}

fn deserialize_subscription_timeline_limit<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<i64, D::Error> {
    let limit = i64::deserialize(deserializer)?;
    if limit < 0 {
        return Err(D::Error::custom("timeline_limit must not be negative"));
    }
    Ok(limit)
}

/// Single entry for a room-related read receipt configuration in
/// [`Receipts`].
#[derive(Clone, Debug, PartialEq)]
pub enum ReceiptsRoom {
    /// Get read receipts for all the subscribed rooms.
    AllSubscribed,

    /// Get read receipts for this particular room.
    Room(OwnedRoomId),
}

impl Serialize for ReceiptsRoom {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::AllSubscribed => serializer.serialize_str("*"),
            Self::Room(r) => r.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for ReceiptsRoom {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::de::Deserializer<'de>,
    {
        match deserialize_cow_str(deserializer)?.as_ref() {
            "*" => Ok(Self::AllSubscribed),
            other => Ok(Self::Room(
                RoomId::parse(other).map_err(D::Error::custom)?.to_owned(),
            )),
        }
    }
}

/// A sliding sync room hero.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SyncRoomHero {
    /// The user ID of the hero.
    pub user_id: OwnedUserId,

    /// The name of the hero.
    #[serde(rename = "displayname", skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,

    /// The avatar of the hero.
    #[serde(rename = "avatar_url", skip_serializing_if = "Option::is_none")]
    pub avatar: Option<OwnedMxcUri>,
}

impl SyncRoomHero {
    /// Creates a new `SyncRoomHero` with the given user id.
    pub fn new(user_id: OwnedUserId) -> Self {
        Self {
            user_id,
            name: None,
            avatar: None,
        }
    }
}

/// Sliding-Sync extension configuration.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ExtensionsConfig {
    /// Cross-room thread activity for this request.
    #[cfg(feature = "unstable-msc4360")]
    #[serde(
        default,
        rename = "io.element.msc4360.threads",
        skip_serializing_if = "crate::client::thread_updates::ThreadsConfig::is_disabled"
    )]
    #[cfg_attr(feature = "openapi", salvo(schema(value_type = Object)))]
    pub threads: crate::client::thread_updates::ThreadsConfig,
    /// Per-request sticky event delivery (MSC4480); no separate extension cursor.
    #[cfg(feature = "unstable-msc4480")]
    #[serde(
        default,
        rename = "org.matrix.msc4354.sticky_events",
        skip_serializing_if = "StickyEventsConfig::is_disabled"
    )]
    pub sticky_events: StickyEventsConfig,
    /// Request to devices messages with the given config.
    #[serde(default, skip_serializing_if = "ToDeviceConfig::is_empty")]
    pub to_device: ToDeviceConfig,

    /// Configure the end-to-end-encryption extension.
    #[serde(default, skip_serializing_if = "E2eeConfig::is_empty")]
    pub e2ee: E2eeConfig,

    /// Configure the account data extension.
    #[serde(default, skip_serializing_if = "AccountDataConfig::is_empty")]
    pub account_data: AccountDataConfig,

    /// Request to receipt information with the given config.
    #[serde(default, skip_serializing_if = "ReceiptsConfig::is_empty")]
    pub receipts: ReceiptsConfig,

    /// Request to typing information with the given config.
    #[serde(default, skip_serializing_if = "TypingConfig::is_empty")]
    pub typing: TypingConfig,

    /// Configure the profile updates extension.
    ///
    /// Uses the unstable field name until MSC4262 is accepted.
    #[cfg(feature = "unstable-msc4262")]
    #[serde(
        default,
        rename = "org.matrix.msc4262.profiles",
        skip_serializing_if = "ProfilesConfig::is_empty"
    )]
    pub profiles: ProfilesConfig,

    /// Configure revised presence updates.
    #[cfg(feature = "unstable-msc4559")]
    #[serde(
        default,
        rename = "org.continuwuity.presence_v2.msc4559.presence",
        skip_serializing_if = "PresenceConfig::is_empty"
    )]
    pub presence: PresenceConfig,

    /// Extensions may add further fields to the list.
    #[serde(flatten)]
    #[cfg_attr(feature = "openapi", salvo(schema(value_type = Object, additional_properties = true)))]
    other: BTreeMap<String, serde_json::Value>,
}

impl ExtensionsConfig {
    /// Whether all fields are empty or `None`.
    pub fn is_empty(&self) -> bool {
        #[cfg(feature = "unstable-msc4360")]
        if self.threads.enabled {
            return false;
        }
        #[cfg(feature = "unstable-msc4480")]
        if self.sticky_events.enabled {
            return false;
        }
        let empty = self.to_device.is_empty()
            && self.e2ee.is_empty()
            && self.account_data.is_empty()
            && self.receipts.is_empty()
            && self.typing.is_empty()
            && self.other.is_empty();

        #[cfg(feature = "unstable-msc4262")]
        let empty = empty && self.profiles.is_empty();

        #[cfg(feature = "unstable-msc4559")]
        let empty = empty && self.presence.is_empty();

        empty
    }
}

/// Extensions specific response data.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Extensions {
    /// Cross-room thread activity for this request.
    #[cfg(feature = "unstable-msc4360")]
    #[serde(
        default,
        rename = "io.element.msc4360.threads",
        skip_serializing_if = "crate::client::thread_updates::Threads::is_empty"
    )]
    #[cfg_attr(feature = "openapi", salvo(schema(value_type = Object)))]
    pub threads: crate::client::thread_updates::Threads,
    /// Sticky events not duplicated in the room timeline.
    #[cfg(feature = "unstable-msc4480")]
    #[serde(
        default,
        rename = "org.matrix.msc4354.sticky_events",
        skip_serializing_if = "StickyEvents::is_empty"
    )]
    pub sticky_events: StickyEvents,
    /// To-device extension in response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_device: Option<ToDevice>,

    /// E2ee extension in response.
    #[serde(default, skip_serializing_if = "E2ee::is_empty")]
    pub e2ee: E2ee,

    /// Account data extension in response.
    #[serde(default, skip_serializing_if = "AccountData::is_empty")]
    pub account_data: AccountData,

    /// Receipt data extension in response.
    #[serde(default, skip_serializing_if = "Receipts::is_empty")]
    pub receipts: Receipts,

    /// Typing data extension in response.
    #[serde(default, skip_serializing_if = "Typing::is_empty")]
    pub typing: Typing,

    /// Profile updates extension in response.
    ///
    /// Uses the unstable field name until MSC4262 is accepted.
    #[cfg(feature = "unstable-msc4262")]
    #[serde(
        default,
        rename = "org.matrix.msc4262.profiles",
        skip_serializing_if = "Profiles::is_empty"
    )]
    pub profiles: Profiles,

    /// Revised presence updates.
    #[cfg(feature = "unstable-msc4559")]
    #[serde(
        default,
        rename = "org.continuwuity.presence_v2.msc4559.presence",
        skip_serializing_if = "Presence::is_empty"
    )]
    pub presence: Presence,
}

impl Extensions {
    /// Whether the extension data is empty.
    ///
    /// True if neither to-device, e2ee nor account data are to be found.
    pub fn is_empty(&self) -> bool {
        #[cfg(feature = "unstable-msc4360")]
        if !self.threads.is_empty() {
            return false;
        }
        #[cfg(feature = "unstable-msc4480")]
        if !self.sticky_events.is_empty() {
            return false;
        }
        let empty = self
            .to_device
            .as_ref()
            .is_none_or(|to| to.events.is_empty())
            && self.e2ee.is_empty()
            && self.account_data.is_empty()
            && self.receipts.is_empty()
            && self.typing.is_empty();

        #[cfg(feature = "unstable-msc4262")]
        let empty = empty && self.profiles.is_empty();

        #[cfg(feature = "unstable-msc4559")]
        let empty = empty && self.presence.is_empty();

        empty
    }

    /// Whether the extension carries meaningful incremental updates for long-polling.
    pub fn is_empty_for_long_poll(&self) -> bool {
        #[cfg(feature = "unstable-msc4360")]
        if !self.threads.is_empty() {
            return false;
        }
        #[cfg(feature = "unstable-msc4480")]
        if !self.sticky_events.is_empty() {
            return false;
        }
        let empty = self
            .to_device
            .as_ref()
            .is_none_or(|to| to.events.is_empty())
            && self.e2ee.is_empty_for_long_poll()
            && self.account_data.is_empty()
            && self.receipts.is_empty()
            && self.typing.is_empty();

        #[cfg(feature = "unstable-msc4262")]
        let empty = empty && self.profiles.is_empty();

        empty
    }
}

/// A room selector used by room-scoped extension configuration.
#[cfg(feature = "unstable-msc4480")]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StickyEventsConfig {
    /// Must be enabled on each request; omission disables delivery.
    #[serde(default)]
    pub enabled: bool,
    /// Per-room limit, default 100. Servers may cap it at a lower value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    /// Omitted selects all lists; an empty list selects none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lists: Option<Vec<String>>,
    /// Omitted selects all subscriptions; `*` selects all subscriptions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rooms: Option<Vec<ExtensionRoomConfig>>,
}
#[cfg(feature = "unstable-msc4480")]
impl StickyEventsConfig {
    /// Whether the extension is disabled.
    pub fn is_disabled(&self) -> bool {
        !self.enabled
    }
}
/// Sticky event response, keyed by room.
#[cfg(feature = "unstable-msc4480")]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StickyEvents {
    /// Events for selected joined rooms, in delivery order.
    pub rooms: BTreeMap<OwnedRoomId, crate::client::sync_events::v3::Sticky>,
}
#[cfg(feature = "unstable-msc4480")]
impl StickyEvents {
    /// Whether this response contains no sticky events.
    pub fn is_empty(&self) -> bool {
        self.rooms.is_empty()
    }
}

/// A room selector used by room-scoped extension configuration.
#[cfg(any(
    feature = "unstable-msc4262",
    feature = "unstable-msc4559",
    feature = "unstable-msc4480"
))]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, PartialEq)]
pub enum ExtensionRoomConfig {
    /// Apply the extension to all global room subscriptions.
    AllSubscribed,

    /// Additionally apply the extension to this room.
    Room(OwnedRoomId),
}

#[cfg(any(
    feature = "unstable-msc4262",
    feature = "unstable-msc4559",
    feature = "unstable-msc4480"
))]
impl Serialize for ExtensionRoomConfig {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::AllSubscribed => serializer.serialize_str("*"),
            Self::Room(room_id) => room_id.serialize(serializer),
        }
    }
}

#[cfg(any(
    feature = "unstable-msc4262",
    feature = "unstable-msc4559",
    feature = "unstable-msc4480"
))]
impl<'de> Deserialize<'de> for ExtensionRoomConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        match deserialize_cow_str(deserializer)?.as_ref() {
            "*" => Ok(Self::AllSubscribed),
            room_id => Ok(Self::Room(
                RoomId::parse(room_id).map_err(D::Error::custom)?.to_owned(),
            )),
        }
    }
}

/// Revised presence extension configuration from MSC4559.
#[cfg(feature = "unstable-msc4559")]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct PresenceConfig {
    /// Activate or deactivate the extension.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,

    /// Lists whose rooms contribute users to the visible user set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lists: Option<Vec<String>>,

    /// Explicit rooms and the global subscription wildcard.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rooms: Option<Vec<ExtensionRoomConfig>>,
}

#[cfg(feature = "unstable-msc4559")]
impl PresenceConfig {
    /// Whether the extension configuration carries no sticky fields.
    pub fn is_empty(&self) -> bool {
        self.enabled.is_none() && self.lists.is_none() && self.rooms.is_none()
    }
}

/// A complete revised presence state sent by MSC4559.
#[cfg(feature = "unstable-msc4559")]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PresenceUpdate {
    /// The user's current presence state.
    pub presence: crate::presence::PresenceState,

    /// The user's current extensible status.
    pub status: crate::presence::revised::Status,
}

/// Revised presence extension response data from MSC4559.
#[cfg(feature = "unstable-msc4559")]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Presence {
    /// Complete presence states keyed by user ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[cfg_attr(feature = "openapi", salvo(schema(value_type = Object, additional_properties = true)))]
    pub user_ids: BTreeMap<OwnedUserId, PresenceUpdate>,
}

#[cfg(feature = "unstable-msc4559")]
impl Presence {
    /// Whether the extension carries no presence updates.
    pub fn is_empty(&self) -> bool {
        self.user_ids.is_empty()
    }
}

/// Profile updates extension configuration from MSC4262.
#[cfg(feature = "unstable-msc4262")]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ProfilesConfig {
    /// Activate or deactivate the extension.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,

    /// List names for which profile updates should be enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lists: Option<Vec<String>>,

    /// Rooms for which profile updates should be enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rooms: Option<Vec<ExtensionRoomConfig>>,

    /// Profile fields to include. If omitted, all fields are included.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<Vec<ProfileFieldName>>,
}

#[cfg(feature = "unstable-msc4262")]
impl ProfilesConfig {
    /// Whether the extension configuration carries nothing at all.
    ///
    /// Every field is sticky and independently meaningful, so an update that only narrows
    /// `fields` or the room selectors is not empty even without `enabled`.
    pub fn is_empty(&self) -> bool {
        self.enabled.is_none()
            && self.lists.is_none()
            && self.rooms.is_none()
            && self.fields.is_none()
    }
}

/// Profile updates extension response data.
///
/// According to [MSC4262](https://github.com/matrix-org/matrix-spec-proposals/pull/4262).
#[cfg(feature = "unstable-msc4262")]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Profiles {
    /// Profile updates keyed by user ID.
    ///
    /// A `None` value signals that the syncing user no longer shares a room with that user and
    /// may stop tracking them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[cfg_attr(feature = "openapi", salvo(schema(value_type = Object, additional_properties = true)))]
    pub users: BTreeMap<OwnedUserId, Option<UserProfileUpdate>>,
}

#[cfg(feature = "unstable-msc4262")]
impl Profiles {
    /// Whether the extension carries no profile updates.
    pub fn is_empty(&self) -> bool {
        self.users.is_empty()
    }
}

/// To-device messages extension configuration.
///
/// According to [MSC3885](https://github.com/matrix-org/matrix-spec-proposals/pull/3885).
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ToDeviceConfig {
    /// Activate or deactivate this extension. Sticky.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,

    /// Max number of to-device messages per response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,

    /// Give messages since this token only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,

    /// List of list names for which to-device events should be enabled.
    ///
    /// If not defined, will be enabled for *all* the lists appearing in the
    /// request. If defined and empty, will be disabled for all the lists.
    ///
    /// Sticky.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lists: Option<Vec<String>>,

    /// List of room names for which to-device events should be enabled.
    ///
    /// If not defined, will be enabled for *all* the rooms appearing in the
    /// `room_subscriptions`. If defined and empty, will be disabled for all
    /// the rooms.
    ///
    /// Sticky.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rooms: Option<Vec<OwnedRoomId>>,
}

impl ToDeviceConfig {
    /// Whether all fields are empty or `None`.
    pub fn is_empty(&self) -> bool {
        self.enabled.is_none() && self.limit.is_none() && self.since.is_none()
    }
}

/// To-device messages extension response.
///
/// According to [MSC3885](https://github.com/matrix-org/matrix-spec-proposals/pull/3885).
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ToDevice {
    /// Fetch the next batch from this entry.
    pub next_batch: String,

    /// The to-device Events.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<RawJson<AnyToDeviceEvent>>,
}

/// E2ee extension configuration.
///
/// According to [MSC3884](https://github.com/matrix-org/matrix-spec-proposals/pull/3884).
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct E2eeConfig {
    /// Activate or deactivate this extension. Sticky.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

impl E2eeConfig {
    /// Whether all fields are empty or `None`.
    pub fn is_empty(&self) -> bool {
        self.enabled.is_none()
    }
}

/// E2ee extension response data.
///
/// According to [MSC3884](https://github.com/matrix-org/matrix-spec-proposals/pull/3884).
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct E2ee {
    /// Information on E2ee device updates.
    ///
    /// Only present on an incremental sync.
    #[serde(default, skip_serializing_if = "DeviceLists::is_empty")]
    pub device_lists: DeviceLists,

    /// For each key algorithm, the number of unclaimed one-time keys
    /// currently held on the server for a device.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub device_one_time_keys_count: BTreeMap<DeviceKeyAlgorithm, u64>,

    /// For each key algorithm, the number of unclaimed one-time keys
    /// currently held on the server for a device.
    ///
    /// The presence of this field indicates that the server supports
    /// fallback keys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_unused_fallback_key_types: Option<Vec<DeviceKeyAlgorithm>>,
}

impl E2ee {
    /// Whether all fields are empty or `None`.
    pub fn is_empty(&self) -> bool {
        self.device_lists.is_empty()
            && self.device_one_time_keys_count.is_empty()
            && self.device_unused_fallback_key_types.is_none()
    }

    /// Whether the e2ee extension has meaningful incremental updates for long-polling.
    ///
    /// One-time key counts are device metadata; they should not keep an otherwise
    /// idle sliding-sync response from long-polling.
    pub fn is_empty_for_long_poll(&self) -> bool {
        self.device_lists.is_empty() && self.device_unused_fallback_key_types.is_none()
    }
}

/// Account-data extension configuration.
///
/// Not yet part of the spec proposal. Taken from the reference implementation
/// <https://github.com/matrix-org/sliding-sync/blob/main/sync3/extensions/account_data.go>
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct AccountDataConfig {
    /// Activate or deactivate this extension. Sticky.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,

    /// List of list names for which account data should be enabled.
    ///
    /// This is specific to room account data (e.g. user-defined room tags).
    ///
    /// If not defined, will be enabled for *all* the lists appearing in the
    /// request. If defined and empty, will be disabled for all the lists.
    ///
    /// Sticky.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lists: Option<Vec<String>>,

    /// List of room names for which account data should be enabled.
    ///
    /// This is specific to room account data (e.g. user-defined room tags).
    ///
    /// If not defined, will be enabled for *all* the rooms appearing in the
    /// `room_subscriptions`. If defined and empty, will be disabled for all
    /// the rooms.
    ///
    /// Sticky.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rooms: Option<Vec<OwnedRoomId>>,
}

impl AccountDataConfig {
    /// Whether all fields are empty or `None`.
    pub fn is_empty(&self) -> bool {
        self.enabled.is_none()
    }
}

/// Account-data extension response data.
///
/// Not yet part of the spec proposal. Taken from the reference implementation
/// <https://github.com/matrix-org/sliding-sync/blob/main/sync3/extensions/account_data.go>
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AccountData {
    /// The global private data created by this user.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub global: Vec<RawJson<AnyGlobalAccountDataEvent>>,

    /// The private data that this user has attached to each room.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rooms: BTreeMap<OwnedRoomId, Vec<RawJson<AnyRoomAccountDataEvent>>>,
}

impl AccountData {
    /// Whether all fields are empty or `None`.
    pub fn is_empty(&self) -> bool {
        self.global.is_empty() && self.rooms.values().all(Vec::is_empty)
    }
}

/// Receipt extension configuration.
///
/// According to [MSC3960](https://github.com/matrix-org/matrix-spec-proposals/pull/3960)
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ReceiptsConfig {
    /// Activate or deactivate this extension. Sticky.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,

    /// List of list names for which receipts should be enabled.
    ///
    /// If not defined, will be enabled for *all* the lists appearing in the
    /// request. If defined and empty, will be disabled for all the lists.
    ///
    /// Sticky.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lists: Option<Vec<String>>,

    /// List of room names for which receipts should be enabled.
    ///
    /// If not defined, will be enabled for *all* the rooms appearing in the
    /// `room_subscriptions`. If defined and empty, will be disabled for all
    /// the rooms.
    ///
    /// Sticky.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rooms: Option<Vec<RoomReceiptConfig>>,
}

impl ReceiptsConfig {
    /// Whether all fields are empty or `None`.
    pub fn is_empty(&self) -> bool {
        self.enabled.is_none()
    }
}

/// Single entry for a room-related read receipt configuration in
/// `ReceiptsConfig`.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, PartialEq)]
pub enum RoomReceiptConfig {
    /// Get read receipts for all the subscribed rooms.
    AllSubscribed,
    /// Get read receipts for this particular room.
    Room(OwnedRoomId),
}

impl Serialize for RoomReceiptConfig {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            RoomReceiptConfig::AllSubscribed => serializer.serialize_str("*"),
            RoomReceiptConfig::Room(r) => r.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for RoomReceiptConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::de::Deserializer<'de>,
    {
        match deserialize_cow_str(deserializer)?.as_ref() {
            "*" => Ok(RoomReceiptConfig::AllSubscribed),
            other => Ok(RoomReceiptConfig::Room(
                RoomId::parse(other).map_err(D::Error::custom)?.to_owned(),
            )),
        }
    }
}

/// Receipt extension response data.
///
/// According to [MSC3960](https://github.com/matrix-org/matrix-spec-proposals/pull/3960)
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Receipts {
    /// The ephemeral receipt room event for each room
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[cfg_attr(feature = "openapi", salvo(schema(value_type = Object, additional_properties = true)))]
    pub rooms: BTreeMap<OwnedRoomId, SyncReceiptEvent>,
}

impl Receipts {
    /// Whether all fields are empty or `None`.
    pub fn is_empty(&self) -> bool {
        self.rooms.is_empty()
    }
}

/// Typing extension configuration.
///
/// Not yet part of the spec proposal. Taken from the reference implementation
/// <https://github.com/matrix-org/sliding-sync/blob/main/sync3/extensions/typing.go>
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct TypingConfig {
    /// Activate or deactivate this extension. Sticky.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,

    /// List of list names for which typing notifications should be enabled.
    ///
    /// If not defined, will be enabled for *all* the lists appearing in the
    /// request. If defined and empty, will be disabled for all the lists.
    ///
    /// Sticky.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lists: Option<Vec<String>>,

    /// List of room names for which typing notifications should be enabled.
    ///
    /// If not defined, will be enabled for *all* the rooms appearing in the
    /// `room_subscriptions`. If defined and empty, will be disabled for all
    /// the rooms.
    ///
    /// Sticky.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rooms: Option<Vec<OwnedRoomId>>,
}

impl TypingConfig {
    /// Whether all fields are empty or `None`.
    ///
    /// Every field is sticky and independently meaningful, so a selector-only update — one that
    /// changes `lists` or `rooms` without repeating `enabled` — is not empty.
    pub fn is_empty(&self) -> bool {
        self.enabled.is_none() && self.lists.is_none() && self.rooms.is_none()
    }
}

/// Typing extension response data.
///
/// Not yet part of the spec proposal. Taken from the reference implementation
/// <https://github.com/matrix-org/sliding-sync/blob/main/sync3/extensions/typing.go>
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Typing {
    /// The ephemeral typing event for each room
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[cfg_attr(feature = "openapi", salvo(schema(value_type = Object, additional_properties = true)))]
    pub rooms: BTreeMap<OwnedRoomId, SyncTypingEvent>,
}

impl Typing {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether no room has a typing update. A room whose list is empty is an
    /// update ("nobody is typing any more"): the server sends one only when the
    /// room's typing changed since the client's position, and dropping it left
    /// clients showing a stopped user as typing forever.
    pub fn is_empty(&self) -> bool {
        self.rooms.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    #[cfg(any(feature = "unstable-msc4262", feature = "unstable-msc4559"))]
    use super::ExtensionRoomConfig;
    use super::{E2ee, Extensions, ExtensionsConfig, SyncEventsResBody, Typing, TypingConfig};
    #[cfg(feature = "unstable-msc4559")]
    use super::{Presence, PresenceConfig, PresenceUpdate};
    #[cfg(feature = "unstable-msc4262")]
    use super::{Profiles, ProfilesConfig};
    use crate::events::typing::{SyncTypingEvent, TypingEventContent};
    #[cfg(feature = "unstable-msc4262")]
    use crate::profile::{ProfileFieldName, UserProfileUpdate};
    use crate::{DeviceKeyAlgorithm, RoomId};
    #[cfg(any(feature = "unstable-msc4262", feature = "unstable-msc4559"))]
    use crate::{owned_room_id, owned_user_id};

    #[cfg(feature = "unstable-msc4559")]
    #[test]
    fn presence_extension_uses_msc4559_shape_and_is_long_poll_inert() {
        let request = ExtensionsConfig {
            presence: PresenceConfig {
                enabled: Some(true),
                lists: Some(vec!["all".to_owned()]),
                rooms: Some(vec![
                    ExtensionRoomConfig::AllSubscribed,
                    ExtensionRoomConfig::Room(owned_room_id!("!room:example.org")),
                ]),
            },
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(request).unwrap(),
            serde_json::json!({
                "org.continuwuity.presence_v2.msc4559.presence": {
                    "enabled": true,
                    "lists": ["all"],
                    "rooms": ["*", "!room:example.org"]
                }
            })
        );

        let response = Extensions {
            presence: Presence {
                user_ids: BTreeMap::from([
                    (
                        owned_user_id!("@alice:example.org"),
                        PresenceUpdate {
                            presence: "org.continuwuity.presence_v2.msc4532.busy".into(),
                            status: crate::presence::revised::Status {
                                msg: Some("Heads down".to_owned()),
                                ..Default::default()
                            },
                        },
                    ),
                    (
                        owned_user_id!("@offline:example.org"),
                        PresenceUpdate {
                            presence: crate::presence::PresenceState::Offline,
                            status: Default::default(),
                        },
                    ),
                ]),
            },
            ..Default::default()
        };
        assert!(!response.is_empty());
        assert!(response.is_empty_for_long_poll());
        assert_eq!(
            serde_json::to_value(response).unwrap(),
            serde_json::json!({
                "org.continuwuity.presence_v2.msc4559.presence": {
                    "user_ids": {
                        "@alice:example.org": {
                            "presence": "org.continuwuity.presence_v2.msc4532.busy",
                            "status": { "msg": "Heads down" }
                        },
                        "@offline:example.org": {
                            "presence": "offline",
                            "status": {}
                        }
                    }
                }
            })
        );
    }

    #[test]
    fn long_poll_ignores_list_counts_and_static_extension_metadata() {
        let room_id = RoomId::parse("!room:example.org").unwrap().to_owned();

        let mut response = SyncEventsResBody::new("539".to_owned());
        response.lists.insert(
            "all_rooms".to_owned(),
            super::SyncList {
                count: 1,
                ops: Vec::new(),
            },
        );
        response
            .extensions
            .account_data
            .rooms
            .insert(room_id.clone(), Vec::new());
        response.extensions.e2ee = E2ee {
            device_one_time_keys_count: BTreeMap::from([(
                DeviceKeyAlgorithm::SignedCurve25519,
                42,
            )]),
            ..Default::default()
        };

        assert!(response.is_empty_for_long_poll());
        assert!(!response.extensions.is_empty());
    }

    #[test]
    fn long_poll_still_treats_real_e2ee_updates_as_non_empty() {
        let response = SyncEventsResBody {
            extensions: Extensions {
                e2ee: E2ee {
                    device_lists: crate::device::DeviceLists {
                        changed: vec!["@alice:example.org".parse().unwrap()],
                        left: Vec::new(),
                    },
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        };

        assert!(!response.is_empty_for_long_poll());
    }

    #[test]
    fn count_only_list_serializes_count_field() {
        // Regression guard: an incremental sliding-sync response that has no list
        // ops must still emit `count`. matrix-rust-sdk's
        // `SlidingSyncList::update` only calls
        // `update_request_generator_state(maximum_number_of_rooms)` when the
        // server-supplied `count` is `Some`. If we serialize a `SyncList` as
        // bare `{}` the SDK keeps `fully_loaded=false` forever and tight-polls
        // the server.
        let list = super::SyncList {
            count: 2,
            ops: Vec::new(),
        };

        let json = serde_json::to_value(&list).unwrap();

        assert_eq!(json["count"], 2);
        assert!(
            json.get("ops").is_none(),
            "ops should be omitted when empty (skip_serializing_if), \
             but count must remain present, got: {json}"
        );
    }

    #[test]
    fn count_only_response_is_long_poll_empty() {
        // After the fix the `since_sn > curr_sn` fast path emits a body shaped
        // like `{ pos, lists: { all_rooms: { count: N } } }`. The handler's
        // long-poll guard must still treat that body as "no incremental
        // updates" — otherwise palpo#72's empty-body short-circuit would
        // regress and idle clients would no longer long-poll.
        let mut response = SyncEventsResBody::new("200".to_owned());
        response.lists.insert(
            "all_rooms".to_owned(),
            super::SyncList {
                count: 2,
                ops: Vec::new(),
            },
        );

        assert!(
            response.is_empty_for_long_poll(),
            "count-only list should be considered long-poll empty"
        );
    }

    #[test]
    fn typing_stop_is_an_update_not_empty() {
        let room_id = RoomId::parse("!room:example.org").unwrap().to_owned();
        let typing = Typing {
            rooms: BTreeMap::from([(
                room_id,
                SyncTypingEvent {
                    content: TypingEventContent::new(Vec::new()),
                },
            )]),
        };

        assert!(!typing.is_empty());
        assert!(Typing::default().is_empty());
    }

    #[cfg(feature = "unstable-msc4262")]
    #[test]
    fn profile_extension_request_uses_msc4262_shape() {
        let extensions = ExtensionsConfig {
            profiles: ProfilesConfig {
                enabled: Some(true),
                lists: Some(vec!["all".to_owned()]),
                rooms: Some(vec![
                    ExtensionRoomConfig::AllSubscribed,
                    ExtensionRoomConfig::Room(owned_room_id!("!room:example.org")),
                ]),
                fields: Some(vec![ProfileFieldName::DisplayName]),
            },
            ..Default::default()
        };

        assert!(!extensions.is_empty());
        assert_eq!(
            serde_json::to_value(extensions).unwrap(),
            serde_json::json!({
                "org.matrix.msc4262.profiles": {
                    "enabled": true,
                    "lists": ["all"],
                    "rooms": ["*", "!room:example.org"],
                    "fields": ["displayname"]
                }
            })
        );
    }

    /// Extension params are sticky, so an update that only changes selectors must still be sent.
    #[test]
    fn selector_only_typing_config_is_not_empty() {
        let extensions = ExtensionsConfig {
            typing: TypingConfig {
                enabled: None,
                lists: Some(vec!["all".to_owned()]),
                rooms: None,
            },
            ..Default::default()
        };

        assert!(!extensions.typing.is_empty());
        assert_eq!(
            serde_json::to_value(extensions).unwrap(),
            serde_json::json!({ "typing": { "lists": ["all"] } })
        );
    }

    #[test]
    fn default_typing_config_is_omitted() {
        assert!(TypingConfig::default().is_empty());
        assert_eq!(
            serde_json::to_value(ExtensionsConfig::default()).unwrap(),
            serde_json::json!({})
        );
    }

    #[cfg(feature = "unstable-msc4262")]
    #[test]
    fn selector_only_profiles_config_is_not_empty() {
        let config = ProfilesConfig {
            enabled: None,
            lists: None,
            rooms: None,
            fields: Some(vec![ProfileFieldName::DisplayName]),
        };

        assert!(!config.is_empty());
        assert!(ProfilesConfig::default().is_empty());
    }

    #[cfg(feature = "unstable-msc4262")]
    #[test]
    fn profile_extension_response_uses_msc4262_shape() {
        let extensions = Extensions {
            profiles: Profiles {
                users: BTreeMap::from([
                    (
                        owned_user_id!("@alice:example.org"),
                        Some(UserProfileUpdate {
                            updated: BTreeMap::from([
                                ("displayname".to_owned(), serde_json::json!("Alice")),
                                ("org.example.language".to_owned(), serde_json::Value::Null),
                            ]),
                            removed: vec!["avatar_url".to_owned()],
                        }),
                    ),
                    // Alice's peer left every shared room.
                    (owned_user_id!("@bob:remote.example.org"), None),
                ]),
            },
            ..Default::default()
        };

        assert!(!extensions.is_empty());
        assert!(!extensions.is_empty_for_long_poll());
        assert_eq!(
            serde_json::to_value(extensions).unwrap(),
            serde_json::json!({
                "org.matrix.msc4262.profiles": {
                    "users": {
                        "@alice:example.org": {
                            "updated": {
                                "displayname": "Alice",
                                "org.example.language": null
                            },
                            "removed": ["avatar_url"]
                        },
                        "@bob:remote.example.org": null
                    }
                }
            })
        );
    }

    #[cfg(feature = "unstable-msc4262")]
    #[test]
    fn profile_update_omits_absent_sections() {
        let update =
            UserProfileUpdate::from_iter([("displayname".to_owned(), serde_json::json!("Alice"))]);

        assert_eq!(
            serde_json::to_value(update).unwrap(),
            serde_json::json!({ "updated": { "displayname": "Alice" } })
        );

        let mut update = UserProfileUpdate::new();
        update.remove("avatar_url".to_owned());

        assert_eq!(
            serde_json::to_value(update).unwrap(),
            serde_json::json!({ "removed": ["avatar_url"] })
        );
    }
}

#[cfg(all(test, feature = "unstable-msc4262"))]
mod profiles_tests {
    use serde_json::{from_value as from_json_value, json, to_value as to_json_value};

    use super::{ExtensionRoomConfig, Extensions, ExtensionsConfig, Profiles};
    use crate::profile::UserProfileUpdate;
    use crate::{owned_user_id, user_id};

    #[test]
    fn extension_request_uses_the_msc4262_unstable_name() {
        let config: ExtensionsConfig = from_json_value(json!({
            "org.matrix.msc4262.profiles": {
                "enabled": true,
                "lists": ["all"],
                "rooms": ["*", "!room:example.org"],
                "fields": ["displayname", "m.tz"],
            }
        }))
        .unwrap();

        assert_eq!(config.profiles.enabled, Some(true));
        assert_eq!(
            config.profiles.lists.as_deref(),
            Some(&["all".to_owned()][..])
        );
        assert_eq!(
            config.profiles.rooms.as_deref(),
            Some(
                &[
                    ExtensionRoomConfig::AllSubscribed,
                    ExtensionRoomConfig::Room("!room:example.org".try_into().unwrap()),
                ][..]
            )
        );
        assert_eq!(
            config.profiles.fields.as_ref().map(|fields| fields
                .iter()
                .map(|f| f.as_str().to_owned())
                .collect::<Vec<_>>()),
            Some(vec!["displayname".to_owned(), "m.tz".to_owned()])
        );
    }

    #[test]
    fn a_departed_user_serializes_as_null() {
        let mut alice = UserProfileUpdate::new();
        alice.set("displayname".to_owned(), json!("Alice"));
        alice.remove("org.example.gone".to_owned());

        let extensions = Extensions {
            profiles: Profiles {
                users: [
                    (owned_user_id!("@alice:example.org"), Some(alice)),
                    (owned_user_id!("@bob:remote.example.org"), None),
                ]
                .into(),
            },
            ..Default::default()
        };

        assert_eq!(
            to_json_value(&extensions).unwrap()["org.matrix.msc4262.profiles"],
            json!({
                "users": {
                    "@alice:example.org": {
                        "updated": { "displayname": "Alice" },
                        "removed": ["org.example.gone"],
                    },
                    "@bob:remote.example.org": null,
                }
            })
        );

        let _ = user_id!("@alice:example.org");
    }

    #[test]
    fn an_empty_extension_is_omitted() {
        let extensions = Extensions::default();

        assert_eq!(
            to_json_value(&extensions)
                .unwrap()
                .get("org.matrix.msc4262.profiles"),
            None
        );
    }
}
