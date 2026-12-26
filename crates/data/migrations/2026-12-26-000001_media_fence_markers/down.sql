ALTER TABLE media_upload_reservations
    DROP COLUMN publishing_since,
    DROP COLUMN publishing_token;
DROP TABLE media_thumbnail_publications;
DROP TABLE media_deletions;
