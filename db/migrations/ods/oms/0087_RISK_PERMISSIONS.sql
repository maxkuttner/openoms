-- Who may use the kill switch. Admin has no role row: admins skip role
-- permissions and are the only ones that may kill or resume everything.
INSERT INTO role_permission (role_code, permission) VALUES
    ('trader', 'risk.kill_own'),
    ('pm',     'risk.kill_own'),
    ('pm',     'risk.kill_managed'),
    ('trader', 'risk.resume'),
    ('pm',     'risk.resume');
