ALTER TABLE api_tokens
    ADD COLUMN origin text NOT NULL DEFAULT 'web' CONSTRAINT api_tokens_origin_check CHECK (origin IN ('web', 'cli_login')),
    ADD COLUMN expires_at timestamptz;

ALTER TABLE api_tokens
    ADD CONSTRAINT api_tokens_expiry_check CHECK (expires_at IS NULL OR expires_at > created_at),
    ADD CONSTRAINT api_tokens_cli_expires_check CHECK (origin = 'web' OR expires_at IS NOT NULL);

CREATE TABLE cli_login_request (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    kind text NOT NULL CONSTRAINT cli_login_request_kind_check CHECK (kind IN ('device', 'loopback')),
    status text NOT NULL DEFAULT 'pending' CONSTRAINT cli_login_request_status_check CHECK (status IN ('pending', 'approved', 'denied', 'redeemed')),
    poll_hash bytea UNIQUE CONSTRAINT cli_login_request_poll_hash_check CHECK (octet_length(poll_hash) = 32),
    sign_in_code_hash bytea UNIQUE CONSTRAINT cli_login_request_code_hash_check CHECK (octet_length(sign_in_code_hash) = 32),
    handle_hash bytea UNIQUE CONSTRAINT cli_login_request_handle_hash_check CHECK (octet_length(handle_hash) = 32),
    auth_code_hash bytea UNIQUE CONSTRAINT cli_login_request_auth_hash_check CHECK (octet_length(auth_code_hash) = 32),
    code_challenge text CONSTRAINT cli_login_request_challenge_check CHECK (code_challenge ~ '^[A-Za-z0-9_-]{43}$'),
    state text CONSTRAINT cli_login_request_state_check CHECK (state ~ '^[A-Za-z0-9_-]{1,128}$'),
    port integer CONSTRAINT cli_login_request_port_check CHECK (port BETWEEN 1024 AND 65535),
    label text NOT NULL DEFAULT '' CONSTRAINT cli_login_request_label_check CHECK (octet_length(label) <= 40),
    client_ip text NOT NULL CONSTRAINT cli_login_request_ip_check CHECK (octet_length(client_ip) BETWEEN 1 AND 64),
    claimed_by bigint REFERENCES users (id) ON DELETE CASCADE,
    user_id bigint REFERENCES users (id) ON DELETE CASCADE,
    interval_secs integer NOT NULL DEFAULT 5 CONSTRAINT cli_login_request_interval_check CHECK (interval_secs BETWEEN 5 AND 60),
    last_polled_at timestamptz,
    created_at timestamptz NOT NULL,
    expires_at timestamptz NOT NULL,
    CONSTRAINT cli_login_request_expiry_check CHECK (expires_at > created_at),
    CONSTRAINT cli_login_request_loopback_shape CHECK (
        kind <> 'loopback' OR (
            handle_hash IS NOT NULL AND code_challenge IS NOT NULL AND state IS NOT NULL
            AND port IS NOT NULL AND poll_hash IS NULL AND sign_in_code_hash IS NULL
        )
    ),
    CONSTRAINT cli_login_request_device_shape CHECK (
        kind <> 'device' OR (
            poll_hash IS NOT NULL AND sign_in_code_hash IS NOT NULL AND code_challenge IS NULL
            AND state IS NULL AND port IS NULL AND auth_code_hash IS NULL
        )
    ),
    CONSTRAINT cli_login_request_user_check CHECK (status = 'pending' OR user_id IS NOT NULL)
);

CREATE INDEX cli_login_request_ip_idx ON cli_login_request (client_ip, status, expires_at);

CREATE INDEX cli_login_request_expires_idx ON cli_login_request (expires_at);

CREATE TABLE cli_login_audit (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    action text NOT NULL CONSTRAINT cli_login_audit_action_check CHECK (action IN ('started', 'approved', 'denied', 'redeemed', 'refused_rate', 'refused_cap', 'bad_verifier')),
    kind text NOT NULL CONSTRAINT cli_login_audit_kind_check CHECK (kind IN ('device', 'loopback')),
    ip text NOT NULL CONSTRAINT cli_login_audit_ip_check CHECK (octet_length(ip) BETWEEN 1 AND 64),
    user_id bigint,
    token_id bigint,
    created_at timestamptz NOT NULL
);

CREATE INDEX cli_login_audit_ip_idx ON cli_login_audit (ip, action, created_at);

CREATE FUNCTION cli_login_audit_insert_only() RETURNS trigger
    LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'cli_login_audit is insert-only' USING ERRCODE = 'restrict_violation';
END;
$$;

CREATE TRIGGER cli_login_audit_insert_only
    BEFORE UPDATE OR DELETE ON cli_login_audit
    FOR EACH ROW EXECUTE FUNCTION cli_login_audit_insert_only();

CREATE TRIGGER cli_login_audit_no_truncate
    BEFORE TRUNCATE ON cli_login_audit
    FOR EACH STATEMENT EXECUTE FUNCTION cli_login_audit_insert_only();

CREATE TABLE cli_login_code_failure (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    user_id bigint NOT NULL,
    created_at timestamptz NOT NULL
);

CREATE INDEX cli_login_code_failure_user_idx ON cli_login_code_failure (user_id, created_at);

CREATE INDEX cli_login_code_failure_time_idx ON cli_login_code_failure (created_at);
