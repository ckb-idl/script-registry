ALTER TYPE audit_action ADD VALUE IF NOT EXISTS 'verification_claim_superseded';

ALTER TABLE verification_claims
    ADD COLUMN supersedes_claim_id UUID
        REFERENCES verification_claims(id) ON DELETE RESTRICT;

CREATE INDEX verification_claims_supersedes_idx
    ON verification_claims (supersedes_claim_id)
    WHERE supersedes_claim_id IS NOT NULL;
