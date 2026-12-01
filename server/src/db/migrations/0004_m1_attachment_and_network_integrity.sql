-- Preserve immutable network identity and make attachment roles agree with
-- the validated artifact metadata introduced in 0003.

CREATE FUNCTION reject_network_genesis_hash_update() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.genesis_hash IS DISTINCT FROM OLD.genesis_hash THEN
        RAISE EXCEPTION 'network genesis_hash is immutable'
            USING ERRCODE = '23514';
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER networks_genesis_hash_immutable
    BEFORE UPDATE ON networks
    FOR EACH ROW EXECUTE FUNCTION reject_network_genesis_hash_update();

CREATE FUNCTION validate_release_artifact_role() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    stored_kind artifact_kind;
    stored_canonicalization artifact_canonicalization;
BEGIN
    SELECT kind, canonicalization
        INTO stored_kind, stored_canonicalization
        FROM artifacts
        WHERE sha256 = NEW.artifact_sha256;

    -- The foreign key reports a missing artifact with its normal error.
    IF NOT FOUND THEN
        RETURN NEW;
    END IF;

    IF NEW.role = 'idl'
        AND (stored_kind <> 'idl' OR stored_canonicalization <> 'rfc8785') THEN
        RAISE EXCEPTION 'IDL attachments require an RFC 8785 canonicalized IDL artifact'
            USING ERRCODE = '23514';
    END IF;

    IF NEW.role = 'binding_manifest'
        AND (stored_kind <> 'binding_manifest' OR stored_canonicalization <> 'rfc8785') THEN
        RAISE EXCEPTION 'binding manifest attachments require an RFC 8785 canonicalized binding manifest artifact'
            USING ERRCODE = '23514';
    END IF;

    RETURN NEW;
END;
$$;

CREATE TRIGGER release_artifacts_validate_role
    BEFORE INSERT ON release_artifacts
    FOR EACH ROW EXECUTE FUNCTION validate_release_artifact_role();
