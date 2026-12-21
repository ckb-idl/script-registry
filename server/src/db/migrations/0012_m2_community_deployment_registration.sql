CREATE TYPE deployment_registration_kind AS ENUM ('publisher', 'community');

ALTER TABLE deployment_references
    ADD COLUMN registered_by_publisher_id UUID,
    ADD COLUMN registration_kind deployment_registration_kind;

-- deployment_references are immutable after publication. This migration-only
-- backfill is the one exception; the trigger is restored before the migration
-- completes and no later write path receives this bypass.
ALTER TABLE deployment_references DISABLE TRIGGER deployment_references_immutable;
UPDATE deployment_references deployments
SET registered_by_publisher_id = releases.published_by_publisher_id,
    registration_kind = 'publisher'
FROM releases
WHERE releases.id = deployments.release_id;
ALTER TABLE deployment_references ENABLE TRIGGER deployment_references_immutable;

ALTER TABLE deployment_references
    ADD CONSTRAINT deployment_references_registered_by_fk
        FOREIGN KEY (registered_by_publisher_id) REFERENCES publishers(id) ON DELETE RESTRICT,
    ALTER COLUMN registered_by_publisher_id SET NOT NULL,
    ALTER COLUMN registration_kind SET NOT NULL;

CREATE FUNCTION set_deployment_registration_defaults() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    release_publisher_id UUID;
BEGIN
    IF NEW.registered_by_publisher_id IS NULL THEN
        SELECT published_by_publisher_id INTO release_publisher_id
        FROM releases
        WHERE id = NEW.release_id;
        NEW.registered_by_publisher_id := release_publisher_id;
    END IF;

    IF NEW.registration_kind IS NULL THEN
        SELECT CASE
            WHEN releases.published_by_publisher_id = NEW.registered_by_publisher_id
                THEN 'publisher'::deployment_registration_kind
            ELSE 'community'::deployment_registration_kind
        END
        INTO NEW.registration_kind
        FROM releases
        WHERE id = NEW.release_id;
    END IF;

    RETURN NEW;
END;
$$;

CREATE TRIGGER deployment_references_set_registration_defaults
    BEFORE INSERT ON deployment_references
    FOR EACH ROW EXECUTE FUNCTION set_deployment_registration_defaults();

CREATE INDEX deployment_references_registered_by_idx
    ON deployment_references (registered_by_publisher_id);
