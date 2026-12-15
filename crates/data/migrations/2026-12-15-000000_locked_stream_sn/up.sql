CREATE OR REPLACE FUNCTION palpo_locked_stream_sn(
    modes text[],
    keys bigint[],
    seconds int[],
    scopes text[]
) RETURNS bigint
LANGUAGE plpgsql AS $$
DECLARE
    i int;
    sn bigint;
BEGIN
    IF coalesce(array_length(modes, 1), 0) <> coalesce(array_length(keys, 1), 0)
        OR coalesce(array_length(modes, 1), 0) <> coalesce(array_length(seconds, 1), 0)
        OR coalesce(array_length(modes, 1), 0) <> coalesce(array_length(scopes, 1), 0)
    THEN
        RAISE EXCEPTION 'palpo_locked_stream_sn: lock arrays must have equal length';
    END IF;

    FOR i IN 1..coalesce(array_length(modes, 1), 0) LOOP
        IF modes[i] = 'shared_key' THEN
            PERFORM pg_advisory_xact_lock_shared(keys[i]);
        ELSIF modes[i] = 'exclusive_key' THEN
            PERFORM pg_advisory_xact_lock(keys[i]);
        ELSIF modes[i] = 'shared_pair' THEN
            PERFORM pg_advisory_xact_lock_shared(keys[i]::int, seconds[i]);
        ELSIF modes[i] = 'exclusive_pair' THEN
            PERFORM pg_advisory_xact_lock(keys[i]::int, seconds[i]);
        ELSIF modes[i] = 'shared_hash' THEN
            PERFORM pg_advisory_xact_lock_shared(hashtextextended(scopes[i], keys[i]));
        ELSIF modes[i] = 'exclusive_hash' THEN
            PERFORM pg_advisory_xact_lock(hashtextextended(scopes[i], keys[i]));
        ELSE
            RAISE EXCEPTION 'palpo_locked_stream_sn: unknown lock mode %', modes[i];
        END IF;
    END LOOP;

    SELECT last_value INTO sn FROM occur_sn_seq;
    RETURN sn;
END;
$$;
