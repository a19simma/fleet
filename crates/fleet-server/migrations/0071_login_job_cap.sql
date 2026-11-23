ALTER TABLE credentials
    ADD COLUMN login_auth text CONSTRAINT credentials_login_auth_check CHECK (login_auth IN ('token', 'oauth')),
    ADD COLUMN max_jobs smallint CONSTRAINT credentials_max_jobs_check CHECK (max_jobs BETWEEN 1 AND 8),
    ADD COLUMN limited_until timestamptz;

UPDATE credentials SET login_auth = 'oauth' WHERE kind = 'claude_login';

ALTER TABLE credentials
    ADD CONSTRAINT credentials_login_cap_kind_check
    CHECK (kind = 'claude_login' OR (login_auth IS NULL AND max_jobs IS NULL AND limited_until IS NULL));

CREATE FUNCTION login_cap(auth text, max_jobs smallint) RETURNS integer
    LANGUAGE sql IMMUTABLE
    AS $$ SELECT COALESCE(max_jobs::integer, CASE WHEN auth = 'token' THEN 3 ELSE 1 END) $$;
