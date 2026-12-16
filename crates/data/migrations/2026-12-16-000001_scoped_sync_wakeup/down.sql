CREATE OR REPLACE FUNCTION palpo_notify_changed_sync_rows() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (SELECT FROM changed_rows) THEN
        PERFORM pg_notify('palpo_sync_wakeup', TG_TABLE_NAME);
    END IF;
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
            REFERENCING NEW TABLE AS changed_rows
            FOR EACH STATEMENT EXECUTE FUNCTION palpo_notify_changed_sync_rows()', watched);
    END LOOP;
END;
$$;
