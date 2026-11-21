CREATE TABLE shell_session (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    user_id bigint NOT NULL REFERENCES users (id),
    managed_box_id bigint NOT NULL REFERENCES managed_box (id),
    target_kind text NOT NULL CONSTRAINT shell_session_target_kind_check CHECK (target_kind IN ('box', 'job')),
    job_id text CONSTRAINT shell_session_job_id_check CHECK (octet_length(job_id) <= 64),
    client_kind text NOT NULL CONSTRAINT shell_session_client_kind_check CHECK (client_kind ~ '^[a-z0-9][a-z0-9._-]{0,31}$'),
    admin_override boolean NOT NULL,
    started_at timestamptz NOT NULL DEFAULT now(),
    ended_at timestamptz,
    end_reason text CONSTRAINT shell_session_end_reason_check CHECK (end_reason IN ('exited', 'client_closed', 'idle', 'hard_limit', 'box_gone', 'pairing_expired', 'refused', 'server_stopped')),
    bytes_to_box bigint NOT NULL DEFAULT 0 CONSTRAINT shell_session_bytes_to_box_check CHECK (bytes_to_box >= 0),
    bytes_from_box bigint NOT NULL DEFAULT 0 CONSTRAINT shell_session_bytes_from_box_check CHECK (bytes_from_box >= 0),
    CONSTRAINT shell_session_target_job_check CHECK ((target_kind = 'job') = (job_id IS NOT NULL)),
    CONSTRAINT shell_session_end_check CHECK ((ended_at IS NULL) = (end_reason IS NULL))
);

CREATE INDEX shell_session_user_idx ON shell_session (user_id, started_at);

CREATE INDEX shell_session_box_idx ON shell_session (managed_box_id, started_at);

CREATE FUNCTION shell_session_guard() RETURNS trigger
    LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'UPDATE'
        AND OLD.ended_at IS NULL
        AND NEW.id = OLD.id
        AND NEW.user_id = OLD.user_id
        AND NEW.managed_box_id = OLD.managed_box_id
        AND NEW.target_kind = OLD.target_kind
        AND NEW.job_id IS NOT DISTINCT FROM OLD.job_id
        AND NEW.client_kind = OLD.client_kind
        AND NEW.admin_override = OLD.admin_override
        AND NEW.started_at = OLD.started_at THEN
        RETURN NEW;
    END IF;
    RAISE EXCEPTION 'shell_session rows are closed once and never deleted' USING ERRCODE = 'restrict_violation';
END;
$$;

CREATE TRIGGER shell_session_guard
    BEFORE UPDATE OR DELETE ON shell_session
    FOR EACH ROW EXECUTE FUNCTION shell_session_guard();

CREATE TRIGGER shell_session_no_truncate
    BEFORE TRUNCATE ON shell_session
    FOR EACH STATEMENT EXECUTE FUNCTION shell_session_guard();
