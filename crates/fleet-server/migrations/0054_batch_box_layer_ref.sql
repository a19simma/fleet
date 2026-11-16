ALTER TABLE batch
    ADD COLUMN box_layer_ref_set boolean NOT NULL DEFAULT false,
    ADD COLUMN box_layer_ref_hash text,
    ADD CONSTRAINT batch_box_layer_ref_hash_check CHECK (
        box_layer_ref_hash IS NULL OR box_layer_ref_hash ~ '^[0-9a-f]{64}$'
    ),
    ADD CONSTRAINT batch_box_layer_ref_set_check CHECK (
        box_layer_ref_hash IS NULL OR box_layer_ref_set
    );

UPDATE batch b
SET box_layer_ref_set = true,
    box_layer_ref_hash = (
        SELECT j.box_layer_hash FROM jobs j
        WHERE j.batch_id = b.batch_id AND j.claimed_at IS NOT NULL
        ORDER BY j.claimed_at, j.job_id LIMIT 1
    )
WHERE b.with_box_layer
    AND EXISTS (SELECT 1 FROM jobs j WHERE j.batch_id = b.batch_id AND j.claimed_at IS NOT NULL);
