//! Constructors for [predefined push rules].
//!
//! [predefined push rules]: https://spec.matrix.org/latest/client-server-api/#predefined-rules

use super::PushCondition::*;
use super::{
    Action, ConditionalPushRule, EventMatchConditionData, EventPropertyContainsConditionData,
    EventPropertyIsConditionData, HighlightTweakValue, RoomMemberCountConditionData,
    RoomMemberCountIs, RuleKind, Ruleset, SenderNotificationPermissionConditionData,
    SoundTweakValue, Tweak,
};
use crate::macros::StringEnum;
use crate::{PrivOwnedStr, UserId};

impl Ruleset {
    /// The list of all [predefined push rules].
    ///
    /// # Parameters
    ///
    /// - `user_id`: the user for which to generate the default rules. Some rules depend on the
    ///   user's ID (for instance those to send notifications when they are mentioned).
    ///
    /// [predefined push rules]: https://spec.matrix.org/latest/client-server-api/#predefined-rules
    pub fn server_default(user_id: &UserId) -> Self {
        Self {
            content: Default::default(),
            override_: [
                ConditionalPushRule::master(),
                ConditionalPushRule::suppress_notices(),
                ConditionalPushRule::invite_for_me(user_id),
                ConditionalPushRule::member_event(),
                #[cfg(feature = "unstable-msc4075")]
                ConditionalPushRule::rtc_invite_for_me(user_id),
                #[cfg(feature = "unstable-msc4075")]
                ConditionalPushRule::rtc_invite_for_room(),
                ConditionalPushRule::is_user_mention(user_id),
                // Deprecated fallback kept for legacy mention behavior and compatibility tests.
                #[allow(deprecated)]
                ConditionalPushRule::contains_display_name(),
                ConditionalPushRule::is_room_mention(),
                ConditionalPushRule::tombstone(),
                ConditionalPushRule::reaction(),
                ConditionalPushRule::server_acl(),
                ConditionalPushRule::suppress_edits(),
                #[cfg(feature = "unstable-msc3930")]
                ConditionalPushRule::poll_response(),
            ]
            .into(),
            #[cfg(feature = "unstable-msc4306")]
            postcontent: [
                ConditionalPushRule::unsubscribed_thread(),
                ConditionalPushRule::subscribed_thread(),
            ]
            .into(),
            underride: [
                ConditionalPushRule::call(),
                #[cfg(feature = "unstable-msc4563")]
                ConditionalPushRule::encrypted_direct(),
                #[cfg(not(feature = "unstable-msc4563"))]
                ConditionalPushRule::encrypted_room_one_to_one(),
                #[cfg(feature = "unstable-msc4563")]
                ConditionalPushRule::direct(),
                #[cfg(not(feature = "unstable-msc4563"))]
                ConditionalPushRule::room_one_to_one(),
                ConditionalPushRule::message(),
                ConditionalPushRule::encrypted(),
                #[cfg(feature = "unstable-msc3930")]
                ConditionalPushRule::poll_start_one_to_one(),
                #[cfg(feature = "unstable-msc3930")]
                ConditionalPushRule::poll_start(),
                #[cfg(feature = "unstable-msc3930")]
                ConditionalPushRule::poll_end_one_to_one(),
                #[cfg(feature = "unstable-msc3930")]
                ConditionalPushRule::poll_end(),
            ]
            .into(),
            ..Default::default()
        }
    }

    /// Update this ruleset with the given server-default push rules.
    ///
    /// This will replace the server-default rules in this ruleset (with
    /// `default` set to `true`) with the given ones while keeping the
    /// `enabled` and `actions` fields in the same state.
    ///
    /// The default rules in this ruleset that are not in the new server-default
    /// rules are removed.
    ///
    /// # Parameters
    ///
    /// - `server_default`: the new server-default push rules. This ruleset must not contain
    ///   non-default rules.
    pub fn update_with_server_default(&mut self, mut new_server_default: Ruleset) {
        // Preserve customized actions and enabled flags when switching the MSC4563 build
        // feature in either direction. An existing setting for the active ID takes precedence.
        for (legacy, direct) in [
            (".m.rule.room_one_to_one", ".eu.cyrneko.msc4563.direct"),
            (
                ".m.rule.encrypted_room_one_to_one",
                ".eu.cyrneko.msc4563.encrypted_direct",
            ),
        ] {
            let (from, to) = if new_server_default.underride.contains(direct) {
                (legacy, direct)
            } else {
                (direct, legacy)
            };
            if new_server_default.underride.contains(to)
                && !self.underride.contains(to)
                && self.underride.get(from).is_some_and(|rule| rule.default)
                && let Some(mut rule) = self.underride.shift_take(from)
            {
                rule.rule_id = to.to_owned();
                self.underride.insert(rule);
            }
        }

        // Copy the default rules states from the old rules to the new rules and remove
        // the server-default rules from the old rules.
        macro_rules! copy_rules_state {
            ($new_ruleset:ident, $old_ruleset:ident, @fields $($field_name:ident),+) => {
                $(
                    $new_ruleset.$field_name = $new_ruleset
                        .$field_name
                        .into_iter()
                        .map(|mut new_rule| {
                            if let Some(old_rule) =
                                $old_ruleset.$field_name.swap_take(new_rule.rule_id.as_str())
                            {
                                new_rule.enabled = old_rule.enabled;
                                new_rule.actions = old_rule.actions;
                            }

                            new_rule
                        })
                        .collect();
                )+
            };
        }
        copy_rules_state!(new_server_default, self, @fields override_, content, room, sender, underride);
        #[cfg(feature = "unstable-msc4306")]
        copy_rules_state!(new_server_default, self, @fields postcontent);

        // Remove the remaining server-default rules from the old rules.
        macro_rules! remove_remaining_default_rules {
            ($ruleset:ident, @fields $($field_name:ident),+) => {
                $(
                    $ruleset.$field_name.retain(|rule| !rule.default);
                )+
            };
        }
        remove_remaining_default_rules!(self, @fields override_, content, room, sender, underride);
        #[cfg(feature = "unstable-msc4306")]
        remove_remaining_default_rules!(self, @fields postcontent);

        // `.m.rule.master` comes before all other push rules, while the other
        // server-default push rules come after.
        if let Some(master_rule) = new_server_default
            .override_
            .shift_take(PredefinedOverrideRuleId::Master.as_str())
        {
            let (pos, _) = self.override_.insert_full(master_rule);
            self.override_.move_index(pos, 0);
        }

        // Merge the new server-default rules into the old rules.
        macro_rules! merge_rules {
            ($old_ruleset:ident, $new_ruleset:ident, @fields $($field_name:ident),+) => {
                $(
                    $old_ruleset.$field_name.extend($new_ruleset.$field_name);
                )+
            };
        }
        merge_rules!(self, new_server_default, @fields override_, content, room, sender, underride);
        #[cfg(feature = "unstable-msc4306")]
        merge_rules!(self, new_server_default, @fields postcontent);
    }
}

/// Default override push rules
impl ConditionalPushRule {
    /// Matches all events, this can be enabled to turn off all push
    /// notifications other than those generated by override rules set by
    /// the user.
    pub fn master() -> Self {
        Self {
            actions: vec![],
            default: true,
            enabled: false,
            rule_id: PredefinedOverrideRuleId::Master.to_string(),
            conditions: vec![],
        }
    }

    /// Matches messages with a `msgtype` of `notice`.
    pub fn suppress_notices() -> Self {
        Self {
            actions: vec![],
            default: true,
            enabled: true,
            rule_id: PredefinedOverrideRuleId::SuppressNotices.to_string(),
            conditions: vec![EventMatch(EventMatchConditionData::new(
                "content.msgtype".into(),
                "m.notice".into(),
            ))],
        }
    }

    /// Matches any invites to a new room for this user.
    pub fn invite_for_me(user_id: &UserId) -> Self {
        Self {
            actions: vec![
                Action::Notify,
                Action::SetTweak(Tweak::Sound(SoundTweakValue::Default)),
            ],
            default: true,
            enabled: true,
            rule_id: PredefinedOverrideRuleId::InviteForMe.to_string(),
            conditions: vec![
                EventMatch(EventMatchConditionData::new(
                    "type".into(),
                    "m.room.member".into(),
                )),
                EventMatch(EventMatchConditionData::new(
                    "content.membership".into(),
                    "invite".into(),
                )),
                EventMatch(EventMatchConditionData::new(
                    "state_key".into(),
                    user_id.to_string(),
                )),
            ],
        }
    }

    /// Matches any `m.room.member_event`.
    pub fn member_event() -> Self {
        Self {
            actions: vec![],
            default: true,
            enabled: true,
            rule_id: PredefinedOverrideRuleId::MemberEvent.to_string(),
            conditions: vec![EventMatch(EventMatchConditionData::new(
                "type".into(),
                "m.room.member".into(),
            ))],
        }
    }

    /// Matches a MatrixRTC invite which contains the user’s Matrix ID in the list of `user_ids`
    /// under the `m.mentions` property.
    ///
    /// This rule uses the unstable prefixes defined in [MSC4075].
    ///
    /// [MSC4075]: https://github.com/matrix-org/matrix-spec-proposals/pull/4075
    #[cfg(feature = "unstable-msc4075")]
    pub fn rtc_invite_for_me(user_id: &UserId) -> Self {
        Self {
            rule_id: PredefinedOverrideRuleId::RtcInviteForMe.to_string(),
            default: true,
            enabled: true,
            conditions: vec![
                EventPropertyIs(EventPropertyIsConditionData::new(
                    "type".to_owned(),
                    "org.matrix.msc4075.rtc.notification".into(),
                )),
                EventPropertyIs(EventPropertyIsConditionData::new(
                    "content.notification_type".into(),
                    "ring".into(),
                )),
                EventPropertyContains(EventPropertyContainsConditionData::new(
                    r"content.m\.mentions.user_ids".to_owned(),
                    user_id.as_str().into(),
                )),
            ],
            actions: vec![
                Action::Notify,
                Action::SetTweak(Tweak::Sound("ring".into())),
            ],
        }
    }

    /// Matches a MatrixRTC invite from a sender with the proper power level with the `room`
    /// property of the `m.mentions` property set to `true`.
    ///
    /// This rule uses the unstable prefixes defined in [MSC4075].
    ///
    /// [MSC4075]: https://github.com/matrix-org/matrix-spec-proposals/pull/4075
    #[cfg(feature = "unstable-msc4075")]
    pub fn rtc_invite_for_room() -> Self {
        Self {
            rule_id: PredefinedOverrideRuleId::RtcInviteForRoom.to_string(),
            default: true,
            enabled: true,
            conditions: vec![
                EventPropertyIs(EventPropertyIsConditionData::new(
                    "type".to_owned(),
                    "org.matrix.msc4075.rtc.notification".into(),
                )),
                EventPropertyIs(EventPropertyIsConditionData::new(
                    "content.notification_type".into(),
                    "ring".into(),
                )),
                EventPropertyIs(EventPropertyIsConditionData::new(
                    r"content.m\.mentions.room".to_owned(),
                    true.into(),
                )),
                SenderNotificationPermission(SenderNotificationPermissionConditionData::new(
                    "room".to_owned(),
                )),
            ],
            actions: vec![
                Action::Notify,
                Action::SetTweak(Tweak::Sound("ring".into())),
            ],
        }
    }

    /// Matches any message which contains the user’s Matrix ID in the list of
    /// `user_ids` under the `m.mentions` property.
    pub fn is_user_mention(user_id: &UserId) -> Self {
        Self {
            actions: vec![
                Action::Notify,
                Action::SetTweak(Tweak::Sound(SoundTweakValue::Default)),
                Action::SetTweak(Tweak::Highlight(HighlightTweakValue::Yes)),
            ],
            default: true,
            enabled: true,
            rule_id: PredefinedOverrideRuleId::IsUserMention.to_string(),
            conditions: vec![EventPropertyContains(
                EventPropertyContainsConditionData::new(
                    r"content.m\.mentions.user_ids".to_owned(),
                    user_id.as_str().into(),
                ),
            )],
        }
    }

    // do not remove for complement test `TestThreadedReceipts`.
    /// Matches any message whose content is unencrypted and contains the user's current display
    /// name in the room in which it was sent.
    ///
    /// Since Matrix 1.7, this rule only matches if the event's content does not contain an
    /// `m.mentions` property.
    #[deprecated = "Since Matrix 1.7. Use the m.mentions property with ConditionalPushRule::is_user_mention() instead."]
    pub fn contains_display_name() -> Self {
        #[allow(deprecated)]
        Self {
            actions: vec![
                Action::Notify,
                Action::SetTweak(Tweak::Sound(SoundTweakValue::Default)),
                Action::SetTweak(Tweak::Highlight(HighlightTweakValue::Yes)),
            ],
            default: true,
            enabled: true,
            rule_id: PredefinedOverrideRuleId::ContainsDisplayName.to_string(),
            conditions: vec![ContainsDisplayName],
        }
    }

    /// Matches any state event whose type is `m.room.tombstone`. This
    /// is intended to notify users of a room when it is upgraded,
    /// similar to what an `@room` notification would accomplish.
    pub fn tombstone() -> Self {
        Self {
            actions: vec![
                Action::Notify,
                Action::SetTweak(Tweak::Highlight(HighlightTweakValue::Yes)),
            ],
            default: true,
            enabled: true,
            rule_id: PredefinedOverrideRuleId::Tombstone.to_string(),
            conditions: vec![
                EventMatch(EventMatchConditionData::new(
                    "type".into(),
                    "m.room.tombstone".into(),
                )),
                EventMatch(EventMatchConditionData::new("state_key".into(), "".into())),
            ],
        }
    }

    /// Matches any message from a sender with the proper power level with the
    /// `room` property of the `m.mentions` property set to `true`.
    pub fn is_room_mention() -> Self {
        Self {
            actions: vec![
                Action::Notify,
                Action::SetTweak(Tweak::Highlight(HighlightTweakValue::Yes)),
            ],
            default: true,
            enabled: true,
            rule_id: PredefinedOverrideRuleId::IsRoomMention.to_string(),
            conditions: vec![
                EventPropertyIs(EventPropertyIsConditionData::new(
                    r"content.m\.mentions.room".to_owned(),
                    true.into(),
                )),
                SenderNotificationPermission(SenderNotificationPermissionConditionData::new(
                    "room".to_owned(),
                )),
            ],
        }
    }

    /// Matches [reactions] to a message.
    ///
    /// [reactions]: https://spec.matrix.org/latest/client-server-api/#event-annotations-and-reactions
    pub fn reaction() -> Self {
        Self {
            actions: vec![],
            default: true,
            enabled: true,
            rule_id: PredefinedOverrideRuleId::Reaction.to_string(),
            conditions: vec![EventMatch(EventMatchConditionData::new(
                "type".into(),
                "m.reaction".into(),
            ))],
        }
    }

    /// Matches [room server ACLs].
    ///
    /// [room server ACLs]: https://spec.matrix.org/latest/client-server-api/#server-access-control-lists-acls-for-rooms
    pub fn server_acl() -> Self {
        Self {
            actions: vec![],
            default: true,
            enabled: true,
            rule_id: PredefinedOverrideRuleId::RoomServerAcl.to_string(),
            conditions: vec![
                EventMatch(EventMatchConditionData::new(
                    "type".into(),
                    "m.room.server_acl".into(),
                )),
                EventMatch(EventMatchConditionData::new("state_key".into(), "".into())),
            ],
        }
    }

    /// Matches [event replacements].
    ///
    /// [event replacements]: https://spec.matrix.org/latest/client-server-api/#event-replacements
    pub fn suppress_edits() -> Self {
        Self {
            actions: vec![],
            default: true,
            enabled: true,
            rule_id: PredefinedOverrideRuleId::SuppressEdits.to_string(),
            conditions: vec![EventPropertyIs(EventPropertyIsConditionData::new(
                r"content.m\.relates_to.rel_type".to_owned(),
                "m.replace".into(),
            ))],
        }
    }

    /// Matches a poll response event sent in any room.
    ///
    /// This rule uses the unstable prefixes defined in [MSC3381] and [MSC3930].
    ///
    /// [MSC3381]: https://github.com/matrix-org/matrix-spec-proposals/pull/3381
    /// [MSC3930]: https://github.com/matrix-org/matrix-spec-proposals/pull/3930
    #[cfg(feature = "unstable-msc3930")]
    pub fn poll_response() -> Self {
        Self {
            rule_id: PredefinedOverrideRuleId::PollResponse.to_string(),
            default: true,
            enabled: true,
            // conditions: vec![EventPropertyIs {
            //     key: "type".to_owned(),
            //     value: "org.matrix.msc3381.poll.response".into(),
            // }],
            // complement test use event match
            conditions: vec![EventMatch(EventMatchConditionData::new(
                "type".to_owned(),
                "org.matrix.msc3381.poll.response".into(),
            ))],
            actions: vec![],
        }
    }
}

/// Default underrides push rules
impl ConditionalPushRule {
    /// Matches any incoming VOIP call.
    pub fn call() -> Self {
        Self {
            rule_id: PredefinedUnderrideRuleId::Call.to_string(),
            default: true,
            enabled: true,
            conditions: vec![EventMatch(EventMatchConditionData::new(
                "type".into(),
                "m.call.invite".into(),
            ))],
            actions: vec![
                Action::Notify,
                Action::SetTweak(Tweak::Sound("ring".into())),
            ],
        }
    }

    /// Matches any encrypted event sent in a room with exactly two members.
    ///
    /// Unlike other push rules, this rule cannot be matched against the content
    /// of the event by nature of it being encrypted. This causes the rule
    /// to be an "all or nothing" match where it either matches all events
    /// that are encrypted (in 1:1 rooms) or none.
    pub fn encrypted_room_one_to_one() -> Self {
        Self {
            rule_id: PredefinedUnderrideRuleId::EncryptedRoomOneToOne.to_string(),
            default: true,
            enabled: true,
            conditions: vec![
                RoomMemberCount(RoomMemberCountConditionData::new(RoomMemberCountIs::from(
                    2,
                ))),
                EventMatch(EventMatchConditionData::new(
                    "type".into(),
                    "m.room.encrypted".into(),
                )),
            ],
            actions: vec![
                Action::Notify,
                Action::SetTweak(Tweak::Sound(SoundTweakValue::Default)),
            ],
        }
    }

    /// Matches any message sent in a room with exactly two members.
    pub fn room_one_to_one() -> Self {
        Self {
            rule_id: PredefinedUnderrideRuleId::RoomOneToOne.to_string(),
            default: true,
            enabled: true,
            conditions: vec![
                RoomMemberCount(RoomMemberCountConditionData::new(RoomMemberCountIs::from(
                    2,
                ))),
                EventMatch(EventMatchConditionData::new(
                    "type".into(),
                    "m.room.message".into(),
                )),
            ],
            actions: vec![
                Action::Notify,
                Action::SetTweak(Tweak::Sound(SoundTweakValue::Default)),
            ],
        }
    }

    /// Matches encrypted events in a room listed in the recipient's `m.direct`.
    #[cfg(feature = "unstable-msc4563")]
    pub fn encrypted_direct() -> Self {
        Self::direct_message_rule(
            PredefinedUnderrideRuleId::EncryptedDirect,
            "m.room.encrypted",
        )
    }

    /// Matches messages in a room listed in the recipient's `m.direct`.
    #[cfg(feature = "unstable-msc4563")]
    pub fn direct() -> Self {
        Self::direct_message_rule(PredefinedUnderrideRuleId::Direct, "m.room.message")
    }

    #[cfg(feature = "unstable-msc4563")]
    fn direct_message_rule(id: PredefinedUnderrideRuleId, event_type: &str) -> Self {
        Self {
            rule_id: id.to_string(),
            default: true,
            enabled: true,
            conditions: vec![
                DirectMessage,
                EventMatch(EventMatchConditionData::new(
                    "type".into(),
                    event_type.into(),
                )),
            ],
            actions: vec![
                Action::Notify,
                Action::SetTweak(Tweak::Sound(SoundTweakValue::Default)),
            ],
        }
    }

    /// Matches all chat messages.
    pub fn message() -> Self {
        Self {
            rule_id: PredefinedUnderrideRuleId::Message.to_string(),
            default: true,
            enabled: true,
            conditions: vec![EventMatch(EventMatchConditionData::new(
                "type".into(),
                "m.room.message".into(),
            ))],
            actions: vec![Action::Notify],
        }
    }

    /// Matches all encrypted events.
    ///
    /// Unlike other push rules, this rule cannot be matched against the content
    /// of the event by nature of it being encrypted. This causes the rule
    /// to be an "all or nothing" match where it either matches all events
    /// that are encrypted (in group rooms) or none.
    pub fn encrypted() -> Self {
        Self {
            rule_id: PredefinedUnderrideRuleId::Encrypted.to_string(),
            default: true,
            enabled: true,
            conditions: vec![EventMatch(EventMatchConditionData::new(
                "type".into(),
                "m.room.encrypted".into(),
            ))],
            actions: vec![Action::Notify],
        }
    }

    /// Matches a poll start event sent in a room with exactly two members.
    ///
    /// This rule uses the unstable prefixes defined in [MSC3381] and [MSC3930].
    ///
    /// [MSC3381]: https://github.com/matrix-org/matrix-spec-proposals/pull/3381
    /// [MSC3930]: https://github.com/matrix-org/matrix-spec-proposals/pull/3930
    #[cfg(feature = "unstable-msc3930")]
    pub fn poll_start_one_to_one() -> Self {
        Self {
            rule_id: PredefinedUnderrideRuleId::PollStartOneToOne.to_string(),
            default: true,
            enabled: true,
            conditions: vec![
                RoomMemberCount(RoomMemberCountConditionData::new(RoomMemberCountIs::from(
                    2,
                ))),
                // complement test use event match
                // EventPropertyIs {
                //     key: "type".to_owned(),
                //     value: "org.matrix.msc3381.poll.start".into(),
                // },
                EventMatch(EventMatchConditionData::new(
                    "type".into(),
                    "org.matrix.msc3381.poll.start".into(),
                )),
            ],
            actions: vec![
                Action::Notify,
                Action::SetTweak(Tweak::Sound(SoundTweakValue::Default)),
            ],
        }
    }

    /// Matches a poll start event sent in any room.
    ///
    /// This rule uses the unstable prefixes defined in [MSC3381] and [MSC3930].
    ///
    /// [MSC3381]: https://github.com/matrix-org/matrix-spec-proposals/pull/3381
    /// [MSC3930]: https://github.com/matrix-org/matrix-spec-proposals/pull/3930
    #[cfg(feature = "unstable-msc3930")]
    pub fn poll_start() -> Self {
        Self {
            rule_id: PredefinedUnderrideRuleId::PollStart.to_string(),
            default: true,
            enabled: true,
            // conditions: vec![EventPropertyIs {
            //     key: "type".to_owned(),
            //     value: "org.matrix.msc3381.poll.start".into(),
            // }],
            // complement test use event match
            conditions: vec![EventMatch(EventMatchConditionData::new(
                "type".to_owned(),
                "org.matrix.msc3381.poll.start".into(),
            ))],
            actions: vec![Action::Notify],
        }
    }

    /// Matches a poll end event sent in a room with exactly two members.
    ///
    /// This rule uses the unstable prefixes defined in [MSC3381] and [MSC3930].
    ///
    /// [MSC3381]: https://github.com/matrix-org/matrix-spec-proposals/pull/3381
    /// [MSC3930]: https://github.com/matrix-org/matrix-spec-proposals/pull/3930
    #[cfg(feature = "unstable-msc3930")]
    pub fn poll_end_one_to_one() -> Self {
        Self {
            rule_id: PredefinedUnderrideRuleId::PollEndOneToOne.to_string(),
            default: true,
            enabled: true,
            conditions: vec![
                RoomMemberCount(RoomMemberCountConditionData::new(RoomMemberCountIs::from(
                    2,
                ))),
                // complement test use event match
                // EventPropertyIs {
                //     key: "type".to_owned(),
                //     value: "org.matrix.msc3381.poll.end".into(),
                // },
                EventMatch(EventMatchConditionData::new(
                    "type".to_owned(),
                    "org.matrix.msc3381.poll.end".into(),
                )),
            ],
            actions: vec![
                Action::Notify,
                Action::SetTweak(Tweak::Sound(SoundTweakValue::Default)),
            ],
        }
    }

    /// Matches a poll end event sent in any room.
    ///
    /// This rule uses the unstable prefixes defined in [MSC3381] and [MSC3930].
    ///
    /// [MSC3381]: https://github.com/matrix-org/matrix-spec-proposals/pull/3381
    /// [MSC3930]: https://github.com/matrix-org/matrix-spec-proposals/pull/3930
    #[cfg(feature = "unstable-msc3930")]
    pub fn poll_end() -> Self {
        Self {
            rule_id: PredefinedUnderrideRuleId::PollEnd.to_string(),
            default: true,
            enabled: true,
            // conditions: vec![EventPropertyIs {
            //     key: "type".to_owned(),
            //     value: "org.matrix.msc3381.poll.end".into(),
            // }],
            // complement test use event match
            conditions: vec![EventMatch(EventMatchConditionData::new(
                "type".to_owned(),
                "org.matrix.msc3381.poll.end".into(),
            ))],
            actions: vec![Action::Notify],
        }
    }

    /// Matches an event that's part of a thread, that is *not* subscribed to, by the current user.
    ///
    /// Thread subscriptions are defined in [MSC4306].
    ///
    /// [MSC4306]: https://github.com/matrix-org/matrix-spec-proposals/pull/4306
    #[cfg(feature = "unstable-msc4306")]
    pub fn unsubscribed_thread() -> Self {
        Self {
            rule_id: PredefinedUnderrideRuleId::UnsubscribedThread.to_string(),
            default: true,
            enabled: true,
            conditions: vec![ThreadSubscription(
                super::ThreadSubscriptionConditionData::new(false),
            )],
            actions: vec![],
        }
    }

    /// Matches an event that's part of a thread, that *is* subscribed to, by the current user.
    ///
    /// Thread subscriptions are defined in [MSC4306].
    ///
    /// [MSC4306]: https://github.com/matrix-org/matrix-spec-proposals/pull/4306
    #[cfg(feature = "unstable-msc4306")]
    pub fn subscribed_thread() -> Self {
        Self {
            rule_id: PredefinedUnderrideRuleId::SubscribedThread.to_string(),
            default: true,
            enabled: true,
            conditions: vec![ThreadSubscription(
                super::ThreadSubscriptionConditionData::new(true),
            )],
            actions: vec![
                Action::Notify,
                Action::SetTweak(Tweak::Sound(SoundTweakValue::Default)),
            ],
        }
    }
}

/// The rule IDs of the predefined server push rules.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum PredefinedRuleId {
    /// User-configured rules that override all other kinds.
    Override(PredefinedOverrideRuleId),

    /// Lowest priority user-defined rules.
    Underride(PredefinedUnderrideRuleId),

    /// Content-specific rules.
    Content(PredefinedContentRuleId),
}

impl PredefinedRuleId {
    /// Creates a string slice from this `PredefinedRuleId`.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Override(id) => id.as_str(),
            Self::Underride(id) => id.as_str(),
            Self::Content(id) => id.as_str(),
        }
    }

    /// Get the kind of this `PredefinedRuleId`.
    pub fn kind(&self) -> RuleKind {
        match self {
            Self::Override(id) => id.kind(),
            Self::Underride(id) => id.kind(),
            Self::Content(id) => id.kind(),
        }
    }
}

impl AsRef<str> for PredefinedRuleId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

/// The rule IDs of the predefined override server push rules.
#[doc = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/doc/string_enum.md"))]
#[derive(Clone, StringEnum)]
#[palpo_enum(rename_all(prefix = ".m.rule.", rule = "snake_case"))]
#[non_exhaustive]
pub enum PredefinedOverrideRuleId {
    /// `.m.rule.master`
    Master,

    /// `.m.rule.suppress_notices`
    SuppressNotices,

    /// `.m.rule.invite_for_me`
    InviteForMe,

    /// `.m.rule.member_event`
    MemberEvent,

    /// `.org.matrix.msc4075.rule.rtc.invite_for_me`
    ///
    /// This uses the unstable prefix defined in [MSC4075].
    ///
    /// [MSC4075]: https://github.com/matrix-org/matrix-spec-proposals/pull/4075
    #[cfg(feature = "unstable-msc4075")]
    #[palpo_enum(rename = ".org.matrix.msc4075.rule.rtc.invite_for_me")]
    RtcInviteForMe,

    /// `.org.matrix.msc4075.rule.rtc.invite_for_room`
    ///
    /// This uses the unstable prefix defined in [MSC4075].
    ///
    /// [MSC4075]: https://github.com/matrix-org/matrix-spec-proposals/pull/4075
    #[cfg(feature = "unstable-msc4075")]
    #[palpo_enum(rename = ".org.matrix.msc4075.rule.rtc.invite_for_room")]
    RtcInviteForRoom,

    /// `.m.rule.is_user_mention`
    IsUserMention,

    /// `.m.rule.contains_display_name`
    #[deprecated = "Since Matrix 1.7. Use the m.mentions property with PredefinedOverrideRuleId::IsUserMention instead."]
    ContainsDisplayName,

    /// `.m.rule.is_room_mention`
    IsRoomMention,

    /// `.m.rule.roomnotif`
    #[palpo_enum(rename = ".m.rule.roomnotif")]
    #[deprecated = "Since Matrix 1.7. Use the m.mentions property with PredefinedOverrideRuleId::IsRoomMention instead."]
    RoomNotif,

    /// `.m.rule.tombstone`
    Tombstone,

    /// `.m.rule.reaction`
    Reaction,

    /// `.m.rule.room.server_acl`
    #[palpo_enum(rename = ".m.rule.room.server_acl")]
    RoomServerAcl,

    /// `.m.rule.suppress_edits`
    SuppressEdits,

    /// `.m.rule.poll_response`
    ///
    /// This uses the unstable prefix defined in [MSC3930].
    ///
    /// [MSC3930]: https://github.com/matrix-org/matrix-spec-proposals/pull/3930
    #[cfg(feature = "unstable-msc3930")]
    #[palpo_enum(rename = ".org.matrix.msc3930.rule.poll_response")]
    PollResponse,

    #[doc(hidden)]
    _Custom(PrivOwnedStr),
}

impl PredefinedOverrideRuleId {
    /// Get the kind of this `PredefinedOverrideRuleId`.
    pub fn kind(&self) -> RuleKind {
        RuleKind::Override
    }
}

/// The rule IDs of the predefined underride server push rules.
#[doc = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/doc/string_enum.md"))]
#[derive(Clone, StringEnum)]
#[palpo_enum(rename_all(prefix = ".m.rule.", rule = "snake_case"))]
#[non_exhaustive]
pub enum PredefinedUnderrideRuleId {
    /// `.m.rule.call`
    Call,

    /// `.eu.cyrneko.msc4563.encrypted_direct`
    #[cfg(feature = "unstable-msc4563")]
    #[palpo_enum(rename = ".eu.cyrneko.msc4563.encrypted_direct")]
    EncryptedDirect,

    /// `.eu.cyrneko.msc4563.direct`
    #[cfg(feature = "unstable-msc4563")]
    #[palpo_enum(rename = ".eu.cyrneko.msc4563.direct")]
    Direct,

    /// `.m.rule.encrypted_room_one_to_one`
    EncryptedRoomOneToOne,

    /// `.m.rule.room_one_to_one`
    RoomOneToOne,

    /// `.m.rule.message`
    Message,

    /// `.m.rule.encrypted`
    Encrypted,

    /// `.m.rule.poll_start_one_to_one`
    ///
    /// This uses the unstable prefix defined in [MSC3930].
    ///
    /// [MSC3930]: https://github.com/matrix-org/matrix-spec-proposals/pull/3930
    #[cfg(feature = "unstable-msc3930")]
    #[palpo_enum(rename = ".org.matrix.msc3930.rule.poll_start_one_to_one")]
    PollStartOneToOne,

    /// `.m.rule.poll_start`
    ///
    /// This uses the unstable prefix defined in [MSC3930].
    ///
    /// [MSC3930]: https://github.com/matrix-org/matrix-spec-proposals/pull/3930
    #[cfg(feature = "unstable-msc3930")]
    #[palpo_enum(rename = ".org.matrix.msc3930.rule.poll_start")]
    PollStart,

    /// `.m.rule.poll_end_one_to_one`
    ///
    /// This uses the unstable prefix defined in [MSC3930].
    ///
    /// [MSC3930]: https://github.com/matrix-org/matrix-spec-proposals/pull/3930
    #[cfg(feature = "unstable-msc3930")]
    #[palpo_enum(rename = ".org.matrix.msc3930.rule.poll_end_one_to_one")]
    PollEndOneToOne,

    /// `.m.rule.poll_end`
    ///
    /// This uses the unstable prefix defined in [MSC3930].
    ///
    /// [MSC3930]: https://github.com/matrix-org/matrix-spec-proposals/pull/3930
    #[cfg(feature = "unstable-msc3930")]
    #[palpo_enum(rename = ".org.matrix.msc3930.rule.poll_end")]
    PollEnd,

    /// `.m.rule.unsubscribed_thread`
    ///
    /// This uses the unstable prefix defined in [MSC4306].
    ///
    /// [MSC4306]: https://github.com/matrix-org/matrix-spec-proposals/pull/4306
    #[cfg(feature = "unstable-msc4306")]
    #[palpo_enum(rename = ".io.element.msc4306.rule.unsubscribed_thread")]
    UnsubscribedThread,

    /// `.m.rule.subscribed_thread`
    ///
    /// This uses the unstable prefix defined in [MSC4306].
    ///
    /// [MSC4306]: https://github.com/matrix-org/matrix-spec-proposals/pull/4306
    #[cfg(feature = "unstable-msc4306")]
    #[palpo_enum(rename = ".io.element.msc4306.rule.subscribed_thread")]
    SubscribedThread,

    #[doc(hidden)]
    _Custom(PrivOwnedStr),
}

impl PredefinedUnderrideRuleId {
    /// Get the kind of this `PredefinedUnderrideRuleId`.
    pub fn kind(&self) -> RuleKind {
        RuleKind::Underride
    }
}

/// The rule IDs of the predefined content server push rules.
#[doc = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/doc/string_enum.md"))]
#[derive(Clone, StringEnum)]
#[palpo_enum(rename_all(prefix = ".m.rule.", rule = "snake_case"))]
#[non_exhaustive]
pub enum PredefinedContentRuleId {
    /// `.m.rule.contains_user_name`
    #[deprecated = "Since Matrix 1.7. Use the m.mentions property with PredefinedOverrideRuleId::IsUserMention instead."]
    ContainsUserName,

    #[doc(hidden)]
    _Custom(PrivOwnedStr),
}

impl PredefinedContentRuleId {
    /// Get the kind of this `PredefinedContentRuleId`.
    pub fn kind(&self) -> RuleKind {
        RuleKind::Content
    }
}

#[cfg(test)]
mod tests {
    use strass::assert_let;

    use super::PredefinedOverrideRuleId;
    #[cfg(feature = "unstable-msc4306")]
    use super::PredefinedUnderrideRuleId;
    use crate::push::{Action, ConditionalPushRule, Ruleset};
    use crate::user_id;

    #[test]
    fn rtc_defaults_follow_feature_and_preserve_overrides() {
        use crate::push::RuleKind;
        let user = user_id!("@alice:example.org");
        let mut stored = Ruleset::server_default(user);
        let personal = ".org.matrix.msc4075.rule.rtc.invite_for_me";
        let room = ".org.matrix.msc4075.rule.rtc.invite_for_room";
        let enabled = cfg!(feature = "unstable-msc4075");
        assert_eq!(stored.override_.shift_remove(personal), enabled);
        if enabled {
            stored.set_enabled(RuleKind::Override, room, false).unwrap();
        }
        stored.update_with_server_default(Ruleset::server_default(user));
        assert_eq!(stored.override_.contains(personal), enabled);
        assert_eq!(
            stored.override_.get(room).map(|r| r.enabled),
            enabled.then_some(false)
        );
    }

    #[cfg(feature = "unstable-msc4075")]
    #[tokio::test]
    async fn rtc_invites_ring_only_for_matching_mentions() {
        use serde_json::{Value, json};

        use crate::push::{PushConditionPowerLevelsCtx, PushConditionRoomCtx};
        use crate::room_version_rules::RoomPowerLevelsRules;
        use crate::serde::RawJson;
        let user = user_id!("@alice:example.org");
        let rules = Ruleset::server_default(user);
        let personal = json!({"user_ids": [user]});
        let room = json!({"room": true});
        let ring = json!(["notify", {"set_tweak":"sound", "value":"ring"}]);
        for ty in [
            "org.matrix.msc4075.rtc.notification",
            "m.rtc.notification",
            "m.room.message",
        ] {
            for (mentions, level, notification_type, should_ring) in [
                (personal.clone(), 0, Some("ring"), true),
                (room.clone(), 50, Some("ring"), true),
                (room.clone(), 49, Some("ring"), false),
                (json!({}), 50, Some("ring"), false),
                (
                    json!({"user_ids":["@other:example.org"]}),
                    50,
                    Some("ring"),
                    false,
                ),
                (personal.clone(), 0, Some("notification"), false),
                (room.clone(), 50, Some("notification"), false),
                (personal.clone(), 0, None, false),
                (room.clone(), 50, None, false),
            ] {
                let ctx = PushConditionRoomCtx::new(
                    crate::RoomId::parse("!room:example.org").unwrap(),
                    3,
                    user.to_owned(),
                    "Alice".into(),
                )
                .with_power_levels(PushConditionPowerLevelsCtx::new(
                    Default::default(),
                    level,
                    Default::default(),
                    RoomPowerLevelsRules {
                        privileged_creators: None,
                    },
                ));
                let mut content = json!({"m.mentions":mentions,"sender_ts":1000,"lifetime":30000});
                if let Some(kind) = notification_type {
                    content["notification_type"] = json!(kind);
                }
                let event = RawJson::<Value>::from_value(&json!({
                    "type":ty, "sender":"@bob:example.org", "content":content
                }))
                .unwrap();
                let actions = serde_json::to_value(rules.get_actions(&event, &ctx).await).unwrap();
                if should_ring && ty != "m.room.message" {
                    assert_eq!(actions, ring);
                } else {
                    assert!(
                        !actions
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|action| action["value"] == "ring"),
                        "{ty} {content}: {actions}"
                    );
                    if mentions == personal {
                        assert_eq!(actions[1]["value"], "default");
                    }
                }
            }
        }
    }

    #[test]
    fn msc4563_switch_preserves_customized_direct_notifications() {
        let user = user_id!("@user:localhost");
        for (legacy, direct) in [
            (".m.rule.room_one_to_one", ".eu.cyrneko.msc4563.direct"),
            (
                ".m.rule.encrypted_room_one_to_one",
                ".eu.cyrneko.msc4563.encrypted_direct",
            ),
        ] {
            let (old_id, active_id) = if cfg!(feature = "unstable-msc4563") {
                (legacy, direct)
            } else {
                (direct, legacy)
            };
            let mut set = Ruleset::server_default(user);
            let mut old = set.underride.shift_take(active_id).unwrap();
            old.rule_id = old_id.to_owned();
            old.enabled = false;
            old.actions.clear();
            set.underride.insert(old.clone());
            set.update_with_server_default(Ruleset::server_default(user));
            assert!(!set.underride.contains(old_id));
            let active = set.underride.get(active_id).unwrap();
            assert!(!active.enabled);
            assert!(active.actions.is_empty());

            old.enabled = true;
            set.underride.insert(old);
            set.update_with_server_default(Ruleset::server_default(user));
            assert!(!set.underride.get(active_id).unwrap().enabled);
        }
    }

    #[cfg(feature = "unstable-msc4563")]
    #[test]
    fn msc4563_condition_round_trips_with_the_unstable_kind() {
        use crate::push::PushCondition;
        let wire = serde_json::json!({"kind": "eu.cyrneko.msc4563.direct_message"});
        let parsed: PushCondition = serde_json::from_value(wire.clone()).unwrap();
        assert!(matches!(parsed, PushCondition::DirectMessage));
        assert_eq!(serde_json::to_value(parsed).unwrap(), wire);
    }

    #[test]
    fn update_with_server_default() {
        let user_rule_id = "user_always_true";
        let default_rule_id = ".default_always_true";

        let mut master_rule = ConditionalPushRule::master();
        master_rule.enabled = true;
        master_rule.actions = vec![Action::Notify];

        let override_ = [
            master_rule,
            ConditionalPushRule {
                actions: vec![],
                default: false,
                enabled: false,
                rule_id: user_rule_id.to_owned(),
                conditions: vec![],
            },
            ConditionalPushRule {
                actions: vec![],
                default: true,
                enabled: true,
                rule_id: default_rule_id.to_owned(),
                conditions: vec![],
            },
        ]
        .into();
        let mut ruleset = Ruleset {
            override_,
            ..Default::default()
        };

        ruleset.update_with_server_default(Ruleset::server_default(user_id!("@user:localhost")));

        let master_rule = &ruleset.override_[0];
        assert_eq!(
            master_rule.rule_id,
            PredefinedOverrideRuleId::Master.as_str()
        );
        assert!(master_rule.enabled);
        assert_eq!(master_rule.actions.len(), 1);
        assert_let!(Action::Notify = &master_rule.actions[0]);

        let user_rule = ruleset.override_.get(user_rule_id).unwrap();
        assert!(!user_rule.enabled);
        assert!(user_rule.actions.is_empty());

        assert_let!(None = ruleset.override_.get(default_rule_id));

        let member_event_rule = ruleset
            .override_
            .get(PredefinedOverrideRuleId::MemberEvent.as_str())
            .unwrap();
        assert!(member_event_rule.enabled);
        assert!(member_event_rule.actions.is_empty());
    }

    #[cfg(feature = "unstable-msc4306")]
    #[test]
    fn update_with_server_default_refreshes_postcontent_rules() {
        let user_rule_id = "user_postcontent";
        let mut subscribed_thread = ConditionalPushRule::subscribed_thread();
        subscribed_thread.enabled = false;
        subscribed_thread.actions.clear();

        let mut ruleset = Ruleset {
            postcontent: [
                subscribed_thread,
                ConditionalPushRule {
                    actions: vec![Action::Notify],
                    default: false,
                    enabled: true,
                    rule_id: user_rule_id.to_owned(),
                    conditions: vec![],
                },
            ]
            .into(),
            ..Default::default()
        };

        ruleset.update_with_server_default(Ruleset::server_default(user_id!("@user:localhost")));

        let subscribed_thread = ruleset
            .postcontent
            .get(PredefinedUnderrideRuleId::SubscribedThread.as_str())
            .unwrap();
        assert!(!subscribed_thread.enabled);
        assert!(subscribed_thread.actions.is_empty());
        assert!(
            ruleset
                .postcontent
                .contains(PredefinedUnderrideRuleId::UnsubscribedThread.as_str())
        );

        let user_rule = ruleset.postcontent.get(user_rule_id).unwrap();
        assert!(user_rule.enabled);
        assert_eq!(user_rule.actions.len(), 1);
        assert_let!(Action::Notify = &user_rule.actions[0]);
    }
}
