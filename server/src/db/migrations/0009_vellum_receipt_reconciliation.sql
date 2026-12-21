ALTER TABLE vellum_release_claims
    DROP CONSTRAINT vellum_release_claims_status_check,
    DROP CONSTRAINT vellum_release_claims_check,
    DROP CONSTRAINT vellum_release_claims_check1,
    ADD CONSTRAINT vellum_receipt_status CHECK (
        status IN ('queued', 'prepared', 'submitting', 'submitted', 'reconciling', 'committed', 'cancelled', 'failed')
    ),
    ADD CONSTRAINT vellum_receipt_reservation CHECK (
        (status IN ('prepared', 'submitting', 'submitted', 'reconciling')) = (signed_tx IS NOT NULL)
    ),
    ADD CONSTRAINT vellum_receipt_hash CHECK (
        (signed_tx IS NULL AND status <> 'committed') OR tx_hash IS NOT NULL
    );

-- Older workers could have sent a prepared transaction before losing the response.
UPDATE vellum_release_claims SET status = 'submitting' WHERE status = 'prepared';

DROP INDEX vellum_release_claims_in_flight;
CREATE UNIQUE INDEX vellum_release_claims_in_flight ON vellum_release_claims ((1))
    WHERE signed_tx IS NOT NULL;
