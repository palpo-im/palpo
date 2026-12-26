-- Media deletion marker. Written in a short fenced transaction before a
-- deletion removes objects from storage, and removed together with the media's
-- metadata once storage is clean. Publications check it inside the media fence,
-- so the fence no longer has to stay open across object-storage I/O.
CREATE TABLE media_deletions (
    origin_server TEXT NOT NULL,
    media_id TEXT NOT NULL,
    started_at BIGINT NOT NULL,
    attempt_id TEXT NOT NULL,
    PRIMARY KEY (origin_server, media_id)
);

-- A write may outlive a complete deletion, even for remote thumbnails
-- without local originals. Starting a deletion revokes all outstanding IDs.
CREATE TABLE media_thumbnail_publications (
    origin_server TEXT NOT NULL,
    media_id TEXT NOT NULL,
    thumbnail_id BIGINT NOT NULL,
    PRIMARY KEY (origin_server, media_id, thumbnail_id)
);

-- Exclusive claim on a reserved upload while its object is written outside the
-- media fence. A claim older than the publication lease is treated as abandoned.
ALTER TABLE media_upload_reservations
    ADD COLUMN publishing_token TEXT,
    ADD COLUMN publishing_since BIGINT;
