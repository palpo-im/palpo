DROP TRIGGER IF EXISTS palpo_sync_wakeup_notify ON event_receipts_notification_cursors;
CREATE TRIGGER palpo_sync_wakeup_notify
AFTER INSERT OR UPDATE OR DELETE ON event_receipts_notification_cursors
FOR EACH STATEMENT EXECUTE FUNCTION palpo_notify_sync_wakeup();
