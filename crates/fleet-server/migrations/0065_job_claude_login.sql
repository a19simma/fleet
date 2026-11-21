ALTER TABLE jobs ADD COLUMN claude_login text
    CONSTRAINT jobs_claude_login_check CHECK (claude_login ~ '^[a-z0-9][a-z0-9-]{0,31}$');
