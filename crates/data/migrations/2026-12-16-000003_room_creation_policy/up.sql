CREATE TABLE room_creation_policy (
    singleton BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (singleton),
    private_only BOOLEAN,
    revision BIGINT NOT NULL DEFAULT 0
);
INSERT INTO room_creation_policy DEFAULT VALUES;
