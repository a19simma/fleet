ALTER TABLE managed_box ADD COLUMN starting_at timestamptz;

UPDATE managed_box SET starting_at = now() WHERE state = 'starting';
