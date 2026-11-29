ALTER TABLE credentials DROP CONSTRAINT credentials_login_state_check;
ALTER TABLE credentials ADD CONSTRAINT credentials_login_state_check
    CHECK (login_state IN ('pending', 'ready', 'auth_failed', 'unreadable'));
