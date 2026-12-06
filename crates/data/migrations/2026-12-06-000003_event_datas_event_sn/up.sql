CREATE INDEX CONCURRENTLY IF NOT EXISTS event_datas_event_sn_idx
    ON event_datas USING btree (event_sn);
