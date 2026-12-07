CREATE TABLE outgoing_destination_leases (
    destination_key TEXT PRIMARY KEY,
    owner_id TEXT NOT NULL,
    lease_token TEXT NOT NULL,
    lease_until BIGINT NOT NULL,
    retry_count INTEGER NOT NULL DEFAULT 0,
    last_failed_at BIGINT,
    updated_at BIGINT NOT NULL
);

CREATE INDEX outgoing_destination_leases_lease_until_idx
    ON outgoing_destination_leases (lease_until);

CREATE INDEX outgoing_destination_leases_last_failed_at_idx
    ON outgoing_destination_leases (last_failed_at);
