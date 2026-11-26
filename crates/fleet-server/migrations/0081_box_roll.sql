ALTER TABLE managed_box
    ADD COLUMN roll_started_at timestamptz,
    ADD COLUMN roll_from_uid text,
    ADD COLUMN roll_attempts integer NOT NULL DEFAULT 0;

CREATE INDEX managed_box_rolling_idx ON managed_box (id) WHERE roll_started_at IS NOT NULL;
