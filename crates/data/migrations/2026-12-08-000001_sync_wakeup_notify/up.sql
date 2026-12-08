-- Event-driven wakeup for /sync long-polling across active-active instances.
-- Statement-level AFTER triggers emit at most one payload per table per statement,
-- PostgreSQL deduplicates identical (channel, payload) pairs per transaction, and
-- notifications are delivered strictly after commit becomes MVCC-visible.
CREATE OR REPLACE FUNCTION palpo_notify_sync_wakeup() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_notify('palpo_sync_wakeup', TG_TABLE_NAME);
    RETURN NULL;
END;
$$;

DROP TRIGGER IF EXISTS palpo_sync_wakeup_notify ON event_points;
CREATE TRIGGER palpo_sync_wakeup_notify
AFTER INSERT OR UPDATE OR DELETE ON event_points
FOR EACH STATEMENT EXECUTE FUNCTION palpo_notify_sync_wakeup();

DROP TRIGGER IF EXISTS palpo_sync_wakeup_notify ON event_stickies;
CREATE TRIGGER palpo_sync_wakeup_notify
AFTER INSERT OR UPDATE OR DELETE ON event_stickies
FOR EACH STATEMENT EXECUTE FUNCTION palpo_notify_sync_wakeup();

DROP TRIGGER IF EXISTS palpo_sync_wakeup_notify ON room_users;
CREATE TRIGGER palpo_sync_wakeup_notify
AFTER INSERT OR UPDATE OR DELETE ON room_users
FOR EACH STATEMENT EXECUTE FUNCTION palpo_notify_sync_wakeup();

DROP TRIGGER IF EXISTS palpo_sync_wakeup_notify ON room_invite_admissions;
CREATE TRIGGER palpo_sync_wakeup_notify
AFTER INSERT OR UPDATE OR DELETE ON room_invite_admissions
FOR EACH STATEMENT EXECUTE FUNCTION palpo_notify_sync_wakeup();

DROP TRIGGER IF EXISTS palpo_sync_wakeup_notify ON event_receipts;
CREATE TRIGGER palpo_sync_wakeup_notify
AFTER INSERT OR UPDATE OR DELETE ON event_receipts
FOR EACH STATEMENT EXECUTE FUNCTION palpo_notify_sync_wakeup();

DROP TRIGGER IF EXISTS palpo_sync_wakeup_notify ON room_typings;
CREATE TRIGGER palpo_sync_wakeup_notify
AFTER INSERT OR UPDATE OR DELETE ON room_typings
FOR EACH STATEMENT EXECUTE FUNCTION palpo_notify_sync_wakeup();

DROP TRIGGER IF EXISTS palpo_sync_wakeup_notify ON user_presences;
CREATE TRIGGER palpo_sync_wakeup_notify
AFTER INSERT OR UPDATE OR DELETE ON user_presences
FOR EACH STATEMENT EXECUTE FUNCTION palpo_notify_sync_wakeup();

DROP TRIGGER IF EXISTS palpo_sync_wakeup_notify ON device_inboxes;
CREATE TRIGGER palpo_sync_wakeup_notify
AFTER INSERT OR UPDATE OR DELETE ON device_inboxes
FOR EACH STATEMENT EXECUTE FUNCTION palpo_notify_sync_wakeup();

DROP TRIGGER IF EXISTS palpo_sync_wakeup_notify ON e2e_key_change_history;
CREATE TRIGGER palpo_sync_wakeup_notify
AFTER INSERT OR UPDATE OR DELETE ON e2e_key_change_history
FOR EACH STATEMENT EXECUTE FUNCTION palpo_notify_sync_wakeup();

DROP TRIGGER IF EXISTS palpo_sync_wakeup_notify ON e2e_one_time_keys;
CREATE TRIGGER palpo_sync_wakeup_notify
AFTER INSERT OR UPDATE OR DELETE ON e2e_one_time_keys
FOR EACH STATEMENT EXECUTE FUNCTION palpo_notify_sync_wakeup();

DROP TRIGGER IF EXISTS palpo_sync_wakeup_notify ON e2e_fallback_keys;
CREATE TRIGGER palpo_sync_wakeup_notify
AFTER INSERT OR UPDATE OR DELETE ON e2e_fallback_keys
FOR EACH STATEMENT EXECUTE FUNCTION palpo_notify_sync_wakeup();

DROP TRIGGER IF EXISTS palpo_sync_wakeup_notify ON user_peeks;
CREATE TRIGGER palpo_sync_wakeup_notify
AFTER INSERT OR UPDATE OR DELETE ON user_peeks
FOR EACH STATEMENT EXECUTE FUNCTION palpo_notify_sync_wakeup();

DROP TRIGGER IF EXISTS palpo_sync_wakeup_notify ON user_datas;
CREATE TRIGGER palpo_sync_wakeup_notify
AFTER INSERT OR UPDATE OR DELETE ON user_datas
FOR EACH STATEMENT EXECUTE FUNCTION palpo_notify_sync_wakeup();

DROP TRIGGER IF EXISTS palpo_sync_wakeup_notify ON user_profile_changes;
CREATE TRIGGER palpo_sync_wakeup_notify
AFTER INSERT OR UPDATE OR DELETE ON user_profile_changes
FOR EACH STATEMENT EXECUTE FUNCTION palpo_notify_sync_wakeup();
