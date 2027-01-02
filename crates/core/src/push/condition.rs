use std::borrow::Cow;
use std::collections::BTreeMap;
use std::future::Future;
use std::ops::RangeBounds;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::{Arc, LazyLock, Mutex};

use indexmap::IndexMap;
use regex::bytes::Regex;
#[cfg(feature = "openapi")]
use salvo::oapi::ToSchema;
use serde::{Deserialize, Serialize};
use wildmatch::WildMatch;

use crate::macros::StringEnum;
use crate::power_levels::NotificationPowerLevels;
use crate::room_version_rules::RoomPowerLevelsRules;
use crate::serde::JsonObject;
use crate::{EventId, OwnedRoomId, OwnedUserId, PrivOwnedStr, RoomVersionId, UserId};

mod condition_serde;
mod flattened_json;
mod room_member_count_is;

pub use self::flattened_json::{FlattenedJson, FlattenedJsonValue, ScalarJsonValue};
pub use self::room_member_count_is::{ComparisonOperator, RoomMemberCountIs};

/// Features supported by room versions.
#[doc = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/doc/string_enum.md"))]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, StringEnum)]
pub enum RoomVersionFeature {
    /// m.extensible_events
    ///
    /// The room supports [extensible events].
    ///
    /// [extensible events]: https://github.com/matrix-org/matrix-spec-proposals/pull/1767
    #[palpo_enum(rename = "org.matrix.msc3932.extensible_events")]
    ExtensibleEvents,

    #[doc(hidden)]
    #[cfg_attr(feature = "openapi", salvo(schema(skip)))]
    _Custom(PrivOwnedStr),
}

impl RoomVersionFeature {
    /// Get the default features for the given room version.
    pub fn list_for_room_version(version: &RoomVersionId) -> Vec<Self> {
        match version {
            RoomVersionId::V1
            | RoomVersionId::V2
            | RoomVersionId::V3
            | RoomVersionId::V4
            | RoomVersionId::V5
            | RoomVersionId::V6
            | RoomVersionId::V7
            | RoomVersionId::V8
            | RoomVersionId::V9
            | RoomVersionId::V10
            | RoomVersionId::V11
            | RoomVersionId::V12
            | RoomVersionId::_Custom(_) => vec![],
            #[cfg(feature = "unstable-msc2870")]
            RoomVersionId::MSC2870 => vec![],
        }
    }
}

/// A condition that must apply for an associated push rule's action to be taken.
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum PushCondition {
    /// Whether this room is listed in the recipient's global `m.direct` account data.
    #[cfg(feature = "unstable-msc4563")]
    #[serde(rename = "eu.cyrneko.msc4563.direct_message")]
    DirectMessage,

    /// A glob pattern match on a field of the event.
    EventMatch(EventMatchConditionData),

    /// Matches unencrypted messages where `content.body` contains the owner's
    /// display name in that room.
    #[deprecated]
    ContainsDisplayName,

    /// Matches the current number of members in the room.
    RoomMemberCount(RoomMemberCountConditionData),

    /// Takes into account the current power levels in the room, ensuring the
    /// sender of the event has high enough power to trigger the
    /// notification.
    SenderNotificationPermission(SenderNotificationPermissionConditionData),

    /// Apply the rule only to rooms that support a given feature.
    #[cfg(feature = "unstable-msc3931")]
    #[serde(rename = "org.matrix.msc3931.room_version_supports")]
    RoomVersionSupports(RoomVersionSupportsConditionData),

    /// Exact value match on a property of the event.
    EventPropertyIs(EventPropertyIsConditionData),

    /// Exact value match on a value in an array property of the event.
    EventPropertyContains(EventPropertyContainsConditionData),

    /// Matches a thread event based on the user's thread subscription status, as defined by
    /// [MSC4306].
    ///
    /// [MSC4306]: https://github.com/matrix-org/matrix-spec-proposals/pull/4306
    #[cfg(feature = "unstable-msc4306")]
    #[serde(rename = "io.element.msc4306.thread_subscription")]
    ThreadSubscription(ThreadSubscriptionConditionData),

    #[doc(hidden)]
    #[serde(untagged)]
    #[cfg_attr(feature = "openapi", salvo(schema(skip)))]
    _Custom(_CustomPushCondition),
}

impl PushCondition {
    /// The value of the `kind` field for this condition.
    pub fn kind(&self) -> &str {
        match self {
            Self::EventMatch(_) => "event_match",
            #[allow(deprecated)]
            Self::ContainsDisplayName => "contains_display_name",
            #[cfg(feature = "unstable-msc4563")]
            Self::DirectMessage => "eu.cyrneko.msc4563.direct_message",
            Self::RoomMemberCount(_) => "room_member_count",
            Self::SenderNotificationPermission(_) => "sender_notification_permission",
            #[cfg(feature = "unstable-msc3931")]
            Self::RoomVersionSupports(_) => "org.matrix.msc3931.room_version_supports",
            Self::EventPropertyIs(_) => "event_property_is",
            Self::EventPropertyContains(_) => "event_property_contains",
            #[cfg(feature = "unstable-msc4306")]
            Self::ThreadSubscription(_) => "io.element.msc4306.thread_subscription",
            Self::_Custom(condition) => &condition.kind,
        }
    }

    /// The data of this `PushCondition`.
    ///
    /// The returned JSON object won't contain the `kind` field, use [`.kind()`](Self::kind) to
    /// access it.
    ///
    /// Prefer to use the public variants of `PushCondition` where possible; this method is meant
    /// to be used for custom conditions only.
    pub fn data(&self) -> Cow<'_, JsonObject> {
        fn serialize<T: Serialize>(obj: T) -> JsonObject {
            match serde_json::to_value(obj).expect("push condition serialization to succeed") {
                serde_json::Value::Object(obj) => obj,
                _ => panic!("all push condition variants must serialize to objects"),
            }
        }

        match self {
            Self::EventMatch(c) => Cow::Owned(serialize(c)),
            #[allow(deprecated)]
            Self::ContainsDisplayName => Cow::Owned(JsonObject::new()),
            #[cfg(feature = "unstable-msc4563")]
            Self::DirectMessage => Cow::Owned(JsonObject::new()),
            Self::RoomMemberCount(c) => Cow::Owned(serialize(c)),
            Self::SenderNotificationPermission(c) => Cow::Owned(serialize(c)),
            #[cfg(feature = "unstable-msc3931")]
            Self::RoomVersionSupports(c) => Cow::Owned(serialize(c)),
            Self::EventPropertyIs(c) => Cow::Owned(serialize(c)),
            Self::EventPropertyContains(c) => Cow::Owned(serialize(c)),
            #[cfg(feature = "unstable-msc4306")]
            Self::ThreadSubscription(c) => Cow::Owned(serialize(c)),
            Self::_Custom(c) => Cow::Borrowed(&c.data),
        }
    }
}

impl From<EventMatchConditionData> for PushCondition {
    fn from(value: EventMatchConditionData) -> Self {
        Self::EventMatch(value)
    }
}

impl From<RoomMemberCountConditionData> for PushCondition {
    fn from(value: RoomMemberCountConditionData) -> Self {
        Self::RoomMemberCount(value)
    }
}

impl From<SenderNotificationPermissionConditionData> for PushCondition {
    fn from(value: SenderNotificationPermissionConditionData) -> Self {
        Self::SenderNotificationPermission(value)
    }
}

#[cfg(feature = "unstable-msc3931")]
impl From<RoomVersionSupportsConditionData> for PushCondition {
    fn from(value: RoomVersionSupportsConditionData) -> Self {
        Self::RoomVersionSupports(value)
    }
}

impl From<EventPropertyIsConditionData> for PushCondition {
    fn from(value: EventPropertyIsConditionData) -> Self {
        Self::EventPropertyIs(value)
    }
}

impl From<EventPropertyContainsConditionData> for PushCondition {
    fn from(value: EventPropertyContainsConditionData) -> Self {
        Self::EventPropertyContains(value)
    }
}

#[cfg(feature = "unstable-msc4306")]
impl From<ThreadSubscriptionConditionData> for PushCondition {
    fn from(value: ThreadSubscriptionConditionData) -> Self {
        Self::ThreadSubscription(value)
    }
}

/// Data for the `event_match` [`PushCondition`].
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[non_exhaustive]
pub struct EventMatchConditionData {
    /// The [dot-separated path] of the property of the event to match.
    ///
    /// [dot-separated path]: https://spec.matrix.org/latest/appendices/#dot-separated-property-paths
    pub key: String,

    /// The glob-style pattern to match against.
    ///
    /// Patterns with no special glob characters should be treated as having
    /// asterisks prepended and appended when testing the condition.
    pub pattern: String,
}

impl EventMatchConditionData {
    /// Construct a new `EventMatchConditionData` with the given path and pattern.
    pub fn new(key: String, pattern: String) -> Self {
        Self { key, pattern }
    }

    fn applies(&self, event: &FlattenedJson, context: &PushConditionRoomCtx) -> bool {
        check_event_match(event, &self.key, &self.pattern, context)
    }
}

/// Data for the `room_member_count` [`PushCondition`].
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RoomMemberCountConditionData {
    /// The condition on the current number of members in the room.
    pub is: RoomMemberCountIs,
}

impl RoomMemberCountConditionData {
    /// Construct a new `RoomMemberCountConditionData` with the given condition.
    pub fn new(is: RoomMemberCountIs) -> Self {
        Self { is }
    }

    fn applies(&self, context: &PushConditionRoomCtx) -> bool {
        self.is.contains(&context.member_count)
    }
}

/// Data for the `sender_notification_permission` [`PushCondition`].
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SenderNotificationPermissionConditionData {
    /// The field in the power level event the user needs a minimum power level for.
    ///
    /// Fields must be specified under the `notifications` property in the power level event's
    /// `content`.
    pub key: String,
}

impl SenderNotificationPermissionConditionData {
    /// Construct a new `SenderNotificationPermissionConditionData` with the given field.
    pub fn new(key: String) -> Self {
        Self { key }
    }

    fn applies(&self, event: &FlattenedJson, context: &PushConditionRoomCtx) -> bool {
        let Some(power_levels) = &context.power_levels else {
            return false;
        };

        let Some(sender_id) = event
            .get_str("sender")
            .and_then(|v| <&UserId>::try_from(v).ok())
        else {
            return false;
        };

        let sender_level = power_levels
            .users
            .get(sender_id)
            .unwrap_or(&power_levels.users_default);

        match power_levels.notifications.get(&self.key) {
            Some(level) => sender_level >= level,
            None => false,
        }
    }
}

/// Data for the `room_version_supports` [`PushCondition`].
#[cfg(feature = "unstable-msc3931")]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RoomVersionSupportsConditionData {
    /// The feature the room must support for the push rule to apply.
    pub feature: RoomVersionFeature,
}

#[cfg(feature = "unstable-msc3931")]
impl RoomVersionSupportsConditionData {
    /// Construct a new `RoomVersionSupportsConditionData` with the given feature.
    pub fn new(feature: RoomVersionFeature) -> Self {
        Self { feature }
    }

    fn applies(&self, context: &PushConditionRoomCtx) -> bool {
        match &self.feature {
            RoomVersionFeature::ExtensibleEvents => context
                .supported_features
                .contains(&RoomVersionFeature::ExtensibleEvents),
            RoomVersionFeature::_Custom(_) => false,
        }
    }
}

/// Data for the `event_property_is` [`PushCondition`].
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[non_exhaustive]
pub struct EventPropertyIsConditionData {
    /// The [dot-separated path] of the property of the event to match.
    ///
    /// [dot-separated path]: https://spec.matrix.org/latest/appendices/#dot-separated-property-paths
    pub key: String,

    /// The value to match against.
    #[cfg_attr(feature = "openapi", salvo(schema(value_type = Object, additional_properties = true)))]
    pub value: ScalarJsonValue,
}

impl EventPropertyIsConditionData {
    /// Construct a new `EventPropertyIsConditionData` with the given path and value.
    pub fn new(key: String, value: ScalarJsonValue) -> Self {
        Self { key, value }
    }

    fn applies(&self, event: &FlattenedJson) -> bool {
        event
            .get(&self.key)
            .is_some_and(|value| value == &self.value)
    }
}

/// Data for the `event_property_contains` [`PushCondition`].
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[non_exhaustive]
pub struct EventPropertyContainsConditionData {
    /// The [dot-separated path] of the property of the event to match.
    ///
    /// [dot-separated path]: https://spec.matrix.org/latest/appendices/#dot-separated-property-paths
    pub key: String,

    /// The value to match against.
    #[cfg_attr(feature = "openapi", salvo(schema(value_type = Object, additional_properties = true)))]
    pub value: ScalarJsonValue,
}

impl EventPropertyContainsConditionData {
    /// Construct a new `EventPropertyContainsConditionData` with the given path and value.
    pub fn new(key: String, value: ScalarJsonValue) -> Self {
        Self { key, value }
    }

    fn applies(&self, event: &FlattenedJson) -> bool {
        event
            .get(&self.key)
            .and_then(FlattenedJsonValue::as_array)
            .is_some_and(|array| array.contains(&self.value))
    }
}

/// Data for the `io.element.msc4306.thread_subscription` [`PushCondition`].
#[cfg(feature = "unstable-msc4306")]
#[cfg_attr(feature = "openapi", derive(ToSchema))]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ThreadSubscriptionConditionData {
    /// Whether the user must be subscribed (`true`) or unsubscribed (`false`) to the thread
    /// for the condition to match.
    pub subscribed: bool,
}

#[cfg(feature = "unstable-msc4306")]
impl ThreadSubscriptionConditionData {
    /// Construct a new `ThreadSubscriptionConditionData` with the given subscription state.
    pub fn new(subscribed: bool) -> Self {
        Self { subscribed }
    }

    async fn applies(&self, event: &FlattenedJson, context: &PushConditionRoomCtx) -> bool {
        let Some(has_thread_subscription_fn) = &context.has_thread_subscription_fn else {
            return false;
        };

        if event.get_str("content.m\\.relates_to.rel_type") != Some("m.thread") {
            return false;
        }

        let Some(Ok(thread_root)) = event
            .get_str("content.m\\.relates_to.event_id")
            .map(<&EventId>::try_from)
        else {
            return false;
        };

        self.subscribed == has_thread_subscription_fn(thread_root).await
    }
}

pub(super) fn check_event_match(
    event: &FlattenedJson,
    key: &str,
    pattern: &str,
    context: &PushConditionRoomCtx,
) -> bool {
    let value = match key {
        "room_id" => context.room_id.as_str(),
        _ => match event.get_str(key) {
            Some(v) => v,
            None => return false,
        },
    };

    value.matches_pattern(pattern, key == "content.body")
}

impl PushCondition {
    /// Check if this condition applies to the event.
    ///
    /// # Arguments
    ///
    /// * `event` - The flattened JSON representation of a room message event.
    /// * `context` - The context of the room at the time of the event. If the power levels context
    ///   is missing from it, conditions that depend on it will never apply.
    pub async fn applies(&self, event: &FlattenedJson, context: &PushConditionRoomCtx) -> bool {
        if event
            .get_str("sender")
            .is_some_and(|sender| sender == context.user_id)
        {
            return false;
        }

        match self {
            Self::EventMatch(condition) => condition.applies(event, context),
            #[allow(deprecated)]
            Self::ContainsDisplayName => {
                let value = match event.get_str("content.body") {
                    Some(v) => v,
                    None => return false,
                };

                value.matches_pattern(&context.user_display_name, true)
            }
            Self::RoomMemberCount(condition) => condition.applies(context),
            #[cfg(feature = "unstable-msc4563")]
            Self::DirectMessage => context.is_direct,
            Self::SenderNotificationPermission(condition) => condition.applies(event, context),

            #[cfg(feature = "unstable-msc3931")]
            Self::RoomVersionSupports(condition) => condition.applies(context),
            Self::EventPropertyIs(condition) => condition.applies(event),
            Self::EventPropertyContains(condition) => condition.applies(event),
            #[cfg(feature = "unstable-msc4306")]
            Self::ThreadSubscription(condition) => condition.applies(event, context).await,
            Self::_Custom(_) => false,
        }
    }
}

/// An unknown push condition.
#[doc(hidden)]
#[derive(Clone, Debug, Serialize)]
#[allow(clippy::exhaustive_structs)]
pub struct _CustomPushCondition {
    /// The kind of the condition.
    pub(super) kind: String,

    /// The additional fields that the condition contains.
    #[serde(flatten)]
    pub(super) data: JsonObject,
}

/// The context of the room associated to an event to be able to test all push
/// conditions.
#[derive(Clone)]
#[allow(clippy::exhaustive_structs)]
pub struct PushConditionRoomCtx {
    /// The ID of the room.
    pub room_id: OwnedRoomId,

    /// Whether the recipient lists this room in `m.direct`.
    #[cfg(feature = "unstable-msc4563")]
    pub is_direct: bool,

    /// The number of members in the room.
    pub member_count: u64,

    /// The user's matrix ID.
    pub user_id: OwnedUserId,

    /// The display name of the current user in the room.
    pub user_display_name: String,

    /// The room power levels context for the room.
    ///
    /// If this is missing, push rules that require this will never match.
    pub power_levels: Option<PushConditionPowerLevelsCtx>,

    /// The list of features this room's version or the room itself supports.
    #[cfg(feature = "unstable-msc3931")]
    pub supported_features: Vec<RoomVersionFeature>,

    /// A closure that returns a future indicating if the given thread (represented by its thread
    /// root event id) is subscribed to by the current user, where subscriptions are defined as per
    /// [MSC4306].
    ///
    /// [MSC4306]: https://github.com/matrix-org/matrix-spec-proposals/pull/4306
    #[cfg(feature = "unstable-msc4306")]
    pub has_thread_subscription_fn: Option<Arc<HasThreadSubscriptionFn>>,

    /// When the `unstable-msc4306` feature is enabled with the field above, it changes the auto
    /// trait implementations of the struct to `!RefUnwindSafe` and `!UnwindSafe`. So we use
    /// `PhantomData` to keep the same bounds on the field when the feature is disabled, to always
    /// have the same auto trait implementations.
    #[cfg(not(feature = "unstable-msc4306"))]
    has_thread_subscription_fn: std::marker::PhantomData<Arc<HasThreadSubscriptionFn>>,
}
impl PushConditionRoomCtx {
    /// Create a new `PushConditionRoomCtx`.
    pub fn new(
        room_id: OwnedRoomId,
        member_count: u64,
        user_id: OwnedUserId,
        user_display_name: String,
    ) -> Self {
        Self {
            room_id,
            member_count,
            user_id,
            user_display_name,
            #[cfg(feature = "unstable-msc4563")]
            is_direct: false,
            power_levels: None,
            #[cfg(feature = "unstable-msc3931")]
            supported_features: Vec::new(),
            has_thread_subscription_fn: Default::default(),
        }
    }

    /// Set a function to check if the user is subscribed to a thread, so as to define the push
    /// rules defined in [MSC4306].
    ///
    /// [MSC4306]: https://github.com/matrix-org/matrix-spec-proposals/pull/4306
    #[cfg(feature = "unstable-msc4306")]
    pub fn with_has_thread_subscription_fn(
        self,
        #[cfg(not(target_family = "wasm"))]
        has_thread_subscription_fn: impl for<'a> Fn(
            &'a EventId,
        ) -> HasThreadSubscriptionFuture<'a>
        + Send
        + Sync
        + 'static,
        #[cfg(target_family = "wasm")]
        has_thread_subscription_fn: impl for<'a> Fn(
            &'a EventId,
        ) -> HasThreadSubscriptionFuture<'a>
        + 'static,
    ) -> Self {
        Self {
            has_thread_subscription_fn: Some(Arc::new(has_thread_subscription_fn)),
            ..self
        }
    }

    /// Add the given power levels context to this `PushConditionRoomCtx`.
    pub fn with_power_levels(self, power_levels: PushConditionPowerLevelsCtx) -> Self {
        Self {
            power_levels: Some(power_levels),
            ..self
        }
    }
}

/// The room power levels context to be able to test the corresponding push
/// conditions.
#[derive(Clone, Debug)]
#[allow(clippy::exhaustive_structs)]
pub struct PushConditionPowerLevelsCtx {
    /// The power levels of the users of the room.
    pub users: BTreeMap<OwnedUserId, i64>,

    /// The default power level of the users of the room.
    pub users_default: i64,

    /// The notification power levels of the room.
    pub notifications: NotificationPowerLevels,

    /// The tweaks for determining the power level of a user.
    pub rules: RoomPowerLevelsRules,
}

impl PushConditionPowerLevelsCtx {
    /// Create a new `PushConditionPowerLevelsCtx`.
    pub fn new(
        users: BTreeMap<OwnedUserId, i64>,
        users_default: i64,
        notifications: NotificationPowerLevels,
        rules: RoomPowerLevelsRules,
    ) -> Self {
        Self {
            users,
            users_default,
            notifications,
            rules,
        }
    }
}

/// Additional functions for character matching.
trait CharExt {
    /// Whether or not this char can be part of a word.
    fn is_word_char(&self) -> bool;
}

/// The characters that can be part of a word, as the content of a regex character class.
///
/// This respects the spec, which defines a word boundary as any character not in the sets
/// `[A-Z]`, `[a-z]`, `[0-9]` or `_`.
#[cfg(not(feature = "compat-push-unicode-word-boundaries"))]
const WORD_CHARS: &str = "A-Za-z0-9_";

/// The characters that can be part of a word, as the content of a regex character class.
///
/// This deviates from the spec. It is adapted from the [Unicode word boundary rules], which don't
/// define such a list, without Hangul because Korean attaches particles to words, and without emoji
/// modifiers like `U+FE0F`.
///
/// [Unicode word boundary rules]: https://www.unicode.org/reports/tr29/#Word_Boundary_Rules
#[cfg(feature = "compat-push-unicode-word-boundaries")]
const WORD_CHARS: &str = r"\p{wb=ALetter}\p{wb=Hebrew_Letter}\p{wb=Numeric}\p{wb=ExtendNumLet}\p{wb=Extend}--[\p{sc=Hangul}\p{Variation_Selector}\p{Emoji_Modifier}]";

impl CharExt for char {
    fn is_word_char(&self) -> bool {
        #[cfg(feature = "compat-push-unicode-word-boundaries")]
        if !self.is_ascii() {
            static WORD_CHAR: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
                regex::Regex::new(&format!("^[{WORD_CHARS}]$"))
                    .expect("regex construction should succeed")
            });

            return WORD_CHAR.is_match(self.encode_utf8(&mut [0; 4]));
        }

        self.is_ascii_alphanumeric() || *self == '_'
    }
}

const REGEX_CACHE_SHARDS: usize = 16;
const REGEX_CACHE_SHARD_CAPACITY: usize = 256;
const REGEX_CACHE_MAX_PATTERN_LEN: usize = 4096;

#[derive(Clone)]
struct CachedWordRegex {
    regex: Option<Regex>,
    #[cfg(test)]
    compile_id: u64,
}

static WORD_REGEX_CACHE: LazyLock<[Mutex<IndexMap<String, CachedWordRegex>>; REGEX_CACHE_SHARDS]> =
    LazyLock::new(|| {
        std::array::from_fn(|_| Mutex::new(IndexMap::with_capacity(REGEX_CACHE_SHARD_CAPACITY)))
    });

#[cfg(test)]
static NEXT_REGEX_COMPILE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn regex_shard_index(pattern: &str) -> usize {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for &byte in pattern.as_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    (hash as usize) & (REGEX_CACHE_SHARDS - 1)
}

fn build_word_regex_pattern(pattern: &str) -> String {
    // The match starts and ends at a word boundary. A non-word character there is a
    // boundary itself, and so is a `*`, which can stretch to the start or end of the line.
    // `\b` uses `\w` instead of `WORD_CHARS`, and lookarounds are not supported.
    let non_word = format!("[^{WORD_CHARS}]");
    let non_word_char = format!(r"[^\n{WORD_CHARS}]");
    if pattern == "?" {
        return format!("(?:^|{non_word}).(?:{non_word}|$)|{non_word_char}");
    }

    let (start, pattern) = if pattern.trim_start_matches('?').starts_with('*') {
        (String::new(), pattern)
    } else if let Some(rest) = pattern.strip_prefix('?') {
        (format!("(?:(?:^|{non_word}).|{non_word_char})"), rest)
    } else if pattern.chars().next().is_some_and(|c| c.is_word_char()) {
        (format!("(?:^|{non_word})"), pattern)
    } else {
        (String::new(), pattern)
    };
    let (end, pattern) = if pattern.trim_end_matches('?').ends_with('*') {
        (String::new(), pattern)
    } else if let Some(rest) = pattern.strip_suffix('?') {
        (format!("(?:.(?:{non_word}|$)|{non_word_char})"), rest)
    } else if pattern
        .chars()
        .next_back()
        .is_some_and(|c| c.is_word_char())
    {
        (format!("(?:{non_word}|$)"), pattern)
    } else {
        (String::new(), pattern)
    };

    let mut regex = start;
    let mut remaining = pattern;
    while !remaining.is_empty() {
        let is_wildcard = remaining.starts_with(['?', '*']);
        let chunk_end = remaining
            .find(|c| matches!(c, '?' | '*') != is_wildcard)
            .unwrap_or(remaining.len());
        let (chunk, rest) = remaining.split_at(chunk_end);
        if is_wildcard {
            regex.push_str(&chunk.wildcards_to_regex());
        } else {
            regex.push_str(&regex::escape(chunk));
        }
        remaining = rest;
    }
    regex.push_str(&end);
    regex
}

fn compile_word_regex_entry(pattern: &str) -> CachedWordRegex {
    let regex_pattern = build_word_regex_pattern(pattern);
    CachedWordRegex {
        regex: Regex::new(&regex_pattern).ok(),
        #[cfg(test)]
        compile_id: NEXT_REGEX_COMPILE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
    }
}

fn cached_word_regex_entry(pattern: &str) -> CachedWordRegex {
    if pattern.len() > REGEX_CACHE_MAX_PATTERN_LEN {
        return CachedWordRegex {
            regex: None,
            #[cfg(test)]
            compile_id: 0,
        };
    }

    let shard = &WORD_REGEX_CACHE[regex_shard_index(pattern)];
    {
        let mut cache = shard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((idx, _, entry)) = cache.get_full(pattern) {
            let entry = entry.clone();
            let last = cache.len() - 1;
            if idx != last {
                cache.move_index(idx, last);
            }
            return entry;
        }
    }

    let compiled = compile_word_regex_entry(pattern);
    let mut cache = shard
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((idx, _, entry)) = cache.get_full(pattern) {
        let entry = entry.clone();
        let last = cache.len() - 1;
        if idx != last {
            cache.move_index(idx, last);
        }
        return entry;
    }
    if cache.len() >= REGEX_CACHE_SHARD_CAPACITY {
        cache.shift_remove_index(0);
    }
    cache.insert(pattern.to_owned(), compiled.clone());
    compiled
}

fn word_regex(pattern: &str) -> Option<Regex> {
    cached_word_regex_entry(pattern).regex
}

fn to_lowercase_cow(s: &str) -> Cow<'_, str> {
    if s.is_ascii() {
        if s.bytes().any(|b| b.is_ascii_uppercase()) {
            Cow::Owned(s.to_ascii_lowercase())
        } else {
            Cow::Borrowed(s)
        }
    } else {
        Cow::Owned(s.to_lowercase())
    }
}

/// Additional functions for string matching.
trait StrExt {
    /// Get the length of the char at `index`. The byte index must correspond to
    /// the start of a char boundary.
    fn char_len(&self, index: usize) -> usize;

    /// Get the char at `index`. The byte index must correspond to the start of
    /// a char boundary.
    fn char_at(&self, index: usize) -> char;

    /// Get the index of the char that is before the char at `index`. The byte
    /// index must correspond to a char boundary.
    ///
    /// Returns `None` if there's no previous char. Otherwise, returns the char.
    fn find_prev_char(&self, index: usize) -> Option<char>;

    /// Matches this string against `pattern`.
    ///
    /// The pattern can be a glob with wildcards `*` and `?`.
    ///
    /// The match is case insensitive.
    ///
    /// If `match_words` is `true`, checks that the pattern is separated from
    /// other words.
    fn matches_pattern(&self, pattern: &str, match_words: bool) -> bool;

    /// Matches this string against `pattern`, with word boundaries.
    ///
    /// The pattern can be a glob with wildcards `*` and `?`.
    ///
    /// A boundary is the start or end of the value or a non-word character.
    /// `WORD_CHARS` defines the character class for the selected build.
    ///
    /// The match is case sensitive.
    fn matches_word(&self, pattern: &str) -> bool;

    /// Translate the wildcards in `self` to a regex syntax.
    ///
    /// `self` must only contain wildcards.
    fn wildcards_to_regex(&self) -> String;
}

impl StrExt for str {
    fn char_len(&self, index: usize) -> usize {
        let mut len = 1;
        while !self.is_char_boundary(index + len) {
            len += 1;
        }
        len
    }

    fn char_at(&self, index: usize) -> char {
        let end = index + self.char_len(index);
        let char_str = &self[index..end];
        char::from_str(char_str)
            .unwrap_or_else(|_| panic!("Could not convert str '{char_str}' to char"))
    }

    fn find_prev_char(&self, index: usize) -> Option<char> {
        if index == 0 {
            return None;
        }

        let mut pos = index - 1;
        while !self.is_char_boundary(pos) {
            pos -= 1;
        }
        Some(self.char_at(pos))
    }

    fn matches_pattern(&self, pattern: &str, match_words: bool) -> bool {
        if !match_words && self.is_ascii() && pattern.is_ascii() && !pattern.contains(['?', '*']) {
            return self.eq_ignore_ascii_case(pattern);
        }

        let value = to_lowercase_cow(self);
        let pattern = to_lowercase_cow(pattern);

        if match_words {
            value.matches_word(&pattern)
        } else {
            WildMatch::new(&pattern).matches(&value)
        }
    }

    fn matches_word(&self, pattern: &str) -> bool {
        if self == pattern {
            return true;
        }
        if pattern.is_empty() {
            return false;
        }

        let has_wildcards = pattern.contains(['?', '*']);

        if has_wildcards {
            word_regex(pattern).is_some_and(|re| re.is_match(self.as_bytes()))
        } else {
            match self.find(pattern) {
                Some(start) => {
                    let end = start + pattern.len();

                    // Look if the match has word boundaries.
                    let word_boundary_start = !self.char_at(start).is_word_char()
                        || !self.find_prev_char(start).is_some_and(|c| c.is_word_char());

                    if word_boundary_start {
                        let word_boundary_end = end == self.len()
                            || !self.find_prev_char(end).unwrap().is_word_char()
                            || !self.char_at(end).is_word_char();

                        if word_boundary_end {
                            return true;
                        }
                    }

                    // Find next word.
                    let non_word_str = &self[start..];
                    let non_word = match non_word_str.find(|c: char| !c.is_word_char()) {
                        Some(pos) => pos,
                        None => return false,
                    };

                    let word_str = &non_word_str[non_word..];
                    let word = match word_str.find(|c: char| c.is_word_char()) {
                        Some(pos) => pos,
                        None => return false,
                    };

                    word_str[word..].matches_word(pattern)
                }
                None => false,
            }
        }
    }

    fn wildcards_to_regex(&self) -> String {
        // Simplify pattern to avoid performance issues:
        // - The glob `?**?**?` is equivalent to the glob `???*`
        // - The glob `???*` is equivalent to the regex `.{3,}`
        let question_marks = self.matches('?').count();

        if self.contains('*') {
            format!(".{{{question_marks},}}")
        } else {
            format!(".{{{question_marks}}}")
        }
    }
}

#[cfg(not(target_family = "wasm"))]
type HasThreadSubscriptionFuture<'a> = Pin<Box<dyn Future<Output = bool> + Send + 'a>>;

#[cfg(target_family = "wasm")]
type HasThreadSubscriptionFuture<'a> = Pin<Box<dyn Future<Output = bool> + 'a>>;

#[cfg(not(target_family = "wasm"))]
type HasThreadSubscriptionFn =
    dyn for<'a> Fn(&'a EventId) -> HasThreadSubscriptionFuture<'a> + Send + Sync;

#[cfg(test)]
mod word_matching_tests {
    use super::StrExt;

    #[test]
    fn words_match() {
        assert!("foo bar".matches_word("foo"));
        assert!(!"Foo bar".matches_word("foo"));
        assert!(!"foobar".matches_word("foo"));
        assert!("foobar foo".matches_word("foo"));
        assert!(!"foobar foobar".matches_word("foo"));
        assert!(!"foobar bar".matches_word("bar bar"));
        assert!("foobar bar bar".matches_word("bar bar"));
        assert!(!"foobar bar barfoo".matches_word("bar bar"));
        assert!("conduit ⚡️".matches_word("conduit ⚡️"));
        assert!("conduit ⚡️".matches_word("conduit"));
        assert!("conduit ⚡️".matches_word("⚡️"));
        assert!("conduit⚡️".matches_word("conduit"));
        assert!("conduit⚡️".matches_word("⚡️"));
        assert!("⚡️conduit".matches_word("conduit"));
        assert!("⚡️conduit".matches_word("⚡️"));
        assert!("Ruma Dev👩‍💻".matches_word("Dev"));
        assert!("Ruma Dev👩‍💻".matches_word("👩‍💻"));
        assert!("Ruma Dev👩‍💻".matches_word("Dev👩‍💻"));

        // Regex syntax is escaped
        assert!(!"matrix".matches_word(r"\w*"));
        assert!(r"\w".matches_word(r"\w*"));
        assert!(!"matrix".matches_word("[a-z]*"));
        assert!("[a-z] and [0-9]".matches_word("[a-z]*"));
        assert!(!"m".matches_word("[[:alpha:]]?"));
        assert!("[[:alpha:]]!".matches_word("[[:alpha:]]?"));

        // From the spec: <https://spec.matrix.org/v1.19/client-server-api/#conditions-1>
        assert!("An example event.".matches_word("ex*ple"));
        assert!("exple".matches_word("ex*ple"));
        assert!("An exciting triple-whammy".matches_word("ex*ple"));
    }

    #[test]
    #[cfg(feature = "compat-push-unicode-word-boundaries")]
    fn unicode_words_match() {
        assert!(!"ǝlqɐʇ".matches_word("lq"));
        assert!(!"ǝlqɐʇ".matches_word("l*q"));
        assert!(!"passé".matches_word("pass"));
        assert!(!"cafe\u{301}".matches_word("cafe"));
        assert!("Ruma Dev👩‍💻".matches_word("Dev"));
        assert!("conduit⚡️".matches_word("conduit"));
        assert!("⚡️conduit".matches_word("conduit"));
        assert!("👍🏻conduit".matches_word("conduit"));
        assert!("❤️you".matches_word("❤️"));
        assert!("foo.bar".matches_word("foo"));
        assert!("สวัสดีครับ".matches_word("ครับ"));
        assert!("私は東京に住む".matches_word("東京"));
        assert!("Linuxを使う".matches_word("Linux"));
        assert!("서울에".matches_word("서울"));
        assert!(!"ǝlq".matches_word("?q"));
        assert!("-lq".matches_word("?q"));
        assert!(!"lqɐ".matches_word("l?"));
        assert!(!"éa".matches_word("?"));
        assert!("é".matches_word("?"));
        assert!("passé crème".matches_word("pass? cr?me"));
        assert!(!"passés".matches_word("pass?"));
        assert!("Ελληνικά".matches_word("Ελλ*κά"));
        assert!(!"Ελληνικά".matches_word("Ελλ?"));
        assert!("私は東京に住む".matches_word("東?"));
        assert!(!"ǝlqɐʇx".matches_word("ǝ*ɐ?"));
    }

    #[test]
    fn consecutive_wildcards_keep_their_minimum_length() {
        assert!("axxb".matches_word("a?**?b"));
        assert!(!"axb".matches_word("a?**?b"));
        assert!("mid-word!".matches_word("*word?"));
        assert_eq!(
            "passé".matches_word("pass"),
            !cfg!(feature = "compat-push-unicode-word-boundaries")
        );
        assert_eq!(
            "passé".matches_word("p*s"),
            !cfg!(feature = "compat-push-unicode-word-boundaries")
        );
    }

    #[test]
    fn compiled_word_regex_cache_reuses_entries_and_evicts_lru_within_shard_bounds() {
        use super::{
            REGEX_CACHE_SHARD_CAPACITY, WORD_REGEX_CACHE, cached_word_regex_entry,
            regex_shard_index,
        };

        let hot_pattern = "cache_reuse_hot_ex*ple_?9";
        let first = cached_word_regex_entry(hot_pattern);
        let second = cached_word_regex_entry(hot_pattern);
        assert_eq!(
            first.compile_id, second.compile_id,
            "identical wildcard pattern must reuse cached compiled Regex"
        );
        assert!(
            first
                .regex
                .as_ref()
                .unwrap()
                .is_match(b"prefix cache_reuse_hot_example_a9 suffix")
        );
        assert!(
            !first
                .regex
                .as_ref()
                .unwrap()
                .is_match(b"prefix cache_reuse_hot_example_a9x suffix")
        );

        // Case-insensitive `matches_pattern` normalizes uppercase patterns to the same cache key.
        assert!(
            "prefix cache_reuse_hot_example_z9!".matches_pattern("CACHE_REUSE_HOT_EX*PLE_?9", true)
        );
        let after_uppercase = cached_word_regex_entry(hot_pattern);
        assert_eq!(first.compile_id, after_uppercase.compile_id);

        // Fill a single shard past capacity while refreshing `pinned` so LRU keeps `pinned`
        // and evicts `cold_oldest` without exceeding `REGEX_CACHE_SHARD_CAPACITY`.
        let target_shard = regex_shard_index("lru_probe_seed*");
        let mut same_shard_patterns = Vec::with_capacity(REGEX_CACHE_SHARD_CAPACITY + 4);
        let mut idx = 0usize;
        while same_shard_patterns.len() < REGEX_CACHE_SHARD_CAPACITY + 2 {
            let candidate = format!("lru_shard_probe_{idx}_*");
            if regex_shard_index(&candidate) == target_shard {
                same_shard_patterns.push(candidate);
            }
            idx += 1;
        }

        let cold_oldest = &same_shard_patterns[0];
        let pinned = &same_shard_patterns[1];
        let cold_initial_id = cached_word_regex_entry(cold_oldest).compile_id;
        let pinned_initial_id = cached_word_regex_entry(pinned).compile_id;

        for filler in &same_shard_patterns[2..REGEX_CACHE_SHARD_CAPACITY] {
            cached_word_regex_entry(filler);
        }
        // Touch `pinned` so it becomes MRU before inserting overflow entries.
        assert_eq!(
            cached_word_regex_entry(pinned).compile_id,
            pinned_initial_id
        );

        for overflow in &same_shard_patterns[REGEX_CACHE_SHARD_CAPACITY..] {
            cached_word_regex_entry(overflow);
        }

        let shard_len = WORD_REGEX_CACHE[target_shard].lock().unwrap().len();
        assert!(
            shard_len <= REGEX_CACHE_SHARD_CAPACITY,
            "shard grew past capacity: {shard_len}"
        );
        assert_eq!(
            cached_word_regex_entry(pinned).compile_id,
            pinned_initial_id,
            "MRU entry should remain cached across shard eviction"
        );
        let cold_recompiled_id = cached_word_regex_entry(cold_oldest).compile_id;
        assert!(
            cold_recompiled_id > cold_initial_id,
            "evicted LRU entry should recompile cleanly on next lookup"
        );
    }

    #[tokio::test]
    async fn ruleset_flattened_evaluation_matches_raw_and_pattern_fast_paths() {
        use serde_json::json;

        use crate::push::{Action, FlattenedJson, PushConditionRoomCtx, Ruleset};
        use crate::serde::RawJson;
        use crate::{RoomId, UserId};

        // Non-word glob and exact ASCII/Unicode case-insensitive accuracy.
        assert!("m.room.message".matches_pattern("m.room.message", false));
        assert!("M.ROOM.MESSAGE".matches_pattern("m.room.message", false));
        assert!(!"m.room.encrypted".matches_pattern("m.room.message", false));
        assert!("Lunch plans".matches_pattern("lunc?*", false));
        assert!(!"lunc".matches_pattern("lunc?*", false));
        assert!(
            "straße".matches_pattern("STRASSE", false)
                == "straße".to_lowercase().eq(&"STRASSE".to_lowercase())
        );

        let recipient = UserId::parse("@alice:example.org").unwrap();
        let ruleset = Ruleset::server_default(&recipient);
        let ctx = PushConditionRoomCtx::new(
            RoomId::parse("!room:example.org").unwrap(),
            2,
            recipient.clone(),
            "Alice Wonderland".into(),
        );

        let mention_raw = RawJson::<serde_json::Value>::from_value(&json!({
            "type": "m.room.message",
            "sender": "@bob:example.org",
            "content": {
                "msgtype": "m.text",
                "body": "ping alice right now"
            }
        }))
        .unwrap();
        let mention_flat = FlattenedJson::from_raw(&mention_raw);
        let raw_actions = ruleset.get_actions(&mention_raw, &ctx).await;
        let flat_actions = ruleset.get_actions_flattened(&mention_flat, &ctx).await;
        assert_eq!(
            serde_json::to_value(raw_actions).unwrap(),
            serde_json::to_value(flat_actions).unwrap()
        );
        assert!(
            flat_actions
                .iter()
                .any(|action| matches!(action, Action::Notify))
        );

        let own_raw = RawJson::<serde_json::Value>::from_value(&json!({
            "type": "m.room.message",
            "sender": "@alice:example.org",
            "content": {
                "msgtype": "m.text",
                "body": "alice talking to herself"
            }
        }))
        .unwrap();
        let own_flat = FlattenedJson::from_raw(&own_raw);
        assert!(
            ruleset
                .get_actions_flattened(&own_flat, &ctx)
                .await
                .is_empty()
        );
    }
}

#[cfg(test)]
mod serde_tests {
    use serde_json::{
        Value as JsonValue, from_value as from_json_value, json, to_value as to_json_value,
    };

    use super::{EventMatchConditionData, PushCondition};

    #[test]
    fn known_push_condition_roundtrips() {
        let condition = PushCondition::EventMatch(EventMatchConditionData::new(
            "type".into(),
            "m.room.message".into(),
        ));
        let json = json!({
            "kind": "event_match",
            "key": "type",
            "pattern": "m.room.message",
        });

        assert_eq!(to_json_value(&condition).unwrap(), json);
        assert_eq!(
            from_json_value::<PushCondition>(json).unwrap().kind(),
            "event_match"
        );
    }

    #[test]
    fn custom_push_condition_roundtrips() {
        let json = json!({
            "kind": "dev.palpo.custom",
            "field": "value",
        });

        let condition = from_json_value::<PushCondition>(json.clone()).unwrap();

        assert_eq!(condition.kind(), "dev.palpo.custom");
        assert_eq!(
            condition.data().get("field"),
            Some(&JsonValue::String("value".to_owned()))
        );
        assert_eq!(to_json_value(condition).unwrap(), json);
    }
}

#[cfg(target_family = "wasm")]
type HasThreadSubscriptionFn = dyn for<'a> Fn(&'a EventId) -> HasThreadSubscriptionFuture<'a>;

// #[cfg(test)]
// mod tests {
//     use std::collections::BTreeMap;

//     use assert_matches2::assert_matches;
//     use serde_json::{from_value as from_json_value, json, to_value as
// to_json_value, Value as JsonValue};

//     use super::{
//         FlattenedJson, PushCondition, PushConditionPowerLevelsCtx,
// PushConditionRoomCtx, RoomMemberCountIs, StrExt,     };
//     use crate::{owned_room_id, owned_user_id,
// power_levels::NotificationPowerLevels, serde::RawJson, OwnedUserId};

//     #[test]
//     fn serialize_event_match_condition() {
//         let json_data = json!({
//             "key": "content.msgtype",
//             "kind": "event_match",
//             "pattern": "m.notice"
//         });
//         assert_eq!(
//             to_json_value(PushCondition::EventMatch {
//                 key: "content.msgtype".into(),
//                 pattern: "m.notice".into(),
//             })
//             .unwrap(),
//             json_data
//         );
//     }

//     #[test]
//  #[allow(deprecated)]
//     fn serialize_contains_display_name_condition() {
//         assert_eq!(
//             to_json_value(PushCondition::ContainsDisplayName).unwrap(),
//             json!({ "kind": "contains_display_name" })
//         );
//     }

//     #[test]
//     fn serialize_room_member_count_condition() {
//         let json_data = json!({
//             "is": "2",
//             "kind": "room_member_count"
//         });
//         assert_eq!(
//             to_json_value(PushCondition::RoomMemberCount {
//                 is: RoomMemberCountIs::from(2)
//             })
//             .unwrap(),
//             json_data
//         );
//     }

//     #[test]
//     fn serialize_sender_notification_permission_condition() {
//         let json_data = json!({
//             "key": "room",
//             "kind": "sender_notification_permission"
//         });
//         assert_eq!(
//             json_data,
//             to_json_value(PushCondition::SenderNotificationPermission { key:
// "room".into() }).unwrap()         );
//     }

//     #[test]
//     fn deserialize_event_match_condition() {
//         let json_data = json!({
//             "key": "content.msgtype",
//             "kind": "event_match",
//             "pattern": "m.notice"
//         });
//         assert_matches!(
//             from_json_value::<PushCondition>(json_data).unwrap(),
//             PushCondition::EventMatch { key, pattern }
//         );
//         assert_eq!(key, "content.msgtype");
//         assert_eq!(pattern, "m.notice");
//     }

//     #[test]
//     fn deserialize_contains_display_name_condition() {
//         assert_matches!(
//             from_json_value::<PushCondition>(json!({ "kind":
// "contains_display_name" })).unwrap(),
// PushCondition::ContainsDisplayName         );
//     }

//     #[test]
//     fn deserialize_room_member_count_condition() {
//         let json_data = json!({
//             "is": "2",
//             "kind": "room_member_count"
//         });
//         assert_matches!(
//             from_json_value::<PushCondition>(json_data).unwrap(),
//             PushCondition::RoomMemberCount { is }
//         );
//         assert_eq!(is, RoomMemberCountIs::from(2));
//     }

//     #[test]
//     fn deserialize_sender_notification_permission_condition() {
//         let json_data = json!({
//             "key": "room",
//             "kind": "sender_notification_permission"
//         });
//         assert_matches!(
//             from_json_value::<PushCondition>(json_data).unwrap(),
//             PushCondition::SenderNotificationPermission { key }
//         );
//         assert_eq!(key, "room");
//     }

//     #[test]
//     fn words_match() {
//         assert!("foo bar".matches_word("foo"));
//         assert!(!"Foo bar".matches_word("foo"));
//         assert!(!"foobar".matches_word("foo"));
//         assert!("foobar foo".matches_word("foo"));
//         assert!(!"foobar foobar".matches_word("foo"));
//         assert!(!"foobar bar".matches_word("bar bar"));
//         assert!("foobar bar bar".matches_word("bar bar"));
//         assert!(!"foobar bar barfoo".matches_word("bar bar"));
//         assert!("palpo ⚡️".matches_word("palpo ⚡️"));
//         assert!("palpo ⚡️".matches_word("palpo"));
//         assert!("palpo ⚡️".matches_word("⚡️"));
//         assert!("palpo⚡️".matches_word("palpo"));
//         assert!("palpo⚡️".matches_word("⚡️"));
//         assert!("⚡️palpo".matches_word("palpo"));
//         assert!("⚡️palpo".matches_word("⚡️"));
//         assert!("Palpo Dev👩‍💻".matches_word("Dev"));
//         assert!("Palpo Dev👩‍💻".matches_word("👩‍💻"));
//         assert!("Palpo Dev👩‍💻".matches_word("Dev👩‍💻"));

//         // Regex syntax is escaped
//         assert!(!"matrix".matches_word(r"\w*"));
//         assert!(r"\w".matches_word(r"\w*"));
//         assert!(!"matrix".matches_word("[a-z]*"));
//         assert!("[a-z] and [0-9]".matches_word("[a-z]*"));
//         assert!(!"m".matches_word("[[:alpha:]]?"));
//         assert!("[[:alpha:]]!".matches_word("[[:alpha:]]?"));

//          From the spec: <https://spec.matrix.org/v1.17/client-server-api/#conditions-1>
//         assert!("An example event.".matches_word("ex*ple"));
//         assert!("exple".matches_word("ex*ple"));
//         assert!("An exciting triple-whammy".matches_word("ex*ple"));
//     }

//     #[test]
//     fn patterns_match() {
//         // Word matching without glob
//         assert!("foo bar".matches_pattern("foo", true));
//         assert!("Foo bar".matches_pattern("foo", true));
//         assert!(!"foobar".matches_pattern("foo", true));
//         assert!("".matches_pattern("", true));
//         assert!(!"foo".matches_pattern("", true));
//         assert!("foo bar".matches_pattern("foo bar", true));
//         assert!(" foo bar ".matches_pattern("foo bar", true));
//         assert!("baz foo bar baz".matches_pattern("foo bar", true));
//         assert!("foo baré".matches_pattern("foo bar", true));
//         assert!(!"bar foo".matches_pattern("foo bar", true));
//         assert!("foo bar".matches_pattern("foo ", true));
//         assert!("foo ".matches_pattern("foo ", true));
//         assert!("foo  ".matches_pattern("foo ", true));
//         assert!(" foo  ".matches_pattern("foo ", true));

//         // Word matching with glob
//         assert!("foo bar".matches_pattern("foo*", true));
//         assert!("foo bar".matches_pattern("foo b?r", true));
//         assert!(" foo bar ".matches_pattern("foo b?r", true));
//         assert!("baz foo bar baz".matches_pattern("foo b?r", true));
//         assert!("foo baré".matches_pattern("foo b?r", true));
//         assert!(!"bar foo".matches_pattern("foo b?r", true));
//         assert!("foo bar".matches_pattern("f*o ", true));
//         assert!("foo ".matches_pattern("f*o ", true));
//         assert!("foo  ".matches_pattern("f*o ", true));
//         assert!(" foo  ".matches_pattern("f*o ", true));

//         // Glob matching
//         assert!(!"foo bar".matches_pattern("foo", false));
//         assert!("foo".matches_pattern("foo", false));
//         assert!("foo".matches_pattern("foo*", false));
//         assert!("foobar".matches_pattern("foo*", false));
//         assert!("foo bar".matches_pattern("foo*", false));
//         assert!(!"foo".matches_pattern("foo?", false));
//         assert!("fooo".matches_pattern("foo?", false));
//         assert!("FOO".matches_pattern("foo", false));
//         assert!("".matches_pattern("", false));
//         assert!("".matches_pattern("*", false));
//         assert!(!"foo".matches_pattern("", false));

//         // From the spec: <https://spec.matrix.org/v1.17/client-server-api/#conditions-1>
//         assert!("Lunch plans".matches_pattern("lunc?*", false));
//         assert!("LUNCH".matches_pattern("lunc?*", false));
//         assert!(!" lunch".matches_pattern("lunc?*", false));
//         assert!(!"lunc".matches_pattern("lunc?*", false));
//     }

//     fn sender() -> OwnedUserId {
//         owned_user_id!("@worthy_whale:server.name")
//     }

//     fn push_context() -> PushConditionRoomCtx {
//         let mut users = BTreeMap::new();
//         users.insert(sender(), 25);

//         let power_levels = PushConditionPowerLevelsCtx {
//             users,
//             users_default: 50,
//             notifications: NotificationPowerLevels { room: 50 },
//         };

//         PushConditionRoomCtx {
//             room_id: owned_room_id!("!room:server.name"),
//             member_count: u3,
//             user_id: owned_user_id!("@gorilla:server.name"),
//             user_display_name: "Groovy Gorilla".into(),
//             power_levels: Some(power_levels),

//             supported_features: Default::default(),
//         }
//     }

//     fn first_flattened_event() -> FlattenedJson {
//         let raw = serde_json::from_str::<RawJson<JsonValue>>(
//             r#"{
//                 "sender": "@worthy_whale:server.name",
//                 "content": {
//                     "msgtype": "m.text",
//                     "body": "@room Give a warm welcome to Groovy Gorilla"
//                 }
//             }"#,
//         )
//         .unwrap();

//         FlattenedJson::from_raw(&raw)
//     }

//     fn second_flattened_event() -> FlattenedJson {
//         let raw = serde_json::from_str::<RawJson<JsonValue>>(
//             r#"{
//                 "sender": "@party_bot:server.name",
//                 "content": {
//                     "msgtype": "m.notice",
//                     "body": "Everybody come to party!"
//                 }
//             }"#,
//         )
//         .unwrap();

//         FlattenedJson::from_raw(&raw)
//     }

//     #[test]
//     fn event_match_applies() {
//         let context = push_context();
//         let first_event = first_flattened_event();
//         let second_event = second_flattened_event();

//         let correct_room = PushCondition::EventMatch {
//             key: "room_id".into(),
//             pattern: "!room:server.name".into(),
//         };
//         let incorrect_room = PushCondition::EventMatch {
//             key: "room_id".into(),
//             pattern: "!incorrect:server.name".into(),
//         };

//         assert!(correct_room.applies(&first_event, &context));
//         assert!(!incorrect_room.applies(&first_event, &context));

//         let keyword = PushCondition::EventMatch {
//             key: "content.body".into(),
//             pattern: "come".into(),
//         };

//         assert!(!keyword.applies(&first_event, &context));
//         assert!(keyword.applies(&second_event, &context));

//         let msgtype = PushCondition::EventMatch {
//             key: "content.msgtype".into(),
//             pattern: "m.notice".into(),
//         };

//         assert!(!msgtype.applies(&first_event, &context));
//         assert!(msgtype.applies(&second_event, &context));
//     }

//     #[test]
//     fn room_member_count_is_applies() {
//         let context = push_context();
//         let event = first_flattened_event();

//         let member_count_eq = PushCondition::RoomMemberCount {
//             is: RoomMemberCountIs::from(u3),
//         };
//         let member_count_gt = PushCondition::RoomMemberCount {
//             is: RoomMemberCountIs::from(u2..),
//         };
//         let member_count_lt = PushCondition::RoomMemberCount {
//             is: RoomMemberCountIs::from(..u3),
//         };

//         assert!(member_count_eq.applies(&event, &context));
//         assert!(member_count_gt.applies(&event, &context));
//         assert!(!member_count_lt.applies(&event, &context));
//     }

//     #[test]
//     fn contains_display_name_applies() {
//         let context = push_context();
//         let first_event = first_flattened_event();
//         let second_event = second_flattened_event();

//         let contains_display_name = PushCondition::ContainsDisplayName;

//         assert!(contains_display_name.applies(&first_event, &context));
//         assert!(!contains_display_name.applies(&second_event, &context));
//     }

//     #[test]
//     fn sender_notification_permission_applies() {
//         let context = push_context();
//         let first_event = first_flattened_event();
//         let second_event = second_flattened_event();

//         let sender_notification_permission =
// PushCondition::SenderNotificationPermission { key: "room".into() };

//         assert!(!sender_notification_permission.applies(&first_event,
// &context));         assert!(sender_notification_permission.applies(&
// second_event, &context));     }

//     #[cfg(feature = "unstable-msc3932")]
//     #[test]
//     fn room_version_supports_applies() {
//         let context_not_matching = push_context();

//         let context_matching = PushConditionRoomCtx {
//             room_id: owned_room_id!("!room:server.name"),
//             member_count: u3,
//             user_id: owned_user_id!("@gorilla:server.name"),
//             user_display_name: "Groovy Gorilla".into(),
//             power_levels: context_not_matching.power_levels.clone(),
//             supported_features:
// vec![super::RoomVersionFeature::ExtensibleEvents],         };

//         let simple_event_raw = serde_json::from_str::<RawJson<JsonValue>>(
//             r#"{
//                 "sender": "@worthy_whale:server.name",
//                 "content": {
//                     "msgtype": "org.matrix.msc3932.extensible_events",
//                     "body": "@room Give a warm welcome to Groovy Gorilla"
//                 }
//             }"#,
//         )
//         .unwrap();
//         let simple_event = FlattenedJson::from_raw(&simple_event_raw);

//         let room_version_condition = PushCondition::RoomVersionSupports {
//             feature: super::RoomVersionFeature::ExtensibleEvents,
//         };

//         assert!(room_version_condition.applies(&simple_event,
// &context_matching));         assert!(!room_version_condition.applies(&
// simple_event, &context_not_matching));     }

//     #[test]
//     fn event_property_is_applies() {
//         use crate::push::condition::ScalarJsonValue;

//         let context = push_context();
//         let event_raw = serde_json::from_str::<RawJson<JsonValue>>(
//             r#"{
//                 "sender": "@worthy_whale:server.name",
//                 "content": {
//                     "msgtype": "m.text",
//                     "body": "Boom!",
//                     "org.fake.boolean": false,
//                     "org.fake.number": 13,
//                     "org.fake.null": null
//                 }
//             }"#,
//         )
//         .unwrap();
//         let event = FlattenedJson::from_raw(&event_raw);

//         let string_match = PushCondition::EventPropertyIs {
//             key: "content.body".to_owned(),
//             value: "Boom!".into(),
//         };
//         assert!(string_match.applies(&event, &context));

//         let string_no_match = PushCondition::EventPropertyIs {
//             key: "content.body".to_owned(),
//             value: "Boom".into(),
//         };
//         assert!(!string_no_match.applies(&event, &context));

//         let wrong_type = PushCondition::EventPropertyIs {
//             key: "content.body".to_owned(),
//             value: false.into(),
//         };
//         assert!(!wrong_type.applies(&event, &context));

//         let bool_match = PushCondition::EventPropertyIs {
//             key: r"content.org\.fake\.boolean".to_owned(),
//             value: false.into(),
//         };
//         assert!(bool_match.applies(&event, &context));

//         let bool_no_match = PushCondition::EventPropertyIs {
//             key: r"content.org\.fake\.boolean".to_owned(),
//             value: true.into(),
//         };
//         assert!(!bool_no_match.applies(&event, &context));

//         let int_match = PushCondition::EventPropertyIs {
//             key: r"content.org\.fake\.number".to_owned(),
//             value: 13.into(),
//         };
//         assert!(int_match.applies(&event, &context));

//         let int_no_match = PushCondition::EventPropertyIs {
//             key: r"content.org\.fake\.number".to_owned(),
//             value: 130.into(),
//         };
//         assert!(!int_no_match.applies(&event, &context));

//         let null_match = PushCondition::EventPropertyIs {
//             key: r"content.org\.fake\.null".to_owned(),
//             value: ScalarJsonValue::Null,
//         };
//         assert!(null_match.applies(&event, &context));
//     }

//     #[test]
//     fn event_property_contains_applies() {
//         use crate::push::condition::ScalarJsonValue;

//         let context = push_context();
//         let event_raw = serde_json::from_str::<RawJson<JsonValue>>(
//             r#"{
//                 "sender": "@worthy_whale:server.name",
//                 "content": {
//                     "org.fake.array": ["Boom!", false, 13, null]
//                 }
//             }"#,
//         )
//         .unwrap();
//         let event = FlattenedJson::from_raw(&event_raw);

//         let wrong_key = PushCondition::EventPropertyContains {
//             key: "send".to_owned(),
//             value: false.into(),
//         };
//         assert!(!wrong_key.applies(&event, &context));

//         let string_match = PushCondition::EventPropertyContains {
//             key: r"content.org\.fake\.array".to_owned(),
//             value: "Boom!".into(),
//         };
//         assert!(string_match.applies(&event, &context));

//         let string_no_match = PushCondition::EventPropertyContains {
//             key: r"content.org\.fake\.array".to_owned(),
//             value: "Boom".into(),
//         };
//         assert!(!string_no_match.applies(&event, &context));

//         let bool_match = PushCondition::EventPropertyContains {
//             key: r"content.org\.fake\.array".to_owned(),
//             value: false.into(),
//         };
//         assert!(bool_match.applies(&event, &context));

//         let bool_no_match = PushCondition::EventPropertyContains {
//             key: r"content.org\.fake\.array".to_owned(),
//             value: true.into(),
//         };
//         assert!(!bool_no_match.applies(&event, &context));

//         let int_match = PushCondition::EventPropertyContains {
//             key: r"content.org\.fake\.array".to_owned(),
//             value: 13.into(),
//         };
//         assert!(int_match.applies(&event, &context));

//         let int_no_match = PushCondition::EventPropertyContains {
//             key: r"content.org\.fake\.array".to_owned(),
//             value: 130.into(),
//         };
//         assert!(!int_no_match.applies(&event, &context));

//         let null_match = PushCondition::EventPropertyContains {
//             key: r"content.org\.fake\.array".to_owned(),
//             value: ScalarJsonValue::Null,
//         };
//         assert!(null_match.applies(&event, &context));
//     }
// }
