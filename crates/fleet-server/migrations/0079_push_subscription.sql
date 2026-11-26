CREATE TABLE push_subscription (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    user_id bigint NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    endpoint_hash bytea NOT NULL CONSTRAINT push_subscription_hash_check CHECK (octet_length(endpoint_hash) = 32),
    key_id text NOT NULL,
    endpoint_sealed bytea NOT NULL,
    p256dh_sealed bytea NOT NULL,
    auth_sealed bytea NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT push_subscription_user_endpoint_key UNIQUE (user_id, endpoint_hash)
);
