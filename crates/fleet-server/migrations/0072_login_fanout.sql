CREATE TABLE login_fanout (
    owner_id bigint NOT NULL REFERENCES users (id),
    login_name text NOT NULL CONSTRAINT login_fanout_login_name_check CHECK (login_name ~ '^[a-z0-9][a-z0-9-]{0,31}$'),
    login_box_id bigint NOT NULL REFERENCES managed_box (id),
    mode text NOT NULL CONSTRAINT login_fanout_mode_check CHECK (mode IN ('setup_token', 'interactive_fanout')),
    expires_at timestamptz,
    derive_failures smallint NOT NULL DEFAULT 0 CONSTRAINT login_fanout_derive_failures_check CHECK (derive_failures >= 0),
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (owner_id, login_name)
);

CREATE INDEX login_fanout_login_box_idx ON login_fanout (login_box_id);

CREATE TABLE login_fanout_target (
    owner_id bigint NOT NULL,
    login_name text NOT NULL,
    box_id bigint NOT NULL REFERENCES managed_box (id),
    expires_at timestamptz NOT NULL,
    pushed_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (owner_id, login_name, box_id),
    FOREIGN KEY (owner_id, login_name) REFERENCES login_fanout (owner_id, login_name) ON DELETE CASCADE
);

CREATE INDEX login_fanout_target_box_idx ON login_fanout_target (box_id);
