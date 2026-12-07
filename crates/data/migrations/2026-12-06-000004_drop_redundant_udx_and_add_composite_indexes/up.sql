-- Drop redundant secondary UNIQUE constraints/indexes whose leading column is
-- already UNIQUE/PRIMARY KEY and never targeted as a composite ON CONFLICT key:
-- - events(id) is PRIMARY KEY and events(sn) has events_sn_idx.
-- - event_datas(event_id) is PRIMARY KEY and event_datas(event_sn) has event_datas_event_sn_idx.
-- - event_points(event_id) is PRIMARY KEY and event_points(event_sn) has event_points_event_sn_idx.
-- - media_url_previews(url) has CONSTRAINT media_url_previews_ukey UNIQUE (url),
--   which backs set_url_preview ON CONFLICT (url) without btree row-size limits on og_description.
ALTER TABLE events DROP CONSTRAINT IF EXISTS events_id_sn_udx;
ALTER TABLE event_datas DROP CONSTRAINT IF EXISTS event_datas_udx;
ALTER TABLE event_points DROP CONSTRAINT IF EXISTS event_points_udx;
DROP INDEX IF EXISTS media_url_previews_index;

-- Composite membership lookup indexes ordered by latest id DESC.
CREATE INDEX IF NOT EXISTS room_users_user_room_id_desc_idx
    ON room_users USING btree (user_id, room_id, id DESC);
CREATE INDEX IF NOT EXISTS room_users_room_user_id_desc_idx
    ON room_users USING btree (room_id, user_id, id DESC);

-- Partial composite indexes for active (state = 'pending') outgoing request dispatch and retry updates.
CREATE INDEX IF NOT EXISTS outgoing_requests_pending_server_id_idx
    ON outgoing_requests USING btree (kind, server_id, id)
    WHERE state = 'pending';
CREATE INDEX IF NOT EXISTS outgoing_requests_pending_appservice_id_idx
    ON outgoing_requests USING btree (kind, appservice_id, id)
    WHERE state = 'pending';
CREATE INDEX IF NOT EXISTS outgoing_requests_pending_pusher_idx
    ON outgoing_requests USING btree (kind, user_id, pushkey, id)
    WHERE state = 'pending';
