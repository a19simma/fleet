DROP TABLE owner_volume;

CREATE TABLE box_volume (
    box_id bigint PRIMARY KEY REFERENCES managed_box (id),
    scratch_expires_at timestamptz,
    home_expires_at timestamptz,
    paused_at timestamptz
);

CREATE INDEX box_volume_scratch_expiry_idx ON box_volume (scratch_expires_at) WHERE scratch_expires_at IS NOT NULL;

CREATE INDEX box_volume_home_expiry_idx ON box_volume (home_expires_at) WHERE home_expires_at IS NOT NULL;
