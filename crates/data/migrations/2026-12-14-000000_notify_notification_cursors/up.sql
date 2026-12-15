CREATE TRIGGER palpo_sync_wakeup_insert AFTER INSERT ON event_receipts_notification_cursors
REFERENCING NEW TABLE AS changed_rows
FOR EACH STATEMENT EXECUTE FUNCTION palpo_notify_changed_sync_rows();

CREATE TRIGGER palpo_sync_wakeup_update AFTER UPDATE ON event_receipts_notification_cursors
REFERENCING NEW TABLE AS changed_rows
FOR EACH STATEMENT EXECUTE FUNCTION palpo_notify_changed_sync_rows();

CREATE TRIGGER palpo_sync_wakeup_delete AFTER DELETE ON event_receipts_notification_cursors
REFERENCING OLD TABLE AS changed_rows
FOR EACH STATEMENT EXECUTE FUNCTION palpo_notify_changed_sync_rows();
