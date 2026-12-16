DROP TRIGGER palpo_auth_change ON user_devices;
DROP TRIGGER palpo_auth_change ON user_access_tokens;
DROP TRIGGER palpo_auth_change ON users;
DROP TRIGGER palpo_auth_change ON appservice_registrations;
DROP FUNCTION palpo_notify_auth_change();
