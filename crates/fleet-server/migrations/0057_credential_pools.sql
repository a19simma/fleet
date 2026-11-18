ALTER TABLE credentials ADD COLUMN label text NOT NULL DEFAULT 'default'
    CONSTRAINT credentials_label_check CHECK (octet_length(label) BETWEEN 1 AND 64);
ALTER TABLE credentials ADD COLUMN priority smallint NOT NULL DEFAULT 100;
ALTER TABLE credentials ADD COLUMN last_picked_at timestamptz;

ALTER TABLE credentials DROP CONSTRAINT credentials_user_kind_host_key;
ALTER TABLE credentials ADD CONSTRAINT credentials_user_kind_host_key UNIQUE (user_id, kind, host, label);

CREATE TABLE credential_pools (
    user_id bigint NOT NULL REFERENCES users (id),
    kind text NOT NULL CONSTRAINT credential_pools_kind_check CHECK (kind IN (
        'anthropic_api_key',
        'claude_subscription_token',
        'codex_api_key',
        'kimi_membership_key',
        'kimi_platform_key'
    )),
    PRIMARY KEY (user_id, kind)
);

INSERT INTO credential_pools (user_id, kind)
SELECT DISTINCT user_id, kind FROM credentials
WHERE tombstoned_at IS NULL
  AND kind IN (
        'anthropic_api_key',
        'claude_subscription_token',
        'codex_api_key',
        'kimi_membership_key',
        'kimi_platform_key'
  );

CREATE TABLE credential_limits (
    credential_id bigint NOT NULL REFERENCES credentials (id) ON DELETE CASCADE,
    "window" text NOT NULL CONSTRAINT credential_limits_window_check CHECK ("window" IN (
        'five_hour', 'seven_day', 'seven_day_opus', 'seven_day_sonnet', 'requests', 'tokens',
        'input_tokens', 'output_tokens', 'primary', 'secondary', 'balance', 'unknown'
    )),
    status text NOT NULL CONSTRAINT credential_limits_status_check CHECK (status IN (
        'ok', 'warning', 'exhausted', 'disabled'
    )),
    remaining bigint CONSTRAINT credential_limits_remaining_check CHECK (remaining >= 0),
    "limit" bigint CONSTRAINT credential_limits_limit_check CHECK ("limit" >= 0),
    utilization smallint CONSTRAINT credential_limits_utilization_check CHECK (utilization BETWEEN 0 AND 10000),
    reset_at timestamptz,
    observed_at timestamptz NOT NULL,
    source text NOT NULL CONSTRAINT credential_limits_source_check CHECK (source IN (
        'header', 'cli_event', 'error_body', 'probe', 'manual'
    )),
    reason text NOT NULL CONSTRAINT credential_limits_reason_check CHECK (reason IN (
        'rate_limited', 'usage_limit', 'spend_limit', 'insufficient_quota', 'auth_failed', 'cooldown', 'none'
    )),
    PRIMARY KEY (credential_id, "window")
);

CREATE TABLE credential_limit_events (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    credential_id bigint NOT NULL,
    job_id text,
    "window" text NOT NULL CONSTRAINT credential_limit_events_window_check CHECK ("window" IN (
        'five_hour', 'seven_day', 'seven_day_opus', 'seven_day_sonnet', 'requests', 'tokens',
        'input_tokens', 'output_tokens', 'primary', 'secondary', 'balance', 'unknown'
    )),
    status text NOT NULL CONSTRAINT credential_limit_events_status_check CHECK (status IN (
        'ok', 'warning', 'exhausted', 'disabled'
    )),
    remaining bigint CONSTRAINT credential_limit_events_remaining_check CHECK (remaining >= 0),
    "limit" bigint CONSTRAINT credential_limit_events_limit_check CHECK ("limit" >= 0),
    utilization smallint CONSTRAINT credential_limit_events_utilization_check CHECK (utilization BETWEEN 0 AND 10000),
    reset_at timestamptz,
    observed_at timestamptz NOT NULL,
    source text NOT NULL CONSTRAINT credential_limit_events_source_check CHECK (source IN (
        'header', 'cli_event', 'error_body', 'probe', 'manual'
    )),
    reason text NOT NULL CONSTRAINT credential_limit_events_reason_check CHECK (reason IN (
        'rate_limited', 'usage_limit', 'spend_limit', 'insufficient_quota', 'auth_failed', 'cooldown', 'none'
    )),
    recorded_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX credential_limit_events_credential_idx ON credential_limit_events (credential_id, recorded_at);
CREATE INDEX credential_limit_events_recorded_idx ON credential_limit_events (recorded_at);

CREATE FUNCTION credential_limit_events_insert_only() RETURNS trigger
    LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'credential_limit_events is insert-only' USING ERRCODE = 'restrict_violation';
END;
$$;

CREATE TRIGGER credential_limit_events_insert_only
    BEFORE UPDATE OR DELETE ON credential_limit_events
    FOR EACH ROW EXECUTE FUNCTION credential_limit_events_insert_only();

CREATE TRIGGER credential_limit_events_no_truncate
    BEFORE TRUNCATE ON credential_limit_events
    FOR EACH STATEMENT EXECUTE FUNCTION credential_limit_events_insert_only();

CREATE TABLE job_credential_pick (
    job_id text NOT NULL REFERENCES jobs (job_id) ON DELETE CASCADE,
    attempt integer NOT NULL CONSTRAINT job_credential_pick_attempt_check CHECK (attempt >= 0),
    kind text NOT NULL CONSTRAINT job_credential_pick_kind_check CHECK (kind IN (
        'anthropic_api_key',
        'claude_subscription_token',
        'codex_api_key',
        'kimi_membership_key',
        'kimi_platform_key'
    )),
    credential_id bigint NOT NULL REFERENCES credentials (id) ON DELETE CASCADE,
    picked_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (job_id, attempt, kind)
);

CREATE INDEX job_credential_pick_credential_idx ON job_credential_pick (credential_id);

ALTER TABLE jobs ADD COLUMN not_before timestamptz;
ALTER TABLE jobs ADD COLUMN credential_requeues smallint NOT NULL DEFAULT 0
    CONSTRAINT jobs_credential_requeues_check CHECK (credential_requeues >= 0);
