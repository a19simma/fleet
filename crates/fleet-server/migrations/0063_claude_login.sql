ALTER TABLE credentials DROP CONSTRAINT credentials_kind_check;
ALTER TABLE credentials ADD CONSTRAINT credentials_kind_check CHECK (kind IN (
    'anthropic_api_key',
    'claude_subscription_token',
    'github_pat',
    'github_app',
    'forgejo_pat',
    'kimi_membership_key',
    'kimi_platform_key',
    'codex_api_key',
    'claude_login'
));

ALTER TABLE credentials DROP CONSTRAINT credentials_shape_check;
ALTER TABLE credentials ADD CONSTRAINT credentials_shape_check
    CHECK (shape IN ('static_secret', 'refreshing_file', 'resident'));

ALTER TABLE credentials ALTER COLUMN ciphertext DROP NOT NULL;
ALTER TABLE credentials ALTER COLUMN key_id DROP NOT NULL;

ALTER TABLE credentials ADD COLUMN login_state text
    CONSTRAINT credentials_login_state_check CHECK (login_state IN ('pending', 'ready', 'auth_failed'));
ALTER TABLE credentials ADD COLUMN login_checked_at timestamptz;

ALTER TABLE credentials ADD CONSTRAINT credentials_resident_shape_check CHECK (
    (shape = 'resident' AND ciphertext IS NULL AND key_id IS NULL AND kind = 'claude_login'
        AND login_state IS NOT NULL AND label ~ '^[a-z0-9][a-z0-9-]{0,31}$')
    OR
    (shape <> 'resident' AND ciphertext IS NOT NULL AND key_id IS NOT NULL AND kind <> 'claude_login'
        AND login_state IS NULL AND login_checked_at IS NULL)
);
