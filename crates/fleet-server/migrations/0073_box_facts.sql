CREATE TABLE box_facts (
    owner_user_id bigint NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    box_name text NOT NULL,
    facts jsonb NOT NULL,
    taken_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (owner_user_id, box_name)
);
