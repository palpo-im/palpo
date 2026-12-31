-- Keep started_at stable across automatic retries for backlog diagnostics.
ALTER TABLE media_deletions
    ADD COLUMN retry_after BIGINT,
    ADD COLUMN retry_active BOOLEAN NOT NULL DEFAULT FALSE;

CREATE INDEX media_deletions_retry_order
    ON media_deletions (COALESCE(retry_after, started_at), origin_server, media_id);
