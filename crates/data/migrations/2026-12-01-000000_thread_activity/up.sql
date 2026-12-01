-- Keep the thread associated with a publication even after its content is redacted.
CREATE TABLE thread_activity (
    event_id text PRIMARY KEY REFERENCES event_points(event_id) ON DELETE CASCADE,
    room_id text NOT NULL,
    root_id text NOT NULL,
    published_sn bigint NOT NULL UNIQUE,
    direct_reply boolean NOT NULL
);
CREATE INDEX thread_activity_room_position ON thread_activity(room_id, published_sn DESC);
CREATE INDEX thread_activity_root_position ON thread_activity(room_id, root_id, published_sn DESC);

-- Every writer stamps the publication after storing the event JSON in the same
-- transaction. Installing this trigger before backfill also covers rolling upgrades.
CREATE FUNCTION record_thread_activity() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    payload json;
    version text;
    target text;
    direct boolean;
BEGIN
    SELECT d.json_data,r.version INTO payload,version
      FROM event_datas d JOIN rooms r ON r.id=d.room_id WHERE d.event_id=NEW.event_id;
    direct := COALESCE(payload->'content'->'m.relates_to'->>'rel_type'='m.thread', false);
    target := CASE WHEN payload->>'type'='m.room.redaction' THEN
        CASE WHEN version IN ('1','2','3','4','5','6','7','8','9','10') THEN payload->>'redacts'
             ELSE payload->'content'->>'redacts' END
        ELSE payload->'content'->'m.relates_to'->>'event_id' END;
    IF target IS NOT NULL THEN
        INSERT INTO thread_activity(event_id,room_id,root_id,published_sn,direct_reply)
        SELECT NEW.event_id,NEW.room_id,
            CASE WHEN direct THEN t.event_id ELSE COALESCE(parent.root_id,t.thread_id,t.event_id) END,
            NEW.live_published_sn,direct
        FROM event_points t LEFT JOIN thread_activity parent ON parent.event_id=t.event_id
        WHERE t.event_id=target AND t.room_id=NEW.room_id
        ON CONFLICT(event_id) DO NOTHING;
    END IF;
    RETURN NULL;
END;
$$;
CREATE TRIGGER record_thread_activity AFTER INSERT OR UPDATE OF live_published_sn ON event_points
FOR EACH ROW WHEN (NEW.live_published_sn IS NOT NULL) EXECUTE FUNCTION record_thread_activity();

-- event_relations retains direct edges for redacted replies. event_points.thread_id
-- additionally records indirect relations. A root edit/redaction is scoped by room.
WITH edges AS (
    SELECT DISTINCT ON (room_id,child_id) room_id,child_id,event_id,rel_type FROM event_relations
    ORDER BY room_id,child_id,(rel_type='m.thread') DESC NULLS LAST,id
), candidates AS (
    SELECT p.event_id,p.room_id,p.live_published_sn AS sn,p.thread_id,
        COALESCE(rel.event_id, d.json_data->'content'->'m.relates_to'->>'event_id',
                 CASE WHEN d.json_data->>'type'='m.room.redaction' THEN
                   CASE WHEN room.version IN ('1','2','3','4','5','6','7','8','9','10')
                        THEN d.json_data->>'redacts' ELSE d.json_data->'content'->>'redacts' END END) AS target,
        COALESCE(rel.rel_type='m.thread', d.json_data->'content'->'m.relates_to'->>'rel_type'='m.thread',false) AS direct
    FROM event_points p JOIN event_datas d USING(event_id) JOIN rooms room ON room.id=p.room_id
    LEFT JOIN edges rel ON rel.child_id=p.event_id AND rel.room_id=p.room_id
    WHERE p.live_published_sn IS NOT NULL
)
INSERT INTO thread_activity(event_id,room_id,root_id,published_sn,direct_reply)
SELECT c.event_id,c.room_id,
       CASE WHEN c.direct THEN COALESCE(t.event_id,c.thread_id)
            ELSE COALESCE(c.thread_id,t.thread_id,parent.event_id,t.event_id) END,
       c.sn,c.direct
FROM candidates c LEFT JOIN event_points t ON t.event_id=c.target AND t.room_id=c.room_id
LEFT JOIN edges parent ON parent.child_id=t.event_id AND parent.room_id=c.room_id
                      AND parent.rel_type='m.thread'
WHERE c.thread_id IS NOT NULL OR t.event_id IS NOT NULL;
