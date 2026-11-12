CREATE INDEX jobs_running_box_idx ON jobs (box) WHERE state = 'RUNNING';
