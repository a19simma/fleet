ALTER TABLE credentials ADD COLUMN login_removing_at timestamptz;
ALTER TABLE credentials ADD COLUMN login_removing_boxes text[] NOT NULL DEFAULT '{}';
ALTER TABLE credentials ADD CONSTRAINT credentials_login_removing_check CHECK (
    login_removing_at IS NULL AND login_removing_boxes = '{}' OR kind = 'claude_login');
