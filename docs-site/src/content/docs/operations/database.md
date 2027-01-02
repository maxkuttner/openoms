---
title: Database commands
description: Create, migrate, inspect and drop the OMS database.
---

```sh
oms database status           # what exists, and which migrations are pending
oms database migrate          # apply pending migrations (safe to re-run)
oms database init             # create the role, database, schema and reference data
oms database init --resume    # finish an init that failed partway through
oms database drop             # destroy the database (the oms role is kept)
```

`oms init` already runs `oms database init` for you after writing `oms.toml`. Run these
commands yourself to upgrade, inspect or start over.

- `init`, `migrate` and `drop` connect as the Postgres **superuser** (`postgres` by
  default). They don't prompt for its password: pass `--password` or set
  `POSTGRES_PASSWORD`, otherwise they try `postgres`. `status` connects as the `oms` role
  and falls back to the superuser if that fails.
- `init` refuses to run if the role or the database already exists. `--resume` creates only
  what is missing and re-runs the remaining steps, all of which are safe to repeat.
- `drop` needs `--yes` when the database is not on `localhost`. It keeps the `oms` role.
- Starting the server never creates or migrates the database, so after an
  [update](/operations/updating/), run `oms database migrate`.

```sh
oms database status
```

```text
server:   localhost:5432
database: ods (present)
role:     oms
migrations: 140 applied, 0 pending
```

The count goes up with each release that adds migrations. Pending migrations are listed one per line
below it.

## What's in it

One role, `oms`, owns everything. The `public` schema holds shared reference data such as
instruments, venues and currencies. The `oms` schema holds the application's own tables:
orders and their events, positions, portfolios, users, strategies, roles, grants and
encrypted credentials.

The user and access tables are in the `oms` schema too. Every person and every strategy
has one identity row, which orders and audit entries point at:

```text
role ──< role_permission                what each role may do
  │
  └──< role assignment >── user / strategy ──< sign-in identity    (issuer, subject)
                              │   │
                              │   ├──< local_credential           password hash, sealed TOTP secret, lockout
                              │   │      └──< recovery_code       ten single-use codes, stored hashed
                              │   ├──< principal_admin            the admin capability, separate from roles
                              │   ├──< user_session               auth_method, MFA-verified time
                              │   ├──< user_group_member          groups: view / trade / manage per portfolio (strategies: direct grants)
                              │   ├──< api_key
                              │   └──< audit_event                sign-ups, approvals, role and grant changes, revocations
                              │
                        strategy (own record + a responsible user, who is a person)

system_setting                          key/value switches (currently unused)
```
