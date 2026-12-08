-- A pm may approve or reject orders that wait for a second person.
INSERT INTO role_permission (role_code, permission) VALUES ('pm', 'orders.approve');

-- The risk log also records settings changes and approval decisions.
ALTER TABLE risk_event DROP CONSTRAINT risk_event_action_check;
ALTER TABLE risk_event ADD CONSTRAINT risk_event_action_check CHECK (action IN
    ('kill', 'resume', 'limit_trip', 'compliance_edit', 'approval_grant', 'approval_reject', 'approval_expire'));
