DROP FUNCTION palpo_locked_stream_sn(text[], bigint[], int[], text[]);
ALTER FUNCTION palpo_blocking_stream_sn(text[], bigint[], int[], text[])
    RENAME TO palpo_locked_stream_sn;
