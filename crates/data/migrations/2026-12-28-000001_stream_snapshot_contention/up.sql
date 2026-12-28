-- Keep the original blocking implementation for single locks and as a
-- starvation bound. All attempts share the caller's statement timeout.
ALTER FUNCTION palpo_locked_stream_sn(text[], bigint[], int[], text[])
    RENAME TO palpo_blocking_stream_sn;

CREATE FUNCTION palpo_locked_stream_sn(
    modes text[], keys bigint[], seconds int[], scopes text[]
) RETURNS bigint
LANGUAGE plpgsql AS $$
DECLARE
    n int := cardinality(modes);
    busy int;
    acquired boolean;
    sn bigint;
BEGIN
    IF n IS NULL OR n <= 1 OR n IS DISTINCT FROM cardinality(keys)
        OR n IS DISTINCT FROM cardinality(seconds) OR n IS DISTINCT FROM cardinality(scopes)
    THEN
        RETURN palpo_blocking_stream_sn(modes, keys, seconds, scopes);
    END IF;

    FOR attempt IN 1..3 LOOP
        BEGIN
            FOR i IN 1..n LOOP
                acquired := CASE modes[i]
                    WHEN 'shared_key' THEN pg_try_advisory_xact_lock_shared(keys[i])
                    WHEN 'exclusive_key' THEN pg_try_advisory_xact_lock(keys[i])
                    WHEN 'shared_pair' THEN pg_try_advisory_xact_lock_shared(keys[i]::int, seconds[i])
                    WHEN 'exclusive_pair' THEN pg_try_advisory_xact_lock(keys[i]::int, seconds[i])
                    WHEN 'shared_hash' THEN pg_try_advisory_xact_lock_shared(hashtextextended(scopes[i], keys[i]))
                    WHEN 'exclusive_hash' THEN pg_try_advisory_xact_lock(hashtextextended(scopes[i], keys[i]))
                END;
                IF acquired IS NULL THEN
                    RAISE EXCEPTION 'palpo_locked_stream_sn: invalid lock at %', i;
                END IF;
                IF NOT acquired THEN
                    busy := i;
                    RAISE SQLSTATE 'P0101';
                END IF;
            END LOOP;
            -- Only a complete, simultaneously held set can produce a cursor.
            SELECT last_value INTO sn FROM occur_sn_seq;
            RETURN sn;
        EXCEPTION WHEN SQLSTATE 'P0101' THEN
            -- Rolling back this subtransaction releases the entire prefix.
            NULL;
        END;

        BEGIN
            -- Queue for the contested lock alone. Discard its cursor and
            -- release it before restarting in the original lock order.
            PERFORM palpo_blocking_stream_sn(modes[busy:busy], keys[busy:busy],
                                             seconds[busy:busy], scopes[busy:busy]);
            RAISE SQLSTATE 'P0102';
        EXCEPTION WHEN SQLSTATE 'P0102' THEN
            NULL;
        END;
    END LOOP;
    RETURN palpo_blocking_stream_sn(modes, keys, seconds, scopes);
END;
$$;
