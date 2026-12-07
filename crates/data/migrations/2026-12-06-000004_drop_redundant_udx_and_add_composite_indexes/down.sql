DROP INDEX IF EXISTS outgoing_requests_pending_pusher_idx;
DROP INDEX IF EXISTS outgoing_requests_pending_appservice_id_idx;
DROP INDEX IF EXISTS outgoing_requests_pending_server_id_idx;
DROP INDEX IF EXISTS room_users_room_user_id_desc_idx;
DROP INDEX IF EXISTS room_users_user_room_id_desc_idx;

CREATE UNIQUE INDEX IF NOT EXISTS media_url_previews_index
    ON media_url_previews USING btree (url, og_title, og_type, og_url, og_description);

ALTER TABLE event_points DROP CONSTRAINT IF EXISTS event_points_udx;
ALTER TABLE event_points ADD CONSTRAINT event_points_udx UNIQUE (event_id, event_sn);

ALTER TABLE event_datas DROP CONSTRAINT IF EXISTS event_datas_udx;
ALTER TABLE event_datas ADD CONSTRAINT event_datas_udx UNIQUE (event_id, event_sn);

ALTER TABLE events DROP CONSTRAINT IF EXISTS events_id_sn_udx;
ALTER TABLE events ADD CONSTRAINT events_id_sn_udx UNIQUE (id, sn);
