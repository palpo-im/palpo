//! Types for the [`m.room.member`] event.
//!
//! [`m.room.member`]: https://spec.matrix.org/latest/client-server-api/#mroommember

use std::collections::BTreeMap;

#[cfg(feature = "openapi")]
use salvo::oapi::ToSchema;
use serde::{Deserialize, Deserializer, Serialize};

use crate::PrivOwnedStr;
use crate::events::{
    AnyStrippedStateEvent, BundledStateRelations, PossiblyRedactedStateEventContent, RedactContent,
    RedactedStateEventContent, StateEventType, StaticEventContent,
};
use crate::identifiers::*;
use crate::macros::EventContent;
use crate::room_version_rules::RedactionRules;
use crate::serde::{CanBeEmpty, JsonValue, RawJson, StringEnum};

mod change;

use self::change::membership_change;
pub use self::change::{Change, MembershipChange, MembershipDetails};

/// The content of an `m.room.member` event.
///
/// The current membership state of a user in the room.
///
/// Adjusts the membership state for a user in a room. It is preferable to use
/// the membership APIs (`/rooms/<room id>/invite` etc) when performing
/// membership actions rather than adjusting the state directly as there are a
/// restricted set of valid transformations. For example, user A cannot force
/// user B to join a room, and trying to force this state change directly will
/// fail.
///
/// This event may also include an `invite_room_state` key inside the event's
/// unsigned data, but Palpo doesn't currently expose this; see [#998](https://github.com/palpo/palpo/issues/998).
///
/// The user for which a membership applies is represented by the `state_key`.
/// Under some conditions, the `sender` and `state_key` may not match - this may
/// be interpreted as the `sender` affecting the membership state of the
/// `state_key` user.
///
/// The membership for a given user can change over time. Previous membership
/// can be retrieved from the `prev_content` object on an event. If not present,
/// the user's previous membership must be assumed as leave.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Serialize, Clone, Debug, EventContent)]
#[palpo_event(
    type = "m.room.member",
    kind = State,
    state_key_type = OwnedUserId,
    unsigned_type = RoomMemberUnsigned,
    custom_redacted,
    custom_possibly_redacted,
)]
pub struct RoomMemberEventContent {
    /// The avatar URL for this user, if any.
    #[serde(
        skip_serializing_if = "Option::is_none",
        default,
        deserialize_with = "crate::serde::empty_string_as_none"
    )]
    pub avatar_url: Option<OwnedMxcUri>,

    /// The display name for this user, if any.
    ///
    /// This is added by the homeserver.
    #[serde(rename = "displayname", skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,

    /// Flag indicating whether the room containing this event was created with
    /// the intention of being a direct chat.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_direct: Option<bool>,

    /// The membership state of this user.
    pub membership: MembershipState,

    /// If this member event is the successor to a third party invitation, this
    /// field will contain information about that invitation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub third_party_invite: Option<ThirdPartyInvite>,

    /// The [BlurHash](https://blurha.sh) for the avatar pointed to by `avatar_url`.
    ///
    /// This uses the unstable prefix in
    /// [MSC2448](https://github.com/matrix-org/matrix-spec-proposals/pull/2448).
    #[serde(
        rename = "xyz.amorgan.blurhash",
        skip_serializing_if = "Option::is_none"
    )]
    pub blurhash: Option<String>,

    /// User-supplied text for why their membership has changed.
    ///
    /// For kicks and bans, this is typically the reason for the kick or ban.
    /// For other membership changes, this is a way for the user to
    /// communicate their intent without having to send a message to the
    /// room, such as in a case where Bob rejects an invite from Alice about an
    /// upcoming concert, but can't make it that day.
    ///
    /// Clients are not recommended to show this reason to users when receiving
    /// an invite due to the potential for spam and abuse. Hiding the reason
    /// behind a button or other component is recommended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,

    /// Arbitrarily chosen `UserId` (MxID) of a local user who can send an invite.
    #[serde(rename = "join_authorised_via_users_server")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub join_authorized_via_users_server: Option<OwnedUserId>,

    /// Flag indicating all of this user's events should be redacted.
    ///
    /// This uses the unstable prefix defined in [MSC4293].
    ///
    /// [MSC4293]: https://github.com/matrix-org/matrix-spec-proposals/pull/4293
    #[cfg(feature = "unstable-msc4293")]
    #[serde(
        default,
        rename = "org.matrix.msc4293.redact_events",
        skip_serializing_if = "crate::serde::is_default"
    )]
    pub redact_events: bool,

    #[serde(flatten, skip_serializing_if = "BTreeMap::is_empty")]
    #[cfg_attr(feature = "openapi", salvo(schema(value_type = Object, additional_properties = true)))]
    pub extra_data: BTreeMap<String, JsonValue>,
}

impl<'de> Deserialize<'de> for RoomMemberEventContent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        pub struct RoomMemberEventData {
            #[serde(
                skip_serializing_if = "Option::is_none",
                default,
                deserialize_with = "palpo_core::serde::empty_string_as_none"
            )]
            avatar_url: Option<OwnedMxcUri>,

            #[serde(rename = "displayname", skip_serializing_if = "Option::is_none")]
            display_name: Option<String>,

            #[serde(skip_serializing_if = "Option::is_none")]
            is_direct: Option<bool>,

            membership: MembershipState,

            #[serde(skip_serializing_if = "Option::is_none")]
            third_party_invite: Option<ThirdPartyInvite>,

            #[serde(
                rename = "xyz.amorgan.blurhash",
                skip_serializing_if = "Option::is_none"
            )]
            blurhash: Option<String>,

            #[serde(skip_serializing_if = "Option::is_none")]
            reason: Option<String>,

            #[serde(rename = "join_authorised_via_users_server")]
            #[serde(skip_serializing_if = "Option::is_none")]
            join_authorized_via_users_server: Option<String>,

            #[cfg(feature = "unstable-msc4293")]
            #[serde(default, rename = "org.matrix.msc4293.redact_events")]
            redact_events: bool,

            #[serde(flatten, skip_serializing_if = "BTreeMap::is_empty")]
            extra_data: BTreeMap<String, JsonValue>,
        }

        let RoomMemberEventData {
            avatar_url,
            display_name,
            is_direct,
            membership,
            third_party_invite,
            blurhash,
            reason,
            join_authorized_via_users_server,
            #[cfg(feature = "unstable-msc4293")]
            redact_events,
            extra_data,
        } = RoomMemberEventData::deserialize(deserializer)?;

        let join_authorized_via_users_server =
            join_authorized_via_users_server.and_then(|s| OwnedUserId::try_from(s).ok());
        Ok(Self {
            avatar_url,
            display_name,
            is_direct,
            membership,
            third_party_invite,
            blurhash,
            reason,
            join_authorized_via_users_server,
            #[cfg(feature = "unstable-msc4293")]
            redact_events,
            extra_data,
        })
    }
}

impl RoomMemberEventContent {
    /// Creates a new `RoomMemberEventContent` with the given membership state.
    pub fn new(membership: MembershipState) -> Self {
        Self {
            membership,
            avatar_url: None,
            display_name: None,
            is_direct: None,
            third_party_invite: None,
            blurhash: None,
            reason: None,
            join_authorized_via_users_server: None,
            #[cfg(feature = "unstable-msc4293")]
            redact_events: false,
            extra_data: Default::default(),
        }
    }

    /// Obtain the details about this event that are required to calculate a
    /// membership change.
    ///
    /// This is required when you want to calculate the change a redacted
    /// `m.room.member` event made.
    pub fn details(&self) -> MembershipDetails<'_> {
        MembershipDetails {
            avatar_url: self.avatar_url.as_deref(),
            display_name: self.display_name.as_deref(),
            membership: &self.membership,
        }
    }

    /// Helper function for membership change.
    ///
    /// This requires data from the full event:
    ///
    /// * The previous details computed from `event.unsigned.prev_content`,
    /// * The sender of the event,
    /// * The state key of the event.
    ///
    /// Check [the specification][spec] for details.
    ///
    /// [spec]: https://spec.matrix.org/latest/client-server-api/#mroommember
    pub fn membership_change<'a>(
        &'a self,
        prev_details: Option<MembershipDetails<'a>>,
        sender: &UserId,
        state_key: &UserId,
    ) -> MembershipChange<'a> {
        membership_change(self.details(), prev_details, sender, state_key)
    }
}

impl RedactContent for RoomMemberEventContent {
    type Redacted = RedactedRoomMemberEventContent;

    fn redact(self, rules: &RedactionRules) -> RedactedRoomMemberEventContent {
        RedactedRoomMemberEventContent {
            membership: self.membership,
            third_party_invite: self.third_party_invite.and_then(|i| i.redact(rules)),
            join_authorized_via_users_server: self
                .join_authorized_via_users_server
                .filter(|_| rules.keep_room_member_join_authorised_via_users_server),
        }
    }
}

/// The possibly redacted form of [`RoomMemberEventContent`].
///
/// This type is used when it's not obvious whether the content is redacted or
/// not. All fields except `membership` are optional since they may have been
/// removed during redaction.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Serialize, Deserialize, Clone, Debug)]
#[non_exhaustive]
pub struct PossiblyRedactedRoomMemberEventContent {
    /// The avatar URL for this user, if any.
    #[serde(
        skip_serializing_if = "Option::is_none",
        default,
        deserialize_with = "crate::serde::empty_string_as_none"
    )]
    pub avatar_url: Option<OwnedMxcUri>,

    /// The display name for this user, if any.
    #[serde(rename = "displayname", skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,

    /// Flag indicating whether the room containing this event was created with
    /// the intention of being a direct chat.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_direct: Option<bool>,

    /// The membership state of this user.
    pub membership: MembershipState,

    /// If this member event is the successor to a third party invitation, this
    /// field will contain information about that invitation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub third_party_invite: Option<PossiblyRedactedThirdPartyInvite>,

    /// The [BlurHash](https://blurha.sh) for the avatar pointed to by `avatar_url`.
    #[serde(
        rename = "xyz.amorgan.blurhash",
        skip_serializing_if = "Option::is_none"
    )]
    pub blurhash: Option<String>,

    /// User-supplied text for why their membership has changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,

    /// Arbitrarily chosen `UserId` (MxID) of a local user who can send an invite.
    #[serde(rename = "join_authorised_via_users_server")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub join_authorized_via_users_server: Option<OwnedUserId>,

    /// Flag indicating all of this user's events should be redacted.
    ///
    /// This uses the unstable prefix defined in [MSC4293].
    ///
    /// [MSC4293]: https://github.com/matrix-org/matrix-spec-proposals/pull/4293
    #[cfg(feature = "unstable-msc4293")]
    #[serde(
        default,
        rename = "org.matrix.msc4293.redact_events",
        skip_serializing_if = "crate::serde::is_default"
    )]
    pub redact_events: bool,
}

impl PossiblyRedactedRoomMemberEventContent {
    /// Creates a new `PossiblyRedactedRoomMemberEventContent` with the given membership state.
    pub fn new(membership: MembershipState) -> Self {
        Self {
            membership,
            avatar_url: None,
            display_name: None,
            is_direct: None,
            third_party_invite: None,
            blurhash: None,
            reason: None,
            join_authorized_via_users_server: None,
            #[cfg(feature = "unstable-msc4293")]
            redact_events: false,
        }
    }

    /// Obtain the details about this event that are required to calculate a
    /// membership change.
    pub fn details(&self) -> MembershipDetails<'_> {
        MembershipDetails {
            avatar_url: self.avatar_url.as_deref(),
            display_name: self.display_name.as_deref(),
            membership: &self.membership,
        }
    }
}

impl RedactContent for PossiblyRedactedRoomMemberEventContent {
    type Redacted = RedactedRoomMemberEventContent;

    fn redact(self, rules: &RedactionRules) -> RedactedRoomMemberEventContent {
        RedactedRoomMemberEventContent {
            membership: self.membership,
            third_party_invite: self.third_party_invite.and_then(|i| {
                rules
                    .keep_room_member_third_party_invite_signed
                    .then_some(RedactedThirdPartyInvite { signed: i.signed })
            }),
            join_authorized_via_users_server: self
                .join_authorized_via_users_server
                .filter(|_| rules.keep_room_member_join_authorised_via_users_server),
        }
    }
}

impl From<RoomMemberEventContent> for PossiblyRedactedRoomMemberEventContent {
    fn from(c: RoomMemberEventContent) -> Self {
        Self {
            avatar_url: c.avatar_url,
            display_name: c.display_name,
            is_direct: c.is_direct,
            membership: c.membership,
            third_party_invite: c
                .third_party_invite
                .map(|i| PossiblyRedactedThirdPartyInvite {
                    display_name: Some(i.display_name),
                    signed: i.signed,
                }),
            blurhash: c.blurhash,
            reason: c.reason,
            join_authorized_via_users_server: c.join_authorized_via_users_server,
            #[cfg(feature = "unstable-msc4293")]
            redact_events: c.redact_events,
        }
    }
}

impl From<RedactedRoomMemberEventContent> for PossiblyRedactedRoomMemberEventContent {
    fn from(c: RedactedRoomMemberEventContent) -> Self {
        Self {
            avatar_url: None,
            display_name: None,
            is_direct: None,
            membership: c.membership,
            third_party_invite: c
                .third_party_invite
                .map(|i| PossiblyRedactedThirdPartyInvite {
                    display_name: None,
                    signed: i.signed,
                }),
            blurhash: None,
            reason: None,
            join_authorized_via_users_server: c.join_authorized_via_users_server,
            #[cfg(feature = "unstable-msc4293")]
            redact_events: false,
        }
    }
}

impl PossiblyRedactedStateEventContent for PossiblyRedactedRoomMemberEventContent {
    type StateKey = OwnedUserId;

    fn event_type(&self) -> StateEventType {
        StateEventType::RoomMember
    }
}

impl StaticEventContent for PossiblyRedactedRoomMemberEventContent {
    const TYPE: &'static str = RoomMemberEventContent::TYPE;
    type IsPrefix = <RoomMemberEventContent as StaticEventContent>::IsPrefix;
}

/// A member event that has been redacted.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct RedactedRoomMemberEventContent {
    /// The membership state of this user.
    pub membership: MembershipState,

    /// If this member event is the successor to a third party invitation, this
    /// field will contain information about that invitation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub third_party_invite: Option<RedactedThirdPartyInvite>,

    /// An arbitrary user who has the power to issue invites.
    ///
    /// This is redacted in room versions 8 and below. It is used for validating
    /// joins when the join rule is restricted.
    #[serde(
        rename = "join_authorised_via_users_server",
        skip_serializing_if = "Option::is_none"
    )]
    pub join_authorized_via_users_server: Option<OwnedUserId>,
}

impl RedactedRoomMemberEventContent {
    /// Create a `RedactedRoomMemberEventContent` with the given membership.
    pub fn new(membership: MembershipState) -> Self {
        Self {
            membership,
            third_party_invite: None,
            join_authorized_via_users_server: None,
        }
    }

    /// Obtain the details about this event that are required to calculate a
    /// membership change.
    ///
    /// This is required when you want to calculate the change a redacted
    /// `m.room.member` event made.
    pub fn details(&self) -> MembershipDetails<'_> {
        MembershipDetails {
            avatar_url: None,
            display_name: None,
            membership: &self.membership,
        }
    }

    /// Helper function for membership change.
    ///
    /// Since redacted events don't have `unsigned.prev_content`, you have to
    /// pass the `.details()` of the previous `m.room.member` event manually
    /// (if there is a previous `m.room.member` event).
    ///
    /// This also requires data from the full event:
    ///
    /// * The sender of the event,
    /// * The state key of the event.
    ///
    /// Check [the specification][spec] for details.
    ///
    /// [spec]: https://spec.matrix.org/latest/client-server-api/#mroommember
    pub fn membership_change<'a>(
        &'a self,
        prev_details: Option<MembershipDetails<'a>>,
        sender: &UserId,
        state_key: &UserId,
    ) -> MembershipChange<'a> {
        membership_change(self.details(), prev_details, sender, state_key)
    }
}

impl RedactedStateEventContent for RedactedRoomMemberEventContent {
    type StateKey = OwnedUserId;

    fn event_type(&self) -> StateEventType {
        StateEventType::RoomMember
    }
}

impl StaticEventContent for RedactedRoomMemberEventContent {
    const TYPE: &'static str = RoomMemberEventContent::TYPE;
    type IsPrefix = <RoomMemberEventContent as StaticEventContent>::IsPrefix;
}

impl RoomMemberEvent {
    /// Obtain the membership state, regardless of whether this event is
    /// redacted.
    pub fn membership(&self) -> &MembershipState {
        match self {
            Self::Original(ev) => &ev.content.membership,
            Self::Redacted(ev) => &ev.content.membership,
        }
    }

    /// Determines whether the user's events should be redacted based on their membership.
    ///
    /// Using [MSC4293], if `redact_events` is `true`, the sender is different from the state
    /// key, and the membership is `ban` or `leave` (kick), `true` is returned. Otherwise, the
    /// flag should be ignored, and `false` is returned.
    ///
    /// [MSC4293]: https://github.com/matrix-org/matrix-spec-proposals/pull/4293
    #[cfg(feature = "unstable-msc4293")]
    pub fn should_redact_events(&self) -> bool {
        match self {
            Self::Original(ev) => {
                ev.content.redact_events
                    && ev.state_key != ev.sender
                    && matches!(
                        ev.content.membership,
                        MembershipState::Ban | MembershipState::Leave
                    )
            }
            Self::Redacted(_) => false,
        }
    }
}

impl SyncRoomMemberEvent {
    /// Obtain the membership state, regardless of whether this event is
    /// redacted.
    pub fn membership(&self) -> &MembershipState {
        match self {
            Self::Original(ev) => &ev.content.membership,
            Self::Redacted(ev) => &ev.content.membership,
        }
    }

    /// Determines whether the user's events should be redacted based on their membership.
    ///
    /// Using [MSC4293], if `redact_events` is `true`, the sender is different from the state
    /// key, and the membership is `ban` or `leave` (kick), `true` is returned. Otherwise, the
    /// flag should be ignored, and `false` is returned.
    ///
    /// [MSC4293]: https://github.com/matrix-org/matrix-spec-proposals/pull/4293
    #[cfg(feature = "unstable-msc4293")]
    pub fn should_redact_events(&self) -> bool {
        match self {
            Self::Original(ev) => {
                ev.content.redact_events
                    && ev.state_key != ev.sender
                    && matches!(
                        ev.content.membership,
                        MembershipState::Ban | MembershipState::Leave
                    )
            }
            Self::Redacted(_) => false,
        }
    }
}

/// The membership state of a user.
#[doc = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/doc/string_enum.md"))]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, StringEnum)]
#[palpo_enum(rename_all = "lowercase")]
#[non_exhaustive]
pub enum MembershipState {
    /// The user is banned.
    Ban,

    /// The user has been invited.
    Invite,

    /// The user has joined.
    Join,

    /// The user has requested to join.
    Knock,

    /// The user has left.
    Leave,

    #[doc(hidden)]
    _Custom(PrivOwnedStr),
}

/// Information about a third party invitation.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct ThirdPartyInvite {
    /// A name which can be displayed to represent the user instead of their
    /// third party identifier.
    pub display_name: String,

    /// A block of content which has been signed, which servers can use to
    /// verify the event.
    ///
    /// Clients should ignore this.
    pub signed: SignedContent,
}

impl ThirdPartyInvite {
    /// Creates a new `ThirdPartyInvite` with the given display name and signed
    /// content.
    pub fn new(display_name: String, signed: SignedContent) -> Self {
        Self {
            display_name,
            signed,
        }
    }

    /// Transform `self` into a redacted form (removing most or all fields)
    /// according to the spec.
    ///
    /// Returns `None` if the field for this object was redacted in the given
    /// room version, otherwise returns the redacted form.
    fn redact(self, rules: &RedactionRules) -> Option<RedactedThirdPartyInvite> {
        rules
            .keep_room_member_third_party_invite_signed
            .then_some(RedactedThirdPartyInvite {
                signed: self.signed,
            })
    }
}

/// Redacted information about a third party invitation.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct RedactedThirdPartyInvite {
    /// A block of content which has been signed, which servers can use to
    /// verify the event.
    ///
    /// Clients should ignore this.
    pub signed: SignedContent,
}

/// Possibly redacted information about a third party invitation.
///
/// The `display_name` field is `None` when the content has been redacted.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct PossiblyRedactedThirdPartyInvite {
    /// A name which can be displayed to represent the user instead of their
    /// third party identifier.
    ///
    /// `None` if the event has been redacted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,

    /// A block of content which has been signed, which servers can use to
    /// verify the event.
    pub signed: SignedContent,
}

/// A block of content which has been signed, which servers can use to verify a
/// third party invitation.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SignedContent {
    /// The invited Matrix user ID.
    ///
    /// Must be equal to the user_id property of the event.
    pub mxid: OwnedUserId,

    /// A single signature from the verifying server, in the format specified by
    /// the Signing Events section of the server-server API.
    #[cfg_attr(feature = "openapi", salvo(schema(value_type = Object, additional_properties = true)))]
    pub signatures: ServerSignatures,

    /// The token property of the containing `third_party_invite` object.
    pub token: String,
}

impl SignedContent {
    /// Creates a new `SignedContent` with the given mxid, signature and token.
    pub fn new(signatures: ServerSignatures, mxid: OwnedUserId, token: String) -> Self {
        Self {
            mxid,
            signatures,
            token,
        }
    }
}

impl OriginalRoomMemberEvent {
    /// Obtain the details about this event that are required to calculate a
    /// membership change.
    ///
    /// This is required when you want to calculate the change a redacted
    /// `m.room.member` event made.
    pub fn details(&self) -> MembershipDetails<'_> {
        self.content.details()
    }

    /// Get a reference to the `prev_content` in unsigned, if it exists.
    ///
    /// Shorthand for `event.unsigned.prev_content.as_ref()`
    pub fn prev_content(&self) -> Option<&PossiblyRedactedRoomMemberEventContent> {
        self.unsigned.prev_content.as_ref()
    }

    /// The sender of the state event replaced by this membership event.
    pub fn prev_sender(&self) -> Option<&UserId> {
        self.unsigned.prev_sender.as_deref()
    }

    fn prev_details(&self) -> Option<MembershipDetails<'_>> {
        self.prev_content().map(|c| c.details())
    }

    /// Helper function for membership change.
    ///
    /// Check [the specification][spec] for details.
    ///
    /// [spec]: https://spec.matrix.org/latest/client-server-api/#mroommember
    pub fn membership_change(&self) -> MembershipChange<'_> {
        membership_change(
            self.details(),
            self.prev_details(),
            &self.sender,
            &self.state_key,
        )
    }

    /// Determines whether the user's events should be redacted based on their membership.
    ///
    /// Using [MSC4293], if `redact_events` is `true`, the sender is different from the state
    /// key, and the membership is `ban` or `leave` (kick), `true` is returned. Otherwise, the
    /// flag should be ignored, and `false` is returned.
    ///
    /// [MSC4293]: https://github.com/matrix-org/matrix-spec-proposals/pull/4293
    #[cfg(feature = "unstable-msc4293")]
    pub fn should_redact_events(&self) -> bool {
        self.content.redact_events
            && self.state_key != self.sender
            && matches!(
                self.content.membership,
                MembershipState::Ban | MembershipState::Leave
            )
    }
}

impl RedactedRoomMemberEvent {
    /// Obtain the details about this event that are required to calculate a
    /// membership change.
    ///
    /// This is required when you want to calculate the change a redacted
    /// `m.room.member` event made.
    pub fn details(&self) -> MembershipDetails<'_> {
        self.content.details()
    }

    /// Helper function for membership change.
    ///
    /// Since redacted events don't have `unsigned.prev_content`, you have to
    /// pass the `.details()` of the previous `m.room.member` event manually
    /// (if there is a previous `m.room.member` event).
    ///
    /// Check [the specification][spec] for details.
    ///
    /// [spec]: https://spec.matrix.org/latest/client-server-api/#mroommember
    pub fn membership_change<'a>(
        &'a self,
        prev_details: Option<MembershipDetails<'a>>,
    ) -> MembershipChange<'a> {
        membership_change(self.details(), prev_details, &self.sender, &self.state_key)
    }
}

impl OriginalSyncRoomMemberEvent {
    /// Obtain the details about this event that are required to calculate a
    /// membership change.
    ///
    /// This is required when you want to calculate the change a redacted
    /// `m.room.member` event made.
    pub fn details(&self) -> MembershipDetails<'_> {
        self.content.details()
    }

    /// Get a reference to the `prev_content` in unsigned, if it exists.
    ///
    /// Shorthand for `event.unsigned.prev_content.as_ref()`
    pub fn prev_content(&self) -> Option<&PossiblyRedactedRoomMemberEventContent> {
        self.unsigned.prev_content.as_ref()
    }

    /// The sender of the state event replaced by this membership event.
    pub fn prev_sender(&self) -> Option<&UserId> {
        self.unsigned.prev_sender.as_deref()
    }

    fn prev_details(&self) -> Option<MembershipDetails<'_>> {
        self.prev_content().map(|c| c.details())
    }

    /// Helper function for membership change.
    ///
    /// Check [the specification][spec] for details.
    ///
    /// [spec]: https://spec.matrix.org/latest/client-server-api/#mroommember
    pub fn membership_change(&self) -> MembershipChange<'_> {
        membership_change(
            self.details(),
            self.prev_details(),
            &self.sender,
            &self.state_key,
        )
    }
}

impl RedactedSyncRoomMemberEvent {
    /// Obtain the details about this event that are required to calculate a
    /// membership change.
    ///
    /// This is required when you want to calculate the change a redacted
    /// `m.room.member` event made.
    pub fn details(&self) -> MembershipDetails<'_> {
        self.content.details()
    }

    /// Helper function for membership change.
    ///
    /// Since redacted events don't have `unsigned.prev_content`, you have to
    /// pass the `.details()` of the previous `m.room.member` event manually
    /// (if there is a previous `m.room.member` event).
    ///
    /// Check [the specification][spec] for details.
    ///
    /// [spec]: https://spec.matrix.org/latest/client-server-api/#mroommember
    pub fn membership_change<'a>(
        &'a self,
        prev_details: Option<MembershipDetails<'a>>,
    ) -> MembershipChange<'a> {
        membership_change(self.details(), prev_details, &self.sender, &self.state_key)
    }
}

impl StrippedRoomMemberEvent {
    /// Obtain the details about this event that are required to calculate a
    /// membership change.
    ///
    /// This is required when you want to calculate the change a redacted
    /// `m.room.member` event made.
    pub fn details(&self) -> MembershipDetails<'_> {
        self.content.details()
    }

    /// Helper function for membership change.
    ///
    /// Since stripped events don't have `unsigned.prev_content`, you have to
    /// pass the `.details()` of the previous `m.room.member` event manually
    /// (if there is a previous `m.room.member` event).
    ///
    /// Check [the specification][spec] for details.
    ///
    /// [spec]: https://spec.matrix.org/latest/client-server-api/#mroommember
    pub fn membership_change<'a>(
        &'a self,
        prev_details: Option<MembershipDetails<'a>>,
    ) -> MembershipChange<'a> {
        membership_change(self.details(), prev_details, &self.sender, &self.state_key)
    }
}

/// Extra information about a message event that is not incorporated into the
/// event's hash.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Default, Deserialize)]
pub struct RoomMemberUnsigned {
    /// The time in milliseconds that has elapsed since the event was sent.
    ///
    /// This field is generated by the local homeserver, and may be incorrect if
    /// the local time on at least one of the two servers is out of sync,
    /// which can cause the age to either be negative or greater than it
    /// actually is.
    pub age: Option<i64>,

    /// The client-supplied transaction ID, if the client being given the event
    /// is the same one which sent it.
    pub transaction_id: Option<OwnedTransactionId>,

    /// The requesting user's room membership immediately after this event.
    pub membership: Option<MembershipState>,

    /// The event ID of the state event replaced by this event.
    ///
    /// Generated by the local homeserver regardless of history visibility, unlike `prev_content`.
    pub replaces_state: Option<OwnedEventId>,

    /// Optional previous content of the event.
    pub prev_content: Option<PossiblyRedactedRoomMemberEventContent>,

    /// The sender of the state event replaced by this event.
    pub prev_sender: Option<OwnedUserId>,

    /// Stripped state events to assist the receiver in identifying the room when receiving an
    /// invite.
    #[serde(default)]
    pub invite_room_state: Vec<RawJson<AnyStrippedStateEvent>>,

    /// Stripped state events to assist the receiver in identifying the room after knocking.
    #[serde(default)]
    pub knock_room_state: Vec<RawJson<AnyStrippedStateEvent>>,

    /// [Bundled aggregations] of related child events.
    ///
    /// [Bundled aggregations]: https://spec.matrix.org/latest/client-server-api/#aggregations-of-child-events
    #[serde(rename = "m.relations", default)]
    pub relations: BundledStateRelations,
}

impl RoomMemberUnsigned {
    /// Create a new `Unsigned` with fields set to `None`.
    pub fn new() -> Self {
        Self::default()
    }
}

impl CanBeEmpty for RoomMemberUnsigned {
    /// Whether this unsigned data is empty (all fields are `None`).
    ///
    /// This method is used to determine whether to skip serializing the
    /// `unsigned` field in room events. Do not use it to determine whether
    /// an incoming `unsigned` field was present - it could still have been
    /// present but contained none of the known fields.
    fn is_empty(&self) -> bool {
        let Self {
            age,
            transaction_id,
            membership,
            replaces_state,
            prev_content,
            prev_sender,
            invite_room_state,
            knock_room_state,
            relations,
        } = self;
        age.is_none()
            && transaction_id.is_none()
            && membership.is_none()
            && replaces_state.is_none()
            && prev_content.is_none()
            && prev_sender.is_none()
            && invite_room_state.is_empty()
            && knock_room_state.is_empty()
            && relations.is_empty()
    }
}
