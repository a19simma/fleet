DROP INDEX managed_box_one_live_per_owner;

CREATE FUNCTION managed_box_cap() RETURNS trigger
    LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_advisory_xact_lock(hashtext('managed_box_cap'), (NEW.owner_user_id % 2147483647)::int);
    IF (SELECT count(*) FROM managed_box
        WHERE owner_user_id = NEW.owner_user_id
        AND state NOT IN ('gone', 'failed_start', 'lost')) >= 3 THEN
        RAISE EXCEPTION 'owner is at the box cap'
            USING ERRCODE = 'unique_violation', CONSTRAINT = 'managed_box_live_cap';
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER managed_box_cap
    BEFORE INSERT ON managed_box
    FOR EACH ROW EXECUTE FUNCTION managed_box_cap();
