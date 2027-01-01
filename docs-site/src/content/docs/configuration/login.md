---
title: Sign-in and users
description: Create the admin account, add users and control what they can do, with an optional authenticator app and single sign-on.
---

Everyone signs in at `/app/`. OpenOMS has its own accounts, with a password and an optional
authenticator app, so you don't need an identity provider. You can add single sign-on (SSO)
later. Each account is admin, user or pending.

## First start

On a fresh install the sign-in page offers **Create the admin account**. The admin can
manage OpenOMS but can't trade until the account has access to a portfolio, through a group
or directly.

For scripted installs, `oms auth bootstrap-admin --email you@example.com --name "You"`
prints a one-time password that must be changed at first sign-in and expires after 24
hours. Like `recover-admin` [below](#recover-an-admin-from-the-host), it connects to the
database as the superuser.

## Users

People can sign up themselves. A new account is pending until an admin approves it on the
**Users** page (and picks its groups) or rejects it. An admin can also use **Add user** to
create an account with a password.

From the Users page an admin also changes groups, grants admin, disables users (their
sessions and API keys stop at once) and manages API keys. Users manage their own API keys
under **Trade → API Keys**. A key acts as its user, and its secret is shown only once.

```toml
[auth]
enable_signup = true          # offer "Sign up"
default_user_role = "pending" # "user" activates sign-ups at once
```

## Passwords and MFA

Passwords must be 15 to 128 characters and not a common password. An authenticator app
(TOTP) is optional. You turn it on under **Settings → Two-step sign-in** and get ten
one-time recovery codes.

Failed attempts are limited to 5 per account and 20 per IP address in 15 minutes. Ten
consecutive failures lock the account for 15 minutes.

`require_mfa = true` under `[auth.local]` makes the authenticator mandatory. Until a
session has passed it, it can only read: orders, strategies, limits and admin changes need
MFA. API keys and strategy tokens are exempt.

## Groups and grants

To act on a portfolio, someone needs two things: access to the portfolio (view, trade or
manage) and the grant for the action, such as cancelling any order.

Without the grant, OpenOMS refuses with `not granted: <key>`, and the web app hides the
matching controls. Admins (a switch on a user's **Account** tab) skip grant checks, but
they still need portfolio access to trade. The last active admin can't be removed.

### Grants

Open **Organisation → Groups → Default grants** to set what every user gets. A group adds
grants on top of that, so a person has a grant if it's on in the defaults or in any of their
groups. A group can't take a grant away.

| Group | Grant | Controls |
|---|---|---|
| Trading | Place and cancel own orders | own orders |
| Trading | Cancel any order | other people's orders |
| Trading | Allocate block orders | allocation |
| Trading | Trade options and combos | option and combo orders |
| Strategies | Create strategies | new strategies |
| Strategies | Rotate and revoke strategy tokens | tokens, and archiving |
| Risk | See risk limits | reading limits |
| Risk | Set risk limits | changing limits |
| Account | Personal API keys | your own API keys |

Strategy tokens and the host CLI token aren't grant-checked.

### Edit a group

Open a group on **Organisation → Groups**. It has these tabs:

- General: name and description.
- Users: the members.
- Portfolios: the access level per portfolio. If someone is in several groups, the highest
  level applies.
- Grants: the grants this group adds.
- Preview: what its members end up with.

Upgrading to grants doesn't change what existing users can do. The defaults start with own
orders, allocate, options, create strategies, strategy tokens, see limits and personal API
keys. Groups that had manage access on a portfolio at the upgrade also got cancel any order
and set limits. The group of a newly created reported strategy gets the same two.

## Portfolios

Admins create portfolios. Creating one also creates the group `portfolio <code>` with view
access and the creating admin as its only member. It's an ordinary group, so you can raise
its access, add people or delete it. A reported strategy also gets a portfolio of its own,
created along with the strategy.

Open one under **Trading → Portfolios**. It has these tabs:

- Access: who may use it. Add groups or single people, each at View, Trade or Manage. The
  highest level wins.
- Venues: where it may trade.
- General: name and status. Closing a portfolio keeps its orders and history and removes it
  from the web app's trading portfolio list. The status alone doesn't make the order API
  refuse orders.
- Info and History: a summary and the log of changes.

### Venues

A venue is a broker connection.

1. Open the portfolio and go to its **Venues** tab.
2. Tick the venues it may trade on. IBKR also asks for the IBKR account.
3. Save.

A portfolio with no venue can't trade (a strategy's orders use the strategy's own
connection). The order ticket offers only the allowed venues. Removing a venue keeps the
history, and orders already placed keep booking fills. You can't remove a venue that a
strategy uses.

## Single sign-on

```toml
[auth]
public_base_url = "https://oms.example.com"

[auth.oidc]
issuer = "https://login.example.com/realms/company"
client_id = "openoms"
```

Put the client secret in `OMS_OIDC_CLIENT_SECRET`, register the redirect URI
`{public_base_url}/auth/callback` with the provider and restart. **Security → Sign-in**
shows whether discovery works.

An SSO login is matched by issuer and subject. An unknown one gets in only if:

- `merge_accounts_by_email = true` and its verified email matches an account, or
- `[auth.oidc] enable_signup = true`, which creates an account with `default_user_role`
  (pending unless you change it).

:::caution[Merging by email trusts your provider completely]
Anyone your provider vouches for gets the matching account, admins included, without its
password or authenticator. Use it only with a provider you control (a company Entra ID
or Google Workspace), never a public one.
:::

There are three more options:

- `require_amr = ["mfa"]` counts a session as MFA-verified only if the provider reports MFA.
  Without `require_amr`, every SSO login counts as verified.
- `required_claim` and `required_claim_value` refuse logins that lack the claim.
- `[auth] policy = "sso_only"` turns local sign-in off. Set it only after an admin has
  signed in through SSO.

## Recover an admin from the host

```sh
oms auth recover-admin --email you@example.com
# Docker: docker exec <container> oms auth recover-admin --email you@example.com
```

This sets a new one-time password, removes the authenticator and recovery codes, unlocks the
account, signs the admin out everywhere and revokes their API keys. The password must be
changed at sign-in and expires after 24 hours.

The command connects to the database directly as the superuser, so run it where that
database is reachable and supply the password with `--password` or `POSTGRES_PASSWORD`. If
`oms init` started PostgreSQL in Docker, [Updating](/operations/updating/) shows how to read
the password from the container. Inside the Docker Compose container it's already set.

## HTTPS beyond localhost

To use OpenOMS from other machines, set `public_base_url` to an `https://` URL and put TLS
in front (nginx, Caddy, `tailscale serve`). With local accounts, the server refuses to
start if it listens beyond loopback without a `public_base_url`, and browsers drop the
session cookie over plain `http://` on a non-loopback host. With SSO, the server refuses to
start unless the URL is `https://` or both the server and the URL are on loopback.
