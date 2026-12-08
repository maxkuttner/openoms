-- A bracket or OCO group that the venue holds itself.
-- The OMS does not cancel the legs of such a group. The venue does, and tells us.
ALTER TABLE order_state
  ADD COLUMN native_group BOOLEAN NOT NULL DEFAULT false;
