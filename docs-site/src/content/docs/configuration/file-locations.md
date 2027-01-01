---
title: Config file locations
description: Where oms looks for oms.toml and .env, and where oms init writes them.
---

`oms` looks in fixed places for its config, so you can run it from a shell, systemd, cron
or `sudo` without first changing to a particular directory.

## Search order

The first file that exists wins:

1. `$OMS_CONFIG`, if set. It's used even if the file doesn't exist yet.
2. `./oms.toml` in the current directory.
3. `~/.config/oms/oms.toml`, or `$XDG_CONFIG_HOME/oms/oms.toml` when `XDG_CONFIG_HOME` is
   set.
4. `/etc/oms/oms.toml`, for a machine-wide install.

If none of these exists, OpenOMS runs on built-in defaults. If it then can't reach its
database, the error lists every location it searched.

## Where `oms init` writes

`oms init` writes to `$OMS_CONFIG` if set, otherwise to the per-user location,
`~/.config/oms/oms.toml`, creating the directory with mode `0700` and the file with mode
`0600`.

It doesn't write `/etc/oms/oms.toml` on its own, because that needs root. For a
machine-wide install, run `oms init` as usual and move the file there yourself:

```sh
sudo mkdir -p /etc/oms
sudo mv ~/.config/oms/oms.toml /etc/oms/oms.toml
```

Make sure the user that runs OpenOMS can read the file and nobody else can.

`oms init` refuses to run if it finds an existing config in the search order above, so that
you don't end up with two files holding different master keys. If `OMS_CONFIG` is set, it
checks only that path.

## `.env` files

You can keep environment variables in a `.env` file (`KEY=value` lines). `oms` loads two:

1. the `.env` in the current directory, or the nearest one in a parent directory;
2. the `.env` next to the config file found above, such as `~/.config/oms/.env`.

Neither overrides a variable that's already set in the environment, and the first file wins
over the one beside the config.

Use `.env` for settings with no `oms.toml` key, such as `OMS_OIDC_CLIENT_SECRET` or
`OMS_SYNC_ON_BOOT`. See [the reference](/configuration/reference/#other-environment-variables).
