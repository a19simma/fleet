CREATE TABLE managed_box (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    owner_user_id bigint NOT NULL REFERENCES users (id),
    name text GENERATED ALWAYS AS ('sbx-' || id::text) STORED NOT NULL,
    pod_name text CONSTRAINT managed_box_pod_name_check CHECK (pod_name ~ '^[a-z0-9]([a-z0-9.-]*[a-z0-9])?$' AND octet_length(pod_name) <= 253),
    pod_uid text CONSTRAINT managed_box_pod_uid_check CHECK (pod_uid ~ '^[0-9A-Za-z-]+$' AND octet_length(pod_uid) <= 64),
    state text NOT NULL DEFAULT 'requested' CONSTRAINT managed_box_state_check CHECK (state IN ('requested', 'creating', 'starting', 'ready', 'draining', 'gone', 'failed_start', 'lost')),
    created_at timestamptz NOT NULL DEFAULT now(),
    ready_at timestamptz,
    last_activity_at timestamptz NOT NULL DEFAULT now(),
    retire_reason text CONSTRAINT managed_box_retire_reason_check CHECK (retire_reason ~ '^[a-z_]+$' AND octet_length(retire_reason) <= 64),
    CONSTRAINT managed_box_name_key UNIQUE (name),
    CONSTRAINT managed_box_name_check CHECK (name ~ '^sbx-[0-9]+$' AND octet_length(name) <= 64)
);

CREATE UNIQUE INDEX managed_box_one_live_per_owner ON managed_box (owner_user_id)
    WHERE state NOT IN ('gone', 'failed_start', 'lost');

CREATE UNIQUE INDEX managed_box_pod_uid_key ON managed_box (pod_uid) WHERE pod_uid IS NOT NULL;

ALTER TABLE box_tokens DROP CONSTRAINT box_tokens_box_name_check;

ALTER TABLE box_tokens ADD CONSTRAINT box_tokens_box_name_check
    CHECK (box_name ~ '^(box|sbx)-[0-9]+$' AND octet_length(box_name) <= 64);

ALTER TABLE box_tokens ADD COLUMN system_issued boolean NOT NULL DEFAULT false;

CREATE TABLE box_enrol_audit (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    outcome text NOT NULL CONSTRAINT box_enrol_audit_outcome_check CHECK (outcome IN ('issued', 'renewed', 'refused')),
    managed_box_id bigint REFERENCES managed_box (id),
    reason text NOT NULL CONSTRAINT box_enrol_audit_reason_check CHECK (reason IN ('first_enrol', 'renewal', 'identity', 'no_such_pod', 'pod_mismatch', 'wrong_state', 'box_token_required', 'box_token_invalid')),
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX box_enrol_audit_box_idx ON box_enrol_audit (managed_box_id, created_at);

CREATE FUNCTION box_enrol_audit_insert_only() RETURNS trigger
    LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'box_enrol_audit is insert-only' USING ERRCODE = 'restrict_violation';
END;
$$;

CREATE TRIGGER box_enrol_audit_insert_only
    BEFORE UPDATE OR DELETE ON box_enrol_audit
    FOR EACH ROW EXECUTE FUNCTION box_enrol_audit_insert_only();

CREATE TRIGGER box_enrol_audit_no_truncate
    BEFORE TRUNCATE ON box_enrol_audit
    FOR EACH STATEMENT EXECUTE FUNCTION box_enrol_audit_insert_only();
