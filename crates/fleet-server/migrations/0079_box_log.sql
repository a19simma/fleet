CREATE TABLE box_log (
    id bigserial PRIMARY KEY,
    owner_user_id bigint NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    box_name text NOT NULL,
    job_id text REFERENCES jobs (job_id) ON DELETE CASCADE,
    unit smallint NOT NULL,
    level smallint NOT NULL,
    line text NOT NULL,
    bytes integer NOT NULL,
    logged_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX box_log_box_idx ON box_log (owner_user_id, box_name, id);

CREATE INDEX box_log_job_idx ON box_log (job_id) WHERE job_id IS NOT NULL;

CREATE INDEX box_log_age_idx ON box_log (logged_at) WHERE job_id IS NULL;
