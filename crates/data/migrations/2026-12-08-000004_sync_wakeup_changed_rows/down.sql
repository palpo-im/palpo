DO $$
DECLARE
    watched text;
    op text;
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
        'user_profile_changes'
    ] LOOP
        FOREACH op IN ARRAY ARRAY['INSERT', 'UPDATE', 'DELETE'] LOOP
            EXECUTE format('DROP TRIGGER %I ON %I', 'palpo_sync_wakeup_' || lower(op), watched);
        END LOOP;
        EXECUTE format(
            'CREATE TRIGGER palpo_sync_wakeup_notify AFTER INSERT OR UPDATE OR DELETE ON %I
             FOR EACH STATEMENT EXECUTE FUNCTION palpo_notify_sync_wakeup()', watched
        );
    END LOOP;
END;
$$;

DROP FUNCTION palpo_notify_changed_sync_rows();
