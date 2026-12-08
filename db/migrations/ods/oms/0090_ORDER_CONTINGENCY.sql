-- Bracket and OCO groups linked by the OMS.
-- `parent_order_id` (0080) links a group. `contingency` says what kind: a roll leg has none.
-- `release_on_fill`: a bracket exit leg waits for its entry. The index on `parent_order_id` exists (0080).
ALTER TABLE order_state
  ADD COLUMN contingency     TEXT CHECK (contingency IN ('bracket', 'oco')),
  ADD COLUMN release_on_fill BOOLEAN NOT NULL DEFAULT false;
