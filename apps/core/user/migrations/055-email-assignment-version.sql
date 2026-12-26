ALTER TABLE user_identities ADD COLUMN email_assignment_version bigint NOT NULL DEFAULT 0;

CREATE FUNCTION core_user_advance_email_assignment() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    NEW.email_assignment_version := OLD.email_assignment_version + 1;
    RETURN NEW;
END;
$$;

CREATE TRIGGER core_user_advance_email_assignment
    BEFORE UPDATE OF email ON user_identities
    FOR EACH ROW WHEN (OLD.email IS DISTINCT FROM NEW.email)
    EXECUTE FUNCTION core_user_advance_email_assignment();
