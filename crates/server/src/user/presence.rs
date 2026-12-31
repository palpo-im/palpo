use std::time::Duration;

#[cfg(not(feature = "unstable-msc4495"))]
use crate::core::federation::transaction::Edu;
use crate::core::presence::PresenceState;
#[cfg(not(feature = "unstable-msc4495"))]
use crate::core::presence::{PresenceContent, PresenceUpdate};
use crate::core::{UnixMillis, UserId};
use crate::data::user::NewDbPresence;
#[cfg(not(feature = "unstable-msc4495"))]
use crate::sending;
use crate::{AppResult, config, data};

const PRESENCE_TIMEOUT_SWEEP_INTERVAL: Duration = Duration::from_secs(5);

#[cfg(feature = "unstable-msc4495")]
pub mod recipients;
#[cfg(feature = "unstable-msc4495")]
pub mod sharing;

#[cfg(feature = "unstable-msc4532")]
pub mod revised;

/// Resets the presence timeout, so the user will stay in their current presence state.
#[cfg(feature = "unstable-msc4532")]
pub async fn ping_presence(_user_id: &UserId, _new_state: &PresenceState) -> AppResult<()> {
    Ok(())
}

#[cfg(not(feature = "unstable-msc4532"))]
pub async fn ping_presence(user_id: &UserId, new_state: &PresenceState) -> AppResult<()> {
    if !config::get().presence.allow_local {
        return Ok(());
    }

    const REFRESH_TIMEOUT: u64 = 60 * 1000;

    let now = UnixMillis::now();
    let existing = data::user::get_presence(user_id).await?;
    let state_changed = match existing.as_ref() {
        None => true,
        Some(presence) => {
            presence
                .state
                .as_deref()
                .map(PresenceState::from)
                .unwrap_or_default()
                != *new_state
        }
    };

    let elapsed_since_active = existing
        .as_ref()
        .map(|presence| {
            let last_ts = presence.last_active_at.unwrap_or(presence.updated_at);
            now.0.saturating_sub(last_ts.0)
        })
        .unwrap_or(u64::MAX);

    if !state_changed && elapsed_since_active < REFRESH_TIMEOUT {
        return Ok(());
    }

    let status_msg = existing.and_then(|presence| presence.status_msg);
    let currently_active = *new_state == PresenceState::Online;

    let changed = data::user::set_presence(
        NewDbPresence {
            user_id: user_id.to_owned(),
            stream_id: None,
            state: Some(new_state.to_string()),
            status_msg,
            last_active_at: Some(now),
            last_federation_update_at: None,
            last_user_sync_at: None,
            currently_active: Some(currently_active),
            occur_sn: None,
            updated_at: now,
        },
        elapsed_since_active >= REFRESH_TIMEOUT,
    )
    .await?;
    if changed {
        crate::watcher::notify_scope(user_id.as_str());
    }
    // Only a written row has a new stream position for the guard to select; waking on an
    // unchanged ping would recompute the recipient set and queue flushes for nothing.
    #[cfg(feature = "unstable-msc4495")]
    if changed {
        recipients::wake_recipient_servers(user_id).await?;
    }
    Ok(())
}

/// Adds a presence event which will be saved until a new event replaces it.
pub async fn set_presence(
    sender_id: &UserId,
    presence_state: Option<PresenceState>,
    status_msg: Option<String>,
    force: bool,
) -> AppResult<bool> {
    if !config::get().presence.allow_local {
        return Ok(false);
    }

    let Some(presence_state) = presence_state else {
        data::user::remove_presence(sender_id).await?;
        return Ok(false);
    };
    let now = UnixMillis::now();
    let last_active_at = if presence_state == PresenceState::Online {
        Some(now)
    } else {
        data::user::get_presence(sender_id)
            .await?
            .and_then(|existing| existing.last_active_at)
    };
    let db_presence = NewDbPresence {
        user_id: sender_id.to_owned(),
        stream_id: None,
        state: Some(presence_state.to_string()),
        status_msg: status_msg.clone(),
        last_active_at,
        last_federation_update_at: None,
        last_user_sync_at: None,
        currently_active: Some(presence_state == PresenceState::Online),
        occur_sn: None,
        updated_at: now,
    };

    let state_changed = data::user::set_presence(db_presence, force).await?;
    if state_changed {
        crate::watcher::notify_scope(sender_id.as_str());
    }
    // With selective presence the recipient scoping lives in the sending guard's EDU
    // selection, which runs off the presence row just written. Broadcasting here as well
    // would put an update with no `stream_id` on the wire, and a peer implementing MSC4495
    // reads that as a legacy sender and shows it to everyone -- exactly what an absent or
    // empty sharing policy is supposed to prevent. The destinations still have to be woken,
    // or a quiet room would never get the update at all.
    #[cfg(feature = "unstable-msc4495")]
    if state_changed {
        recipients::wake_recipient_servers(sender_id).await?;
    }
    #[cfg(not(feature = "unstable-msc4495"))]
    if state_changed && config::get().presence.allow_outgoing {
        let edu = Edu::Presence(PresenceContent {
            push: vec![PresenceUpdate {
                user_id: sender_id.to_owned(),
                status_msg,
                last_active_ago: 0,
                currently_active: presence_state == PresenceState::Online,
                presence: presence_state,
                #[cfg(feature = "unstable-msc4495")]
                recipients: None,
                #[cfg(feature = "unstable-msc4495")]
                stream_id: None,
                #[cfg(feature = "unstable-msc4495")]
                prev_id: None,
            }],
        });

        let joined_rooms = data::user::joined_rooms(sender_id).await?;
        let remote_servers = data::room::joined_servers_for_rooms(&joined_rooms).await?;

        sending::send_edu_servers(remote_servers.into_iter(), &edu).await?;
    }

    Ok(state_changed)
}

/// Sweep `user_presences` and transition stale `online` rows past `presence.idle_timeout`
/// to `unavailable` and stale `online`/`unavailable` rows past `presence.offline_timeout`
/// to `offline`.
pub async fn sweep_presence_timeouts(now: UnixMillis) -> AppResult<usize> {
    let conf = &config::get().presence;
    if !conf.allow_local {
        return Ok(0);
    }

    let local_server = config::server_name();
    let updates = data::user::expire_stale_presences(
        now,
        conf.idle_timeout,
        conf.offline_timeout,
        local_server,
        conf.timeout_remote_users,
    )
    .await?;

    let count = updates.len();
    if conf.allow_outgoing {
        for update in updates {
            if update.user_id.server_name() != local_server {
                continue;
            }
            #[cfg(feature = "unstable-msc4495")]
            if let Err(error) = recipients::wake_recipient_servers(&update.user_id).await {
                tracing::warn!(user = %update.user_id, ?error, "failed to wake presence recipient servers after timeout");
            }
            #[cfg(not(feature = "unstable-msc4495"))]
            {
                let edu = Edu::Presence(PresenceContent {
                    push: vec![PresenceUpdate {
                        user_id: update.user_id.clone(),
                        status_msg: update.status_msg,
                        last_active_ago: update.last_active_ago_ms,
                        currently_active: false,
                        presence: update.state,
                        #[cfg(feature = "unstable-msc4495")]
                        recipients: None,
                        #[cfg(feature = "unstable-msc4495")]
                        stream_id: None,
                        #[cfg(feature = "unstable-msc4495")]
                        prev_id: None,
                    }],
                });
                if let Ok(joined_rooms) = data::user::joined_rooms(&update.user_id).await
                    && let Ok(remote_servers) =
                        data::room::joined_servers_for_rooms(&joined_rooms).await
                    && let Err(error) =
                        sending::send_edu_servers(remote_servers.into_iter(), &edu).await
                {
                    tracing::warn!(user = %update.user_id, ?error, "failed to enqueue federated presence timeout EDU");
                }
            }
        }
    }

    Ok(count)
}

/// Start the supervised periodic presence idle/offline timeout sweeper.
pub fn start_timeout_sweeper() {
    if !config::get().presence.allow_local {
        return;
    }
    crate::supervisor::spawn_fallible_periodic(
        "presence_timeout_sweeper",
        PRESENCE_TIMEOUT_SWEEP_INTERVAL,
        false,
        || async {
            if let Err(error) = sweep_presence_timeouts(UnixMillis::now()).await {
                tracing::warn!(?error, "failed to sweep presence idle/offline timeouts");
                return Err(());
            }
            Ok(())
        },
    );
}
