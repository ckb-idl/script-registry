-- All attachment roles map to the immutable artifact kind they describe.

CREATE OR REPLACE FUNCTION validate_release_artifact_role() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    stored_kind artifact_kind;
    stored_canonicalization artifact_canonicalization;
BEGIN
    SELECT kind, canonicalization INTO stored_kind, stored_canonicalization
        FROM artifacts WHERE sha256 = NEW.artifact_sha256;

    IF NOT FOUND OR NEW.role::text <> stored_kind::text THEN
        RAISE EXCEPTION 'release artifact role must match artifact kind'
            USING ERRCODE = '23514';
    END IF;

    IF NEW.role IN ('idl', 'binding_manifest')
        AND stored_canonicalization <> 'rfc8785' THEN
        RAISE EXCEPTION 'IDL and binding manifest attachments require RFC 8785 canonicalization'
            USING ERRCODE = '23514';
    END IF;

    RETURN NEW;
END;
$$;
