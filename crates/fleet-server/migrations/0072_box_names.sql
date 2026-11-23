ALTER TABLE managed_box ALTER COLUMN name DROP EXPRESSION;

ALTER TABLE managed_box DROP CONSTRAINT managed_box_name_check;

ALTER TABLE managed_box ADD CONSTRAINT managed_box_name_check
    CHECK (
        octet_length(name) <= 64
        AND (
            name ~ '^sbx-[0-9a-f]{1,20}$'
            OR (name ~ '^[a-z0-9]([a-z0-9-]{0,22}[a-z0-9])?$' AND name !~ '^(box|sbx|own)-')
        )
    );

ALTER TABLE box_tokens DROP CONSTRAINT box_tokens_box_name_check;

ALTER TABLE box_tokens ADD CONSTRAINT box_tokens_box_name_check
    CHECK (
        octet_length(box_name) <= 64
        AND (
            box_name ~ '^(box|own)-[0-9]+$'
            OR box_name ~ '^sbx-[0-9a-f]{1,20}$'
            OR (box_name ~ '^[a-z0-9]([a-z0-9-]{0,22}[a-z0-9])?$' AND box_name !~ '^(box|sbx|own)-')
        )
    );

ALTER TABLE credentials DROP CONSTRAINT credentials_login_box_check;

ALTER TABLE credentials ADD CONSTRAINT credentials_login_box_check
    CHECK (
        octet_length(login_box) <= 64
        AND (
            login_box ~ '^own-[0-9]+$'
            OR login_box ~ '^sbx-[0-9a-f]{1,20}$'
            OR (login_box ~ '^[a-z0-9]([a-z0-9-]{0,22}[a-z0-9])?$' AND login_box !~ '^(box|sbx|own)-')
        )
    );

ALTER TABLE box_user_audit DROP CONSTRAINT box_user_audit_outcome_check;

ALTER TABLE box_user_audit ADD CONSTRAINT box_user_audit_outcome_check
    CHECK (outcome IN ('added', 'already_has_box', 'no_free_slot', 'rate_limited', 'busy', 'failed', 'name_taken'));
