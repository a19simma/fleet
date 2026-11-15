CREATE TABLE platform_layer_versions (
    version integer PRIMARY KEY CONSTRAINT platform_layer_versions_version_check CHECK (version > 0),
    text text NOT NULL CONSTRAINT platform_layer_versions_text_check CHECK (octet_length(text) <= 65536),
    hash text NOT NULL CONSTRAINT platform_layer_versions_hash_check CHECK (hash ~ '^[0-9a-f]{64}$'),
    created_by bigint NOT NULL REFERENCES users (id),
    created_at timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT platform_layer_versions_hash_matches CHECK (hash = encode(sha256(convert_to(text, 'UTF8')), 'hex'))
);

CREATE TABLE box_layer_versions (
    user_id bigint NOT NULL REFERENCES users (id),
    box_name text NOT NULL CONSTRAINT box_layer_versions_box_name_check CHECK (box_name ~ '^box-[0-9]+$' AND octet_length(box_name) <= 64),
    version integer NOT NULL CONSTRAINT box_layer_versions_version_check CHECK (version > 0),
    mode text NOT NULL CONSTRAINT box_layer_versions_mode_check CHECK (mode IN ('append', 'replace')),
    text text NOT NULL CONSTRAINT box_layer_versions_text_check CHECK (octet_length(text) <= 65536),
    hash text NOT NULL CONSTRAINT box_layer_versions_hash_check CHECK (hash ~ '^[0-9a-f]{64}$'),
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, box_name, version),
    CONSTRAINT box_layer_versions_hash_matches CHECK (hash = encode(sha256(convert_to(text, 'UTF8')), 'hex'))
);

ALTER TABLE jobs
    ADD COLUMN platform_layer_version integer,
    ADD COLUMN platform_layer_hash text,
    ADD COLUMN platform_off boolean NOT NULL DEFAULT false,
    ADD COLUMN box_layer_version integer,
    ADD COLUMN box_layer_hash text,
    ADD COLUMN box_layer_mismatch boolean NOT NULL DEFAULT false,
    ADD CONSTRAINT jobs_platform_layer_pin_together CHECK (
        (platform_layer_version IS NULL) = (platform_layer_hash IS NULL)
    ),
    ADD CONSTRAINT jobs_platform_layer_version_check CHECK (
        platform_layer_version IS NULL OR platform_layer_version > 0
    ),
    ADD CONSTRAINT jobs_platform_layer_hash_check CHECK (
        platform_layer_hash IS NULL OR platform_layer_hash ~ '^[0-9a-f]{64}$'
    ),
    ADD CONSTRAINT jobs_platform_off_without_pin CHECK (
        NOT platform_off OR platform_layer_version IS NULL
    ),
    ADD CONSTRAINT jobs_box_layer_pin_together CHECK (
        (box_layer_version IS NULL) = (box_layer_hash IS NULL)
    ),
    ADD CONSTRAINT jobs_box_layer_version_check CHECK (
        box_layer_version IS NULL OR box_layer_version > 0
    ),
    ADD CONSTRAINT jobs_box_layer_hash_check CHECK (
        box_layer_hash IS NULL OR box_layer_hash ~ '^[0-9a-f]{64}$'
    ),
    ADD CONSTRAINT jobs_box_layer_mismatch_needs_pin CHECK (
        NOT box_layer_mismatch OR box_layer_version IS NOT NULL
    );
