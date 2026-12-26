-- M2 legacy-interface attestation admission and idempotency.
ALTER TYPE audit_action ADD VALUE IF NOT EXISTS 'legacy_interface_attested';

CREATE UNIQUE INDEX verification_claims_legacy_attestation_once
    ON verification_claims (release_id, interface_artifact_id, issuer_publisher_id)
    WHERE claim_type = 'legacy_interface_attestation'
      AND issuer = 'publisher';
