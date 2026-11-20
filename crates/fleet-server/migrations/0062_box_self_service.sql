CREATE TABLE box_user_audit (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    user_id bigint NOT NULL REFERENCES users (id),
    outcome text NOT NULL CONSTRAINT box_user_audit_outcome_check CHECK (outcome IN ('added', 'already_has_box', 'no_free_slot', 'rate_limited', 'busy', 'failed')),
    managed_box_id bigint REFERENCES managed_box (id),
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX box_user_audit_user_idx ON box_user_audit (user_id, created_at);

CREATE FUNCTION box_user_audit_insert_only() RETURNS trigger
    LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'box_user_audit is insert-only' USING ERRCODE = 'restrict_violation';
END;
$$;

CREATE TRIGGER box_user_audit_insert_only
    BEFORE UPDATE OR DELETE ON box_user_audit
    FOR EACH ROW EXECUTE FUNCTION box_user_audit_insert_only();

CREATE TRIGGER box_user_audit_no_truncate
    BEFORE TRUNCATE ON box_user_audit
    FOR EACH STATEMENT EXECUTE FUNCTION box_user_audit_insert_only();
