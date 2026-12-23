# Paths and settings

Status: as-built (2026-11-19). Code: `crates/idfon-config`.

## Where things live

| what | default | with `--profile p` / `IDFON_PROFILE=p` |
| --- | --- | --- |
| home (config, models, records) | `$IDFON_HOME`, else `~/.idfon` | same |
| daemon data (identity keys, peers, state) | macOS: `~/Library/Application Support/Idfon/daemon`; Linux: `<home>/daemon` | `…/Idfon/profiles/p`; `<home>/profiles/p` |
| socket + daemon log | `/tmp/idfon/` | `/tmp/idfon-p/` |
| config file | `<home>/config.toml` | same |

- With `IDFON_HOME` set, daemon data lives under it on every platform.
- The macOS data dir is the one the Mac app has always used, so the CLI and
  the app now open the same identity whichever starts the daemon first.
  Before this, a CLI-started daemon kept its identity in `/tmp/idfon`, which
  macOS clears.
- Nothing is taken over from `/tmp`: the one-time move of a pre-move profile
  is gone (2026-12-23), since any user of the machine could plant one there.
- The socket's directory is this user's alone (0700). One in `/tmp` that
  another user made, or a link, is refused with an error naming `--socket`;
  clients refuse a socket another user owns. The data dir is 0700 too.
- A custom `--socket` keeps its data next to it, as before (tests and
  fixtures rely on this).
- `idfon config path` prints all four for the active profile.

## Settings

Each setting has one name: an env var and a `config.toml` key. The env var
wins; the file is the persisted value; per-run flags (`--relay-urls`, …)
beat both. `idfon config show` prints every setting with its value (secrets
masked) and source.

`idfon config set KEY VALUE` / `idfon config unset KEY` edit the file in
place. KEY is the file key (`edge.url`) or the env var (`IDFON_EDGE_URL`).
Comments and layout are kept, `true`/`false` and integers are stored typed,
and the file is written atomically with owner-only permissions (it can hold
tokens). A running daemon reads the file at start, so `idfon shutdown` to
apply.

```toml
# ~/.idfon/config.toml
[relay]
urls = "https://relay.example:8443"
only = false
# which paths file transfers and call media may use (docs/relay-config.md)
bulk = "auto"     # auto | direct-only | any
media = "any"     # any | direct-only

[edge]
url = "https://idfon.net"

[daemon]
idle_exit_secs = 300
```

The full list is `idfon_config::SETTINGS` (relay, edge, files, mcp, daemon,
endpoint). Libraries never read settings on their own: e.g. the endpoint port
applies only where a binary opts in (`IrohTransport::builder().port_from_config()`).
To add a setting: add a row there, then read it with `idfon_config::get("IDFON_…")`
(or `flag` for booleans: `1|true|yes|on` / `0|false|no|off`). It appears in
`config show` automatically.

`~/.idfon/relay.conf` is still read for `[relay]` keys `config.toml` leaves
unset.

## Not covered yet

- Env vars outside `SETTINGS` (voice, telemetry, test knobs, deploy inputs) still
  read the environment directly.
- The apps keep their own UserDefaults settings (`docs/relay-config.md`).
