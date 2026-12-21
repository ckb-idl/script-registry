-- M2 lifecycle correction:
-- releases require one executable artifact, while deployments are optional.
-- Deployments retain an explicit same-release executable relationship.

DROP TRIGGER IF EXISTS releases_require_deployment_reference ON releases;
DROP FUNCTION IF EXISTS require_release_deployment_reference();

CREATE FUNCTION require_release_executable_attachment() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    target_release UUID;
    executable_count BIGINT;
BEGIN
    IF TG_TABLE_NAME = 'releases' THEN
        target_release := NEW.id;
    ELSE
        target_release := COALESCE(NEW.release_id, OLD.release_id);
    END IF;

    SELECT count(*) INTO executable_count
    FROM release_artifacts
    WHERE release_id = target_release
      AND role = 'executable';

    IF executable_count <> 1 THEN
        RAISE EXCEPTION 'release % must have exactly one executable artifact, found %',
            target_release, executable_count
            USING ERRCODE = '23514';
    END IF;

    RETURN NULL;
END;
$$;

CREATE CONSTRAINT TRIGGER releases_require_executable_attachment
    AFTER INSERT ON releases
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION require_release_executable_attachment();

CREATE CONSTRAINT TRIGGER release_artifacts_require_executable_attachment
    AFTER INSERT OR UPDATE OR DELETE ON release_artifacts
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION require_release_executable_attachment();

ALTER TABLE deployment_references
    ADD COLUMN executable_artifact_id UUID;

ALTER TABLE deployment_references
    ADD CONSTRAINT deployment_references_release_executable_fk
    FOREIGN KEY (release_id, executable_artifact_id)
    REFERENCES release_artifacts (release_id, id)
    ON DELETE RESTRICT;

CREATE FUNCTION set_deployment_executable_artifact() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.executable_artifact_id IS NULL THEN
        SELECT id INTO NEW.executable_artifact_id
        FROM release_artifacts
        WHERE release_id = NEW.release_id
          AND role = 'executable';

        IF NOT FOUND THEN
            RAISE EXCEPTION 'release % has no executable artifact for deployment', NEW.release_id
                USING ERRCODE = '23514';
        END IF;
    END IF;

    IF NOT EXISTS (
        SELECT 1
        FROM release_artifacts
        WHERE id = NEW.executable_artifact_id
          AND release_id = NEW.release_id
          AND role = 'executable'
    ) THEN
        RAISE EXCEPTION 'deployment executable artifact must be this release''s executable'
            USING ERRCODE = '23514';
    END IF;

    RETURN NEW;
END;
$$;

CREATE TRIGGER deployment_references_set_executable_artifact
    BEFORE INSERT ON deployment_references
    FOR EACH ROW EXECUTE FUNCTION set_deployment_executable_artifact();

ALTER TABLE deployment_references
    ALTER COLUMN executable_artifact_id SET NOT NULL;

CREATE INDEX deployment_references_executable_artifact_idx
    ON deployment_references (executable_artifact_id);
