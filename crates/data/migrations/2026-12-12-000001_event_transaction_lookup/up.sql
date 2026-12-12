-- Every new client send checks for an already-published event with no receipt.
-- Keep the index key bounded even for long transaction IDs. The lookup also
-- checks the original ID and the complete scope for exact equality.
CREATE INDEX CONCURRENTLY IF NOT EXISTS event_datas_transaction_lookup_idx
    ON event_datas (room_id, (internal_metadata->>'transaction_user'),
                    md5(internal_metadata->>'transaction_id'))
    WHERE (internal_metadata->>'transaction_id') IS NOT NULL;
