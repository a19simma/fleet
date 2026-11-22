CREATE TABLE own_box (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    owner_user_id bigint NOT NULL REFERENCES users (id),
    name text GENERATED ALWAYS AS ('own-' || id::text) STORED NOT NULL,
    label text NOT NULL DEFAULT '' CONSTRAINT own_box_label_check CHECK (char_length(label) <= 64),
    state text NOT NULL DEFAULT 'pending' CONSTRAINT own_box_state_check CHECK (state IN ('pending', 'enrolled', 'revoked')),
    code_hash bytea CONSTRAINT own_box_code_hash_check CHECK (octet_length(code_hash) = 32),
    code_expires_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now(),
    enrolled_at timestamptz,
    CONSTRAINT own_box_name_key UNIQUE (name),
    CONSTRAINT own_box_name_check CHECK (name ~ '^own-[0-9]+$' AND octet_length(name) <= 64),
    CONSTRAINT own_box_pending_code_check CHECK (state <> 'pending' OR (code_hash IS NOT NULL AND code_expires_at IS NOT NULL))
);

CREATE UNIQUE INDEX own_box_code_hash_key ON own_box (code_hash) WHERE code_hash IS NOT NULL;

CREATE INDEX own_box_owner_idx ON own_box (owner_user_id);

ALTER TABLE box_tokens DROP CONSTRAINT box_tokens_box_name_check;

ALTER TABLE box_tokens ADD CONSTRAINT box_tokens_box_name_check
    CHECK (box_name ~ '^(box|sbx|own)-[0-9]+$' AND octet_length(box_name) <= 64);

ALTER TABLE credentials ADD COLUMN login_box text
    CONSTRAINT credentials_login_box_check CHECK (login_box ~ '^(sbx|own)-[0-9]+$' AND octet_length(login_box) <= 64);
