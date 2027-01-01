# OpenOMS

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: light)" srcset="brand/logo-light.svg">
    <img alt="OpenOMS" src="brand/logo.svg" width="72">
  </picture>
</p>
<p align="center">
  <a href="https://github.com/maxkuttner/openoms/actions/workflows/build.yml">
    <img alt="Build and Test" src="https://github.com/maxkuttner/openoms/actions/workflows/build.yml/badge.svg">
  </a>
</p>

OpenOMS is an open source order management system for several clients.
It takes orders from the web app, the API and strategies, and checks them against risk limits.
It sends them to brokers and exchanges, and books the fills.
It also keeps positions, prices and P&L in one PostgreSQL database.

```mermaid
flowchart LR
    web["Web app<br/>clients/web"] --> oms
    api["API and FIX clients,<br/>strategies"] --> oms
    oms["OMS binary<br/>src/"] --> gw["gateway crate<br/>crates/gateway<br/>(connectors)"]
    gw --> brokers["Brokers and exchanges"]
    feeds["Market data feeds"] --> gw
    oms --> db[("PostgreSQL")]
```

---

## Install


```sh
curl -fsSL https://openoms.dev/install.sh | sh
oms init     # database (it can start PostgreSQL in Docker), listen address
oms          # starts the OMS on localhost:3001
```

Then open <http://localhost:3001/app/> and create the admin account: on a fresh install the
first account signed up is the admin. Everyone else signs up and waits for your approval, or
you add them on the Users page; an authenticator app and single sign-on with your own identity
provider are optional. See
[Sign-in and users](https://openoms.dev/configuration/login/). The old shared admin password
(`OMS_ADMIN_PASSWORD`, `[server].admin_password`) no longer works.

Prebuilt binaries cover macOS (Apple Silicon) and Linux (x86_64, OpenSSL 3).

## Develop

You need Rust (stable), cmake, a C++ compiler (for the FIX engine), OpenSSL 3, Docker and Node 22.

```sh
git clone git@github.com:maxkuttner/openoms.git && cd openoms
docker compose -f compose.dev.yaml up -d      # a local Postgres 16
(cd clients/web && npm ci && npm run build)   # the web bundle the binary embeds
export OPENSSL_ROOT_DIR=$(brew --prefix openssl@3)   # macOS only
cargo run -- init                             # press Enter through the prompts
cargo run                                     # the OMS on localhost:3001
```

For the web app with hot reload, run `cd clients/web && npm run dev` (localhost:5173).

Run the tests with `cargo test --workspace`.
Tests that need a database are `#[ignore]`.
To run them, set `OMS_TEST_DATABASE_URL` to a throwaway database, then run `cargo test -- --ignored --skip real_docker`.
These tests change the database. Never point them at data you want to keep.
The `real_docker` test replaces the local `oms-postgres` container, so skip it.

## Where next

- [Architecture](docs/contributing/architecture.md): the parts of the OMS and where the code lives.
- [Adding a connector](docs/contributing/adding-a-connector.md): connect a new broker or exchange.
- [User documentation](https://openoms.dev): setup, configuration, trading. The source is in `docs-site/`.

## License

OpenOMS is licensed under the [GNU Affero General Public License v3.0](LICENSE) (AGPL-3.0-only).
Commercial licenses are available for anyone who needs other terms; see [Licensing](https://openoms.dev/licensing/).

Contributions need the [Contributor License Agreement](CLA.md); see [CONTRIBUTING.md](CONTRIBUTING.md).
