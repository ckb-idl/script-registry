-- Artifact metadata required by the M1 content-addressed storage contract.

CREATE TYPE artifact_kind AS ENUM (
    'idl',
    'binding_manifest',
    'executable',
    'source_archive',
    'documentation',
    'other'
);

CREATE TYPE artifact_canonicalization AS ENUM ('none', 'rfc8785');

ALTER TABLE artifacts
    ADD COLUMN kind artifact_kind NOT NULL DEFAULT 'other',
    ADD COLUMN canonicalization artifact_canonicalization NOT NULL DEFAULT 'none';

ALTER TABLE artifacts
    ADD CONSTRAINT artifacts_canonicalization_matches_kind CHECK (
        (kind IN ('idl', 'binding_manifest') AND canonicalization = 'rfc8785')
        OR (kind NOT IN ('idl', 'binding_manifest') AND canonicalization = 'none')
    ),
    ADD CONSTRAINT artifacts_storage_key_matches_sha256 CHECK (
        storage_key = 'sha256/'
            || substring(encode(sha256, 'hex') FROM 1 FOR 2)
            || '/'
            || substring(encode(sha256, 'hex') FROM 3 FOR 2)
            || '/'
            || encode(sha256, 'hex')
    );
