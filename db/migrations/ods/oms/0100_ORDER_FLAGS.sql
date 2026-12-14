-- Reduce-only and post-only orders. Only venues that take these flags get them.
ALTER TABLE order_state
    ADD COLUMN reduce_only BOOLEAN NOT NULL DEFAULT false,
    ADD COLUMN post_only   BOOLEAN NOT NULL DEFAULT false;
