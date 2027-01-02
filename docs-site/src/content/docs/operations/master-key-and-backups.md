---
title: Master key and backups
description: What to back up, why the master key matters and how to rotate it.
---

## What to back up

| What | Why |
|---|---|
| `oms.toml` | Holds the **master key** and the `oms` role password. |
| The `.env` beside it, if you have one | Secrets that aren't in `oms.toml`, such as `OMS_OIDC_CLIENT_SECRET`. |
| The database | Orders, executions, positions, portfolios, users and their roles, password hashes, sealed authenticator secrets, SSO identities, the audit log, and the encrypted broker and feed credentials. |

You don't need to back up the `host-token` file next to `oms.toml`. The server writes a new one at every
start.

Back up the database with standard Postgres tools, for example:

```sh
pg_dump -h localhost -U postgres -Fc ods > oms-$(date +%F).dump
```

Keep `oms.toml` somewhere safe and apart from the database dumps. The encrypted credentials in a dump can
only be read with the master key, so anyone who has both has your broker credentials.

## The master key

The OMS encrypts broker credentials, feed credentials and authenticator (TOTP) secrets with the master key
before storing them in Postgres. The key is the `master_key` line in `oms.toml`, or the `OMS_MASTER_KEY`
environment variable, which takes precedence when set. The OMS never stores the key in the database.

### If you lose the key

Nothing encrypted with it can be recovered.

- Enter your broker and feed credentials again.
- Authenticator codes stop working for local accounts. Recover each admin from the host with
  `oms auth recover-admin`. This sets a new one-time password, removes their authenticator and recovery
  codes, and revokes their sessions and API keys.
- Other users can still sign in with one of their unused recovery codes. There's no admin action that
  resets another user's authenticator.

### A shared or wrong key

Two installs that use one database must have the same key, or each will fail to decrypt what the other
wrote.

At startup the OMS logs each broker or feed credential it can't decrypt. If credentials are stored and
none of them decrypt, the server refuses to start instead of running as if none were configured. If only
some fail, it starts.

## Rotating the master key

```sh
oms config rotate-key
```

This generates a new key, re-encrypts every stored credential and TOTP secret with it in one database
transaction, and prints the new key. Users don't need to enrol their authenticators again. The output
looks like this:

```text
rotated 2 sealed secret(s) (connection credentials and TOTP secrets) to a new master key.

new master key: base64:…
```

:::danger[Save the new key immediately]
When the command returns, the database is already encrypted under the **new** key.
The printed key is its only copy. Write it into `oms.toml` as `master_key` before doing
anything else, and keep the old key until that edit is saved. If you set `OMS_MASTER_KEY`, update it
too, because it overrides `oms.toml`.
:::

Then restart the server. It loads the key only at startup, so it keeps using the old one until you do.

If any stored secret can't be opened with the current key, or rotation fails partway, the transaction rolls
back and everything stays readable with the old key.

## Your identity provider is backed up separately

If you use single sign-on (SSO), accounts live at your identity provider. The OMS database only holds the
`(issuer, subject)` pair of each sign-in, so back up the provider the way you already do. If you restore
the OMS against a different provider, its sign-ins won't match the stored identities.
