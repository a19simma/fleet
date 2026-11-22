ALTER TABLE managed_box DROP CONSTRAINT managed_box_state_check;

ALTER TABLE managed_box ADD CONSTRAINT managed_box_state_check
    CHECK (state IN ('requested', 'creating', 'starting', 'ready', 'draining', 'paused', 'gone', 'failed_start', 'lost'));

ALTER TABLE managed_box ADD COLUMN pause_deadline_at timestamptz;

CREATE TABLE owner_volume (
    owner_user_id bigint PRIMARY KEY REFERENCES users (id),
    scratch_expires_at timestamptz,
    home_expires_at timestamptz,
    paused_at timestamptz
);

CREATE INDEX owner_volume_scratch_expiry_idx ON owner_volume (scratch_expires_at) WHERE scratch_expires_at IS NOT NULL;

CREATE INDEX owner_volume_home_expiry_idx ON owner_volume (home_expires_at) WHERE home_expires_at IS NOT NULL;

ALTER TABLE jobs
    ADD COLUMN checkpoint_branch text CONSTRAINT jobs_checkpoint_branch_check CHECK (checkpoint_branch ~ '^[A-Za-z0-9._/-]{1,200}$'),
    ADD COLUMN checkpoint_sha text CONSTRAINT jobs_checkpoint_sha_check CHECK (checkpoint_sha ~ '^([0-9a-f]{40}|[0-9a-f]{64})$'),
    ADD COLUMN checkpoint_acked_at timestamptz,
    ADD COLUMN claude_session_id text CONSTRAINT jobs_claude_session_id_check CHECK (claude_session_id ~ '^[A-Za-z0-9-]{1,64}$'),
    ADD COLUMN checkpoint_missing boolean NOT NULL DEFAULT false,
    ADD CONSTRAINT jobs_checkpoint_group_check CHECK (
        (checkpoint_branch IS NULL) = (checkpoint_sha IS NULL)
        AND (checkpoint_branch IS NULL) = (checkpoint_acked_at IS NULL)
    );
