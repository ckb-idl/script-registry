-- Profile edits invalidate pending lookups even when the visible settings repeat.
ALTER TABLE publisher_identities ADD COLUMN vellum_revision BIGINT NOT NULL DEFAULT 0;
