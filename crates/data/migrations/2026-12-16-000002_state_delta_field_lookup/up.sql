-- CompressedState is persisted in BTreeSet order. Each entry contains an
-- eight-byte big-endian field ID followed by its eight-byte event sequence.
CREATE FUNCTION palpo_delta_field_sn(delta bytea, field_id bigint) RETURNS bigint
LANGUAGE plpgsql IMMUTABLE STRICT PARALLEL SAFE AS $$
DECLARE
    lo integer := 0;
    hi integer := octet_length(delta) / 16;
    mid integer;
    prefix bytea;
    wanted bytea := int8send(field_id);
BEGIN
    WHILE lo < hi LOOP
        mid := lo + (hi - lo) / 2;
        prefix := substring(delta FROM mid * 16 + 1 FOR 8);
        IF prefix < wanted THEN
            lo := mid + 1;
        ELSIF prefix > wanted THEN
            hi := mid;
        ELSE
            RETURN ('x' || encode(substring(delta FROM mid * 16 + 9 FOR 8), 'hex'))::bit(64)::bigint;
        END IF;
    END LOOP;
    RETURN NULL;
END;
$$;
