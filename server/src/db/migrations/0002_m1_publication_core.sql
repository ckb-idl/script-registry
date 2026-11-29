-- M1 publication core. These tables store authenticated publisher declarations
-- and immutable release bytes. Chain and IDL-binding verification arrive in M2.

CREATE EXTENSION IF NOT EXISTS pgcrypto;

CREATE TYPE publisher_status AS ENUM ('active', 'disabled');
CREATE TYPE namespace_role AS ENUM ('owner', 'publisher');
CREATE TYPE artifact_role AS ENUM (
    'idl',
    'binding_manifest',
    'executable',
    'source_archive',
    'documentation',
    'other'
);
CREATE TYPE ckb_hash_type AS ENUM ('data', 'data1', 'data2', 'type');
CREATE TYPE verification_claim_type AS ENUM (
    'deployment_inclusion',
    'deployment_identity',
    'deployment_liveness',
    'idl_binding',
    'legacy_interface_attestation'
);
CREATE TYPE verification_claim_status AS ENUM ('verified', 'failed', 'unavailable');
CREATE TYPE verification_claim_issuer AS ENUM ('registry', 'publisher');
CREATE TYPE audit_action AS ENUM (
    'publisher_disabled',
    'namespace_created',
    'namespace_member_granted',
    'namespace_member_revoked',
    'package_created',
    'package_updated',
    'package_archived',
    'release_published',
    'artifact_uploaded',
    'release_artifact_attached',
    'verification_claim_recorded'
);
CREATE TYPE audit_subject_type AS ENUM (
    'publisher',
    'namespace',
    'package',
    'release',
    'artifact',
    'deployment_reference',
    'verification_claim'
);
CREATE TYPE audit_outcome AS ENUM ('succeeded', 'denied', 'failed');

CREATE TABLE publishers (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    display_name TEXT NOT NULL CHECK (char_length(display_name) BETWEEN 1 AND 128),
    status publisher_status NOT NULL DEFAULT 'active',
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    disabled_at TIMESTAMPTZ NULL
);

CREATE TABLE publisher_identities (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    publisher_id UUID NOT NULL REFERENCES publishers(id) ON DELETE RESTRICT,
    provider TEXT NOT NULL CHECK (provider ~ '^[a-z][a-z0-9_]{0,31}$'),
    provider_subject TEXT NOT NULL CHECK (char_length(provider_subject) BETWEEN 1 AND 256),
    provider_login TEXT NOT NULL CHECK (char_length(provider_login) BETWEEN 1 AND 256),
    avatar_url TEXT NULL,
    linked_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (provider, provider_subject)
);

CREATE TABLE namespaces (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    normalized_name TEXT NOT NULL UNIQUE
        CHECK (normalized_name ~ '^[a-z][a-z0-9_]{0,63}$'),
    title TEXT NOT NULL CHECK (char_length(title) BETWEEN 1 AND 128),
    description TEXT NULL CHECK (char_length(description) <= 4096),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE namespace_memberships (
    namespace_id UUID NOT NULL REFERENCES namespaces(id) ON DELETE RESTRICT,
    publisher_id UUID NOT NULL REFERENCES publishers(id) ON DELETE RESTRICT,
    role namespace_role NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (namespace_id, publisher_id)
);

CREATE TABLE packages (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    namespace_id UUID NOT NULL REFERENCES namespaces(id) ON DELETE RESTRICT,
    normalized_name TEXT NOT NULL
        CHECK (normalized_name ~ '^[a-z][a-z0-9_]{0,63}$'),
    title TEXT NOT NULL CHECK (char_length(title) BETWEEN 1 AND 128),
    summary TEXT NULL CHECK (char_length(summary) <= 280),
    description TEXT NULL CHECK (char_length(description) <= 4096),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    archived_at TIMESTAMPTZ NULL,
    UNIQUE (namespace_id, normalized_name)
);

CREATE TABLE releases (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    package_id UUID NOT NULL REFERENCES packages(id) ON DELETE RESTRICT,
    published_by_publisher_id UUID NOT NULL REFERENCES publishers(id) ON DELETE RESTRICT,
    normalized_version TEXT NOT NULL CHECK (char_length(normalized_version) BETWEEN 1 AND 128),
    summary TEXT NULL CHECK (char_length(summary) <= 280),
    release_notes TEXT NULL CHECK (char_length(release_notes) <= 65536),
    metadata JSONB NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(metadata) = 'object'),
    published_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (package_id, normalized_version)
);

CREATE TABLE artifacts (
    sha256 BYTEA PRIMARY KEY CHECK (octet_length(sha256) = 32),
    byte_length BIGINT NOT NULL CHECK (byte_length >= 0),
    media_type TEXT NOT NULL CHECK (char_length(media_type) BETWEEN 1 AND 255),
    storage_key TEXT NOT NULL UNIQUE CHECK (char_length(storage_key) BETWEEN 1 AND 1024),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE release_artifacts (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    release_id UUID NOT NULL REFERENCES releases(id) ON DELETE RESTRICT,
    artifact_sha256 BYTEA NOT NULL REFERENCES artifacts(sha256) ON DELETE RESTRICT,
    role artifact_role NOT NULL,
    filename TEXT NOT NULL CHECK (
        char_length(filename) BETWEEN 1 AND 255
        AND filename !~ '[\\/]'
    ),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (release_id, role, filename),
    UNIQUE (release_id, id)
);

CREATE UNIQUE INDEX release_artifacts_one_idl_per_release
    ON release_artifacts (release_id)
    WHERE role = 'idl';

CREATE UNIQUE INDEX release_artifacts_one_manifest_per_release
    ON release_artifacts (release_id)
    WHERE role = 'binding_manifest';

CREATE TABLE networks (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    slug TEXT NOT NULL UNIQUE CHECK (slug ~ '^[a-z][a-z0-9_]{0,63}$'),
    display_name TEXT NOT NULL CHECK (char_length(display_name) BETWEEN 1 AND 128),
    genesis_hash BYTEA NOT NULL UNIQUE CHECK (octet_length(genesis_hash) = 32),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE deployment_references (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    release_id UUID NOT NULL REFERENCES releases(id) ON DELETE RESTRICT,
    network_id UUID NOT NULL REFERENCES networks(id) ON DELETE RESTRICT,
    transaction_hash BYTEA NOT NULL CHECK (octet_length(transaction_hash) = 32),
    output_index BIGINT NOT NULL CHECK (output_index BETWEEN 0 AND 4294967295),
    declared_hash_type ckb_hash_type NOT NULL,
    declared_code_hash BYTEA NOT NULL CHECK (octet_length(declared_code_hash) = 32),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (release_id, network_id, transaction_hash, output_index),
    UNIQUE (release_id, id)
);

CREATE TABLE verification_claims (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    release_id UUID NOT NULL REFERENCES releases(id) ON DELETE RESTRICT,
    deployment_reference_id UUID NULL,
    interface_artifact_id UUID NULL,
    claim_type verification_claim_type NOT NULL,
    status verification_claim_status NOT NULL,
    issuer verification_claim_issuer NOT NULL,
    issuer_publisher_id UUID NULL REFERENCES publishers(id) ON DELETE RESTRICT,
    evidence JSONB NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(evidence) = 'object'),
    observed_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at TIMESTAMPTZ NULL,
    recorded_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    FOREIGN KEY (release_id, deployment_reference_id)
        REFERENCES deployment_references(release_id, id) ON DELETE RESTRICT,
    FOREIGN KEY (release_id, interface_artifact_id)
        REFERENCES release_artifacts(release_id, id) ON DELETE RESTRICT,
    CHECK (
        (claim_type IN ('deployment_inclusion', 'deployment_identity', 'deployment_liveness')
            AND deployment_reference_id IS NOT NULL
            AND interface_artifact_id IS NULL)
            AND issuer = 'registry'
        OR (claim_type = 'idl_binding'
            AND deployment_reference_id IS NOT NULL
            AND interface_artifact_id IS NOT NULL
            AND issuer = 'registry')
        OR (claim_type = 'legacy_interface_attestation'
            AND deployment_reference_id IS NULL
            AND interface_artifact_id IS NOT NULL
            AND issuer = 'publisher')
    ),
    CHECK (
        (issuer = 'registry' AND issuer_publisher_id IS NULL)
        OR (issuer = 'publisher' AND issuer_publisher_id IS NOT NULL)
    ),
    CHECK (expires_at IS NULL OR expires_at >= observed_at)
);

CREATE TABLE audit_events (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    actor_publisher_id UUID NULL REFERENCES publishers(id) ON DELETE RESTRICT,
    action audit_action NOT NULL,
    subject_type audit_subject_type NOT NULL,
    subject_ref TEXT NOT NULL CHECK (char_length(subject_ref) BETWEEN 1 AND 512),
    outcome audit_outcome NOT NULL DEFAULT 'succeeded',
    request_id UUID NULL,
    metadata JSONB NOT NULL DEFAULT '{}'::jsonb CHECK (jsonb_typeof(metadata) = 'object'),
    occurred_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX publisher_identities_publisher_id_idx ON publisher_identities (publisher_id);
CREATE INDEX namespace_memberships_publisher_id_idx ON namespace_memberships (publisher_id);
CREATE INDEX packages_namespace_id_idx ON packages (namespace_id);
CREATE INDEX releases_package_id_idx ON releases (package_id, published_at DESC);
CREATE INDEX releases_published_by_publisher_id_idx ON releases (published_by_publisher_id);
CREATE INDEX release_artifacts_artifact_sha256_idx ON release_artifacts (artifact_sha256);
CREATE INDEX deployment_references_network_outpoint_idx
    ON deployment_references (network_id, transaction_hash, output_index);
CREATE INDEX verification_claims_release_idx ON verification_claims (release_id, recorded_at DESC);
CREATE INDEX verification_claims_deployment_idx
    ON verification_claims (deployment_reference_id, recorded_at DESC)
    WHERE deployment_reference_id IS NOT NULL;
CREATE INDEX audit_events_subject_idx ON audit_events (subject_type, subject_ref, occurred_at DESC);
CREATE INDEX audit_events_actor_idx ON audit_events (actor_publisher_id, occurred_at DESC)
    WHERE actor_publisher_id IS NOT NULL;

CREATE FUNCTION require_exactly_one_namespace_owner(namespace_to_check UUID) RETURNS void
LANGUAGE plpgsql
AS $$
BEGIN
    IF (SELECT count(*) FROM namespace_memberships
        WHERE namespace_id = namespace_to_check AND role = 'owner') <> 1 THEN
        RAISE EXCEPTION 'namespace % must have exactly one owner', namespace_to_check
            USING ERRCODE = '23514';
    END IF;

END;
$$;

CREATE FUNCTION require_namespace_owner_after_namespace_insert() RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    PERFORM require_exactly_one_namespace_owner(NEW.id);

    RETURN NULL;
END;
$$;

CREATE FUNCTION require_namespace_owner_after_membership_change() RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        PERFORM require_exactly_one_namespace_owner(OLD.namespace_id);
    ELSE
        PERFORM require_exactly_one_namespace_owner(NEW.namespace_id);
        IF TG_OP = 'UPDATE' AND NEW.namespace_id IS DISTINCT FROM OLD.namespace_id THEN
            PERFORM require_exactly_one_namespace_owner(OLD.namespace_id);
        END IF;
    END IF;

    RETURN NULL;
END;
$$;

CREATE CONSTRAINT TRIGGER namespaces_require_owner
    AFTER INSERT ON namespaces
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION require_namespace_owner_after_namespace_insert();

CREATE CONSTRAINT TRIGGER namespace_memberships_require_one_owner
    AFTER INSERT OR UPDATE OR DELETE ON namespace_memberships
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION require_namespace_owner_after_membership_change();

CREATE FUNCTION require_release_deployment_reference() RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM deployment_references WHERE release_id = NEW.id) THEN
        RAISE EXCEPTION 'release % must declare at least one deployment reference', NEW.id
            USING ERRCODE = '23514';
    END IF;

    RETURN NULL;
END;
$$;

CREATE CONSTRAINT TRIGGER releases_require_deployment_reference
    AFTER INSERT ON releases
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION require_release_deployment_reference();

CREATE FUNCTION validate_verification_claim_interface_artifact() RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    IF NEW.interface_artifact_id IS NOT NULL AND NOT EXISTS (
        SELECT 1
        FROM release_artifacts
        WHERE id = NEW.interface_artifact_id
          AND release_id = NEW.release_id
          AND role = 'idl'
    ) THEN
        RAISE EXCEPTION 'verification claim interface artifact must be this release''s IDL artifact'
            USING ERRCODE = '23514';
    END IF;

    RETURN NEW;
END;
$$;

CREATE TRIGGER verification_claims_validate_interface_artifact
    BEFORE INSERT ON verification_claims
    FOR EACH ROW EXECUTE FUNCTION validate_verification_claim_interface_artifact();

CREATE FUNCTION set_updated_at() RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    NEW.updated_at = now();
    RETURN NEW;
END;
$$;

CREATE FUNCTION reject_namespace_identity_update() RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    IF NEW.normalized_name IS DISTINCT FROM OLD.normalized_name THEN
        RAISE EXCEPTION 'namespace identity is immutable'
            USING ERRCODE = '55000';
    END IF;

    RETURN NEW;
END;
$$;

CREATE FUNCTION reject_package_coordinate_update() RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    IF NEW.namespace_id IS DISTINCT FROM OLD.namespace_id
        OR NEW.normalized_name IS DISTINCT FROM OLD.normalized_name THEN
        RAISE EXCEPTION 'package coordinate is immutable'
            USING ERRCODE = '55000';
    END IF;

    RETURN NEW;
END;
$$;

CREATE FUNCTION reject_lifecycle_delete() RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    RAISE EXCEPTION '% rows cannot be deleted; use the lifecycle state instead', TG_TABLE_NAME
        USING ERRCODE = '55000';
END;
$$;

CREATE TRIGGER publishers_set_updated_at
    BEFORE UPDATE ON publishers
    FOR EACH ROW EXECUTE FUNCTION set_updated_at();

CREATE TRIGGER namespaces_set_updated_at
    BEFORE UPDATE ON namespaces
    FOR EACH ROW EXECUTE FUNCTION set_updated_at();

CREATE TRIGGER namespaces_identity_immutable
    BEFORE UPDATE ON namespaces
    FOR EACH ROW EXECUTE FUNCTION reject_namespace_identity_update();

CREATE TRIGGER namespace_memberships_set_updated_at
    BEFORE UPDATE ON namespace_memberships
    FOR EACH ROW EXECUTE FUNCTION set_updated_at();

CREATE TRIGGER packages_set_updated_at
    BEFORE UPDATE ON packages
    FOR EACH ROW EXECUTE FUNCTION set_updated_at();

CREATE TRIGGER packages_coordinate_immutable
    BEFORE UPDATE ON packages
    FOR EACH ROW EXECUTE FUNCTION reject_package_coordinate_update();

CREATE TRIGGER publishers_no_delete
    BEFORE DELETE ON publishers
    FOR EACH ROW EXECUTE FUNCTION reject_lifecycle_delete();

CREATE TRIGGER packages_no_delete
    BEFORE DELETE ON packages
    FOR EACH ROW EXECUTE FUNCTION reject_lifecycle_delete();

CREATE FUNCTION reject_immutable_change() RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    RAISE EXCEPTION '% rows are immutable', TG_TABLE_NAME
        USING ERRCODE = '55000';
END;
$$;

CREATE TRIGGER releases_immutable
    BEFORE UPDATE OR DELETE ON releases
    FOR EACH ROW EXECUTE FUNCTION reject_immutable_change();

CREATE TRIGGER artifacts_immutable
    BEFORE UPDATE OR DELETE ON artifacts
    FOR EACH ROW EXECUTE FUNCTION reject_immutable_change();

CREATE TRIGGER release_artifacts_immutable
    BEFORE UPDATE OR DELETE ON release_artifacts
    FOR EACH ROW EXECUTE FUNCTION reject_immutable_change();

CREATE TRIGGER deployment_references_immutable
    BEFORE UPDATE OR DELETE ON deployment_references
    FOR EACH ROW EXECUTE FUNCTION reject_immutable_change();

CREATE TRIGGER verification_claims_immutable
    BEFORE UPDATE OR DELETE ON verification_claims
    FOR EACH ROW EXECUTE FUNCTION reject_immutable_change();

CREATE TRIGGER audit_events_immutable
    BEFORE UPDATE OR DELETE ON audit_events
    FOR EACH ROW EXECUTE FUNCTION reject_immutable_change();
