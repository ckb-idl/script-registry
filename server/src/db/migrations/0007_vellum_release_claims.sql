-- A fresh consent ID prevents unlinking and reselecting a DID from reviving old jobs.
ALTER TABLE publisher_identities ADD COLUMN vellum_consent UUID
    CHECK (vellum_consent IS NULL OR vellum_did IS NOT NULL);

CREATE TABLE vellum_release_claims (
    release_id UUID PRIMARY KEY REFERENCES releases(id) ON DELETE RESTRICT,
    identity_id UUID NOT NULL,
    consent UUID NOT NULL,
    subject_did TEXT NOT NULL CHECK (subject_did ~ '^did:ckb:[a-z2-7]{32}$'),
    provider_subject TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'queued'
        CHECK (status IN ('queued', 'prepared', 'submitted', 'committed', 'cancelled', 'failed')),
    attempts INTEGER NOT NULL DEFAULT 0,
    retry_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    prepared_at TIMESTAMPTZ,
    tx_hash BYTEA UNIQUE CHECK (octet_length(tx_hash) = 32),
    signed_tx BYTEA,
    CHECK ((status IN ('prepared', 'submitted')) = (signed_tx IS NOT NULL)),
    CHECK (status NOT IN ('prepared', 'submitted', 'committed') OR tx_hash IS NOT NULL)
);

CREATE INDEX vellum_release_claims_due ON vellum_release_claims (retry_at)
    WHERE status = 'queued';
CREATE UNIQUE INDEX vellum_release_claims_in_flight ON vellum_release_claims ((1))
    WHERE status IN ('prepared', 'submitted');
CREATE INDEX vellum_release_claims_budget ON vellum_release_claims (prepared_at);
