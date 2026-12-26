DROP INDEX media_deletions_retry_order;
ALTER TABLE media_deletions DROP COLUMN retry_active, DROP COLUMN retry_after;
