CREATE INDEX credential_limit_events_window_idx
    ON credential_limit_events (credential_id, "window", observed_at DESC);
