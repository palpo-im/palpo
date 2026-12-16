-- Changes become visible to other workers at commit. No credential is sent.
CREATE FUNCTION palpo_notify_auth_change() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_notify('palpo_auth_change', TG_TABLE_NAME);
    RETURN NULL;
END;
$$;

CREATE TRIGGER palpo_auth_change AFTER INSERT OR UPDATE OR DELETE ON appservice_registrations
    FOR EACH STATEMENT EXECUTE FUNCTION palpo_notify_auth_change();
CREATE TRIGGER palpo_auth_change AFTER INSERT OR UPDATE OR DELETE ON users
    FOR EACH STATEMENT EXECUTE FUNCTION palpo_notify_auth_change();
CREATE TRIGGER palpo_auth_change AFTER INSERT OR UPDATE OF token, user_id, device_id, expires_at OR DELETE ON user_access_tokens
    FOR EACH STATEMENT EXECUTE FUNCTION palpo_notify_auth_change();
CREATE TRIGGER palpo_auth_change AFTER INSERT OR DELETE OR UPDATE OF user_id, device_id ON user_devices
    FOR EACH STATEMENT EXECUTE FUNCTION palpo_notify_auth_change();
