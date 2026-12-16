-- Transition tables keep bulk writes and empty updates cheap. On UPDATE both
-- owners matter, e.g. a device's old one-time-key count may have decreased.
CREATE OR REPLACE FUNCTION palpo_notify_changed_sync_rows() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    changes text := 'SELECT * FROM changed_rows';
    targets text;
    target text;
    n integer := 0;
BEGIN
    IF NOT EXISTS (SELECT FROM changed_rows) THEN
        RETURN NULL;
    END IF;
    IF TG_OP = 'UPDATE' THEN
        changes := changes || ' UNION ALL SELECT * FROM old_rows';
    END IF;
    CASE
        WHEN TG_TABLE_NAME IN ('event_points', 'event_stickies', 'room_typings') THEN
            targets := 'SELECT room_id FROM changes';
        WHEN TG_TABLE_NAME = 'event_receipts' THEN
            targets := 'SELECT CASE WHEN ty = ''m.read.private'' THEN user_id ELSE room_id END FROM changes';
        WHEN TG_TABLE_NAME = 'room_users' THEN
            targets := 'SELECT room_id FROM changes UNION ALL SELECT user_id FROM changes';
        WHEN TG_TABLE_NAME = 'room_invite_admissions' THEN
            targets := 'SELECT ru.user_id FROM changes c JOIN room_users ru ON ru.id = c.room_user_id';
        WHEN TG_TABLE_NAME IN ('user_presences', 'e2e_key_change_history', 'user_profile_changes') THEN
            targets := 'SELECT user_id FROM changes UNION ALL SELECT room_id FROM (
                SELECT DISTINCT ON (user_id, room_id) room_id, membership
                FROM room_users WHERE user_id IN (SELECT user_id FROM changes)
                ORDER BY user_id, room_id, id DESC
            ) m WHERE membership = ''join''';
        ELSE
            targets := 'SELECT user_id FROM changes';
    END CASE;
    FOR target IN EXECUTE 'WITH changes AS NOT MATERIALIZED (' || changes || ')
        SELECT DISTINCT id FROM (' || targets || ') scopes(id) LIMIT 129'
    LOOP
        IF TG_TABLE_NAME = 'user_profile_changes' THEN
            target := 'profile:' || target;
        END IF;
        n := n + 1;
        IF target IS NULL OR octet_length(target) >= 8000 OR n > 128 THEN
            PERFORM pg_notify('palpo_sync_wakeup', TG_TABLE_NAME);
            EXIT;
        END IF;
        PERFORM pg_notify('palpo_sync_wakeup', target);
    END LOOP;
    RETURN NULL;
END;
$$;

DO $$
DECLARE
    watched text;
BEGIN
    FOREACH watched IN ARRAY ARRAY[
        'event_points',
        'event_stickies',
        'room_users',
        'room_invite_admissions',
        'event_receipts',
        'room_typings',
        'user_presences',
        'device_inboxes',
        'e2e_key_change_history',
        'e2e_one_time_keys',
        'e2e_fallback_keys',
        'user_peeks',
        'user_datas',
        'user_profile_changes', 'event_receipts_notification_cursors'
    ] LOOP
        EXECUTE format('DROP TRIGGER palpo_sync_wakeup_update ON %I', watched);
        EXECUTE format('CREATE TRIGGER palpo_sync_wakeup_update AFTER UPDATE ON %I
            REFERENCING OLD TABLE AS old_rows NEW TABLE AS changed_rows
            FOR EACH STATEMENT EXECUTE FUNCTION palpo_notify_changed_sync_rows()', watched);
    END LOOP;
END;
$$;
