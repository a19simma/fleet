DROP TABLE job_credential_pick;
DROP TABLE credential_limit_events;
DROP FUNCTION credential_limit_events_insert_only();
DROP TABLE credential_limits;
DROP TABLE credential_pools;

DELETE FROM credentials
WHERE kind IN (
    'anthropic_api_key',
    'claude_subscription_token',
    'codex_api_key',
    'kimi_membership_key',
    'kimi_platform_key'
);

ALTER TABLE credentials DROP COLUMN priority;
ALTER TABLE credentials DROP COLUMN last_picked_at;

ALTER TABLE credentials DROP CONSTRAINT credentials_kind_check;
ALTER TABLE credentials ADD CONSTRAINT credentials_kind_check CHECK (kind IN (
    'github_pat',
    'github_app',
    'forgejo_pat',
    'claude_login'
));
