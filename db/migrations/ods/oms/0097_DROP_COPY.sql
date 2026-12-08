-- Drop copy sessions: read-only FIX sessions that receive the execution
-- reports of every order, whatever its origin. The queue is filled by a
-- trigger in the event's own transaction (as fix_report_queue is), so a row
-- exists exactly when its event is committed. A row is deleted once its
-- report went out; global_position is the order key of a session.

CREATE TABLE drop_copy (
    code              TEXT PRIMARY KEY,
    sender_comp_id    TEXT NOT NULL,
    target_comp_id    TEXT NOT NULL,
    password_hash     TEXT NOT NULL,
    allowed_addresses TEXT[] NOT NULL DEFAULT '{}',
    portfolio_ids     UUID[],
    enabled           BOOLEAN NOT NULL DEFAULT true,
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (sender_comp_id, target_comp_id),
    CHECK (portfolio_ids IS NULL OR cardinality(portfolio_ids) > 0)
);

CREATE TABLE drop_copy_queue (
    drop_copy_code  TEXT NOT NULL REFERENCES drop_copy(code) ON DELETE CASCADE,
    global_position BIGINT NOT NULL,
    queued_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (drop_copy_code, global_position)
);

CREATE OR REPLACE FUNCTION order_event_enqueue_drop_copy()
RETURNS trigger AS $$
BEGIN
    IF NEW.event_type NOT IN ('order_routed', 'order_partially_filled', 'order_filled', 'order_canceled',
                              'order_rejected', 'order_expired') THEN
        RETURN NULL;
    END IF;
    INSERT INTO drop_copy_queue (drop_copy_code, global_position)
    SELECT d.code, NEW.global_position
    FROM order_state o
    JOIN drop_copy d ON d.enabled AND (d.portfolio_ids IS NULL OR o.portfolio_id = ANY (d.portfolio_ids))
    WHERE o.order_id = NEW.order_id
    -- A row lock, so a session change waits for this event, or this event
    -- sees the change.
    FOR SHARE OF d;
    RETURN NULL;
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER order_event_drop_copy
AFTER INSERT ON order_event
FOR EACH ROW EXECUTE FUNCTION order_event_enqueue_drop_copy();
