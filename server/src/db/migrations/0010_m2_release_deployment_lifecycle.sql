-- M2 lifecycle correction:
-- releases require one executable artifact, while deployments are optional.
-- Deployments retain an explicit same-release executable relationship.

DROP TRIGGER IF EXISTS releases_require_deployment_reference ON releases;
DROP FUNCTION IF EXISTS require_release_deployment_reference();

-- Releases that predate M2 may legitimately have no executable attachment.
-- Mark those rows as grandfathered before enabling the new required-artifact
-- trigger. New releases receive the false default and cannot use this escape
-- hatch. The marker is intentionally retained so an authorized reconciliation
-- process can add an executable later without rewriting the release history.
ALTER TABLE releases
    ADD COLUMN legacy_without_executable BOOLEAN NOT NULL DEFAULT false;

ALTER TABLE releases DISABLE TRIGGER releases_immutable;
UPDATE releases
SET legacy_without_executable = true
WHERE NOT EXISTS (
    SELECT 1
    FROM release_artifacts
    WHERE release_artifacts.release_id = releases.id
      AND release_artifacts.role = 'executable'
);
ALTER TABLE releases ENABLE TRIGGER releases_immutable;

CREATE FUNCTION require_release_executable_attachment() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    target_release UUID;
    executable_count BIGINT;
    legacy_without_executable BOOLEAN;
BEGIN
    IF TG_TABLE_NAME = 'releases' THEN
        target_release := NEW.id;
        IF TG_OP = 'INSERT' AND NEW.legacy_without_executable THEN
            RAISE EXCEPTION 'new releases cannot set legacy_without_executable'
                USING ERRCODE = '23514';
        END IF;
    ELSE
        target_release := COALESCE(NEW.release_id, OLD.release_id);
    END IF;

    SELECT count(*) INTO executable_count
    FROM release_artifacts
    WHERE release_id = target_release
      AND role = 'executable';

    SELECT releases.legacy_without_executable INTO legacy_without_executable
    FROM releases
    WHERE releases.id = target_release;

    IF executable_count = 0 AND legacy_without_executable THEN
        RETURN NULL;
    END IF;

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

-- Resolve only unambiguous historical references. A pre-M2 release without an
-- executable remains a read-only grandfathered record, so its old deployment
-- reference is deliberately left NULL rather than fabricating an artifact.
ALTER TABLE deployment_references DISABLE TRIGGER deployment_references_immutable;
UPDATE deployment_references deployments
SET executable_artifact_id = executable.id
FROM (
    SELECT candidates.release_id, artifacts.id
    FROM (
        SELECT release_id
        FROM release_artifacts
        WHERE role = 'executable'
        GROUP BY release_id
        HAVING count(*) = 1
    ) candidates
    INNER JOIN release_artifacts artifacts
        ON artifacts.release_id = candidates.release_id
       AND artifacts.role = 'executable'
) executable
WHERE deployments.executable_artifact_id IS NULL
  AND deployments.release_id = executable.release_id;
ALTER TABLE deployment_references ENABLE TRIGGER deployment_references_immutable;

CREATE FUNCTION set_deployment_executable_artifact() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.executable_artifact_id IS NULL THEN
        SELECT id INTO NEW.executable_artifact_id
        FROM release_artifacts
        WHERE release_id = NEW.release_id
          AND role = 'executable';

        IF NOT FOUND THEN
            IF EXISTS (
                SELECT 1 FROM releases
                WHERE id = NEW.release_id AND legacy_without_executable
            ) THEN
                -- Preserve an old deployment declaration without inventing
                -- executable bytes. New releases never have this marker.
                RETURN NEW;
            END IF;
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

-- NULL is retained only for grandfathered pre-M2 deployment references; the
-- trigger above rejects NULL for all new/current releases.

CREATE INDEX deployment_references_executable_artifact_idx
    ON deployment_references (executable_artifact_id);
