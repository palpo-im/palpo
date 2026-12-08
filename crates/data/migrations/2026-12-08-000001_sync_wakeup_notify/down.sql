DROP TRIGGER IF EXISTS palpo_sync_wakeup_notify ON user_profile_changes;
DROP TRIGGER IF EXISTS palpo_sync_wakeup_notify ON user_datas;
DROP TRIGGER IF EXISTS palpo_sync_wakeup_notify ON user_peeks;
DROP TRIGGER IF EXISTS palpo_sync_wakeup_notify ON e2e_fallback_keys;
DROP TRIGGER IF EXISTS palpo_sync_wakeup_notify ON e2e_one_time_keys;
DROP TRIGGER IF EXISTS palpo_sync_wakeup_notify ON e2e_key_change_history;
DROP TRIGGER IF EXISTS palpo_sync_wakeup_notify ON device_inboxes;
DROP TRIGGER IF EXISTS palpo_sync_wakeup_notify ON user_presences;
DROP TRIGGER IF EXISTS palpo_sync_wakeup_notify ON room_typings;
DROP TRIGGER IF EXISTS palpo_sync_wakeup_notify ON event_receipts;
DROP TRIGGER IF EXISTS palpo_sync_wakeup_notify ON room_invite_admissions;
DROP TRIGGER IF EXISTS palpo_sync_wakeup_notify ON room_users;
DROP TRIGGER IF EXISTS palpo_sync_wakeup_notify ON event_stickies;
DROP TRIGGER IF EXISTS palpo_sync_wakeup_notify ON event_points;

DROP FUNCTION IF EXISTS palpo_notify_sync_wakeup();
