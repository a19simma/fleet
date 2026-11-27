CREATE TABLE box_backup (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    owner bigint NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    box_id bigint NOT NULL REFERENCES managed_box (id),
    created_at timestamptz NOT NULL DEFAULT now(),
    size bigint NOT NULL CONSTRAINT box_backup_size_check CHECK (size > 0 AND size <= 33554432),
    blob bytea NOT NULL,
    CONSTRAINT box_backup_blob_size_check CHECK (octet_length(blob) = size)
);

CREATE INDEX box_backup_box_idx ON box_backup (box_id, id DESC);

CREATE INDEX box_backup_owner_idx ON box_backup (owner, id DESC);
