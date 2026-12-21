-- Display preference only. Scores and verified links are resolved on demand.
ALTER TABLE publisher_identities ADD COLUMN vellum_did TEXT
    CHECK (vellum_did IS NULL OR
           (provider = 'github' AND vellum_did ~ '^did:ckb:[a-z2-7]{32}$'));

CREATE UNIQUE INDEX publisher_vellum_display_idx
    ON publisher_identities (publisher_id) WHERE vellum_did IS NOT NULL;
