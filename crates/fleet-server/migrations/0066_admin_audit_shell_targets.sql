ALTER TABLE admin_audit DROP CONSTRAINT admin_audit_action_check;
ALTER TABLE admin_audit ADD CONSTRAINT admin_audit_action_check
    CHECK (action IN (
        'user_create',
        'passkey_reset',
        'bootstrap_password_revoked',
        'admin_grant',
        'admin_revoke',
        'box_create',
        'box_delete',
        'shell_targets_list'
    ));
