CREATE OR REPLACE FUNCTION credential_limit_events_insert_only() RETURNS trigger
    LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' AND TG_LEVEL = 'ROW' THEN
        IF OLD.job_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM jobs WHERE job_id = OLD.job_id) THEN
            RETURN OLD;
        END IF;
    END IF;
    RAISE EXCEPTION 'credential_limit_events is insert-only' USING ERRCODE = 'restrict_violation';
END;
$$;

CREATE INDEX credential_limit_events_job_idx ON credential_limit_events (job_id) WHERE job_id IS NOT NULL;
