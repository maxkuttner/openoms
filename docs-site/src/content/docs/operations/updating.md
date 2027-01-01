---
title: Updating
description: Move to a new release with oms update, migrate and restart, or roll back.
---

## Update

```sh
oms update
```

:::note[On v0.2.0?]
`oms update` arrived after v0.2.0. On that version, update once by re-running the
installer (`curl -fsSL https://openoms.dev/install.sh | sh`); from then
on, `oms update` works.
:::

`oms update` looks up the latest release and downloads the binary for your platform
(macOS on Apple silicon or Linux on x86_64) along with the release's `SHA256SUMS`. It
stops on a checksum mismatch. It then runs the new binary to check that it reports the
expected version, and only then puts it in place of the old one. The swap is a rename
within the same directory, so an interrupted update leaves the old binary untouched.

```text
updating oms 0.2.0 → 0.3.0 (x86_64-unknown-linux-gnu)
checksum ok; replaced /home/you/.local/bin/oms
```

`oms update` leaves the database and the running server alone, so finish the update
yourself:

1. **Apply any new migrations.** Starting the server never migrates the database, so
   run:

   ```sh
   oms database migrate
   ```

   It connects as the Postgres superuser. If `oms init` started PostgreSQL in Docker
   for you, that password was generated and lives in the container:

   ```sh
   POSTGRES_PASSWORD="$(docker exec oms-postgres printenv POSTGRES_PASSWORD)" oms database migrate
   ```

2. **Restart the server** so it runs the new binary. Until then it keeps executing the
   old one.

## Check without installing

```sh
oms update --check
```

Prints whether a newer release exists, and changes nothing.

## A specific version, or a rollback

```sh
oms update --version v0.2.0
```

This installs exactly that release, including an older one. Migrations only go forward,
so rolling the binary back does not undo `oms database migrate`.

## Built from source?

`oms update` refuses to replace a binary built from a checkout (one under a cargo
`target/` directory). Update it the way you built it:

```sh
git pull
(cd clients/web && npm ci && npm run build)
cargo build --release
```

## Running in a container?

`oms update` also refuses to replace the binary inside the published Docker image. The
`compose.yaml` from a release is pinned to that release's image, so first download the new
release's `compose.yaml` into the same directory, or set `OMS_VERSION` in `.env`. Then pull
the new image, migrate and restart:

```sh
docker compose pull && docker compose run --rm oms database migrate && docker compose up -d
```

`oms update --check` still works both here and in a source build.

## Reinstalling instead

The installer works for updates too. It installs the latest release unless you set
`OMS_VERSION`:

```sh
curl -fsSL https://openoms.dev/install.sh | sh
```
