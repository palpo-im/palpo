CREATE TABLE IF NOT EXISTS server_local_keypairs (
    server_id TEXT PRIMARY KEY,
    version TEXT NOT NULL,
    document TEXT NOT NULL,
    created_at BIGINT NOT NULL
);
