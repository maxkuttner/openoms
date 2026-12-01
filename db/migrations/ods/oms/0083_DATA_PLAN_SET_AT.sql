-- When a broker connection's data plan setting was last changed: the age a
-- manually set plan shows ("set manually 3 days ago"). NULL = never set
-- through the API (the `auto` default).

ALTER TABLE broker_connection ADD COLUMN data_plan_set_at TIMESTAMPTZ NULL;
