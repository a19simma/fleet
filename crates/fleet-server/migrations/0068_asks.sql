CREATE TABLE ask (
    seq bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    ask_id text NOT NULL UNIQUE,
    job_id text NOT NULL REFERENCES jobs (job_id) ON DELETE CASCADE,
    attempt integer NOT NULL,
    user_id bigint NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    kind text NOT NULL CHECK (kind IN ('decision', 'plan')),
    state text NOT NULL DEFAULT 'open'
        CHECK (state IN ('open', 'rerolling', 'answered', 'dismissed', 'expired', 'cancelled')),
    version integer NOT NULL DEFAULT 1 CHECK (version >= 1),
    reroll_count integer NOT NULL DEFAULT 0 CHECK (reroll_count >= 0),
    parent_ask_id text REFERENCES ask (ask_id) ON DELETE CASCADE,
    decision_key text,
    title text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    expires_at timestamptz NOT NULL,
    answered_at timestamptz,
    held_until timestamptz,
    decided_by text CHECK (decided_by IN ('user', 'agent')),
    CONSTRAINT ask_child_is_decision CHECK (parent_ask_id IS NULL OR kind = 'decision')
);

CREATE INDEX ask_user_seq_idx ON ask (user_id, seq DESC);
CREATE INDEX ask_job_idx ON ask (job_id);
CREATE INDEX ask_parent_idx ON ask (parent_ask_id) WHERE parent_ask_id IS NOT NULL;
CREATE INDEX ask_live_expiry_idx ON ask (expires_at) WHERE state IN ('open', 'rerolling');

CREATE TABLE ask_version (
    ask_id text NOT NULL REFERENCES ask (ask_id) ON DELETE CASCADE,
    version integer NOT NULL CHECK (version >= 1),
    job_id text NOT NULL,
    idempotency_key text,
    spec_json text NOT NULL,
    outcome_json text,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (ask_id, version)
);

CREATE UNIQUE INDEX ask_version_idempotency_idx ON ask_version (job_id, idempotency_key)
    WHERE idempotency_key IS NOT NULL;
CREATE INDEX ask_version_job_created_idx ON ask_version (job_id, created_at DESC);

CREATE TABLE ask_image (
    user_id bigint NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    hash text NOT NULL CHECK (hash ~ '^[0-9a-f]{64}$'),
    content bytea NOT NULL,
    mime text NOT NULL CHECK (mime IN ('image/png', 'image/jpeg', 'image/webp')),
    bytes integer NOT NULL CHECK (bytes > 0),
    w integer NOT NULL CHECK (w > 0),
    h integer NOT NULL CHECK (h > 0),
    created_at timestamptz NOT NULL DEFAULT now(),
    ask_id text REFERENCES ask (ask_id) ON DELETE SET NULL,
    PRIMARY KEY (user_id, hash)
);

CREATE TABLE ask_version_image (
    ask_id text NOT NULL,
    version integer NOT NULL,
    hash text NOT NULL,
    alt text NOT NULL,
    PRIMARY KEY (ask_id, version, hash),
    FOREIGN KEY (ask_id, version) REFERENCES ask_version (ask_id, version) ON DELETE CASCADE
);
