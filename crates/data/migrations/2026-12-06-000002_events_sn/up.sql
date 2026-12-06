CREATE INDEX CONCURRENTLY IF NOT EXISTS events_sn_idx
    ON events USING btree (sn);
