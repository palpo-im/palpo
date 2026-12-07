CREATE INDEX CONCURRENTLY IF NOT EXISTS event_points_event_sn_idx
    ON event_points USING btree (event_sn);
