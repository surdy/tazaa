# Plugins

A plugin adds an update source without changing tazaa. It is any executable
in

    $XDG_CONFIG_HOME/tazaa/providers.d/     (default ~/.config/tazaa/providers.d/)

that prints a report as JSON. `tazaa refresh` runs it like a built-in source:
same interval, timeout, cache, `tazaa status` and banner treatment.

## Name and id

The file name without one extension is the plugin's id: `rustup.sh` is
`rustup`. The id names its cache file and its `[sources.<id>]` config table.
It must be lowercase letters, digits, `-` and `_` (at most 64).

`tazaa refresh` skips, and says why on stderr, files that are not executable,
are hidden, look like editor or package-manager leftovers (`~`, `#name#`,
`.bak`, `.old`, `.orig`, `.rej`, `.swp`, `.tmp`, `.rpmnew`, `.rpmsave`,
`.dpkg-*`), have an invalid id, reuse a built-in id (`flatpak`, `brew`,
`image`, `fwupd`, `apt`, ...) or share an id with another plugin (all of them
are skipped). The banner never shows any of this.

## Running

The plugin is run directly (never through a shell) with no arguments, stdin
from `/dev/null`, `LC_ALL=C`, and in a process group of its own. When its
timeout passes, the whole group is killed. A plugin that is removed is
forgotten at the next refresh.

- Exit 0 and a valid report on stdout: a successful check.
- Non-zero exit: a failed check; the first non-empty line of stderr is the
  message shown by `tazaa status` (control characters removed, at most 500
  characters).
- Invalid output, or no output: a failed check naming the problem.

A failing plugin affects no other source.

## Report

```json
{
  "items": [
    {
      "name": "stable-x86_64-unknown-linux-gnu",
      "current": "1.99.1",
      "available": "1.101.0",
      "severity": "normal",
      "detail": "released 2026-12-22"
    }
  ],
  "reboot_required": false,
  "apply_hint": "rustup update",
  "notes": ["anything worth knowing about this check"]
}
```

| Field | Type | Default | |
|---|---|---|---|
| `items` | list of objects | `[]` | one per pending update; empty means up to date |
| `items[].name` | string | required | |
| `items[].current` | string | none | installed version |
| `items[].available` | string | none | version on offer |
| `items[].severity` | `"normal"` or `"critical"` | `"normal"` | critical items are named in the banner |
| `items[].detail` | string | none | shown in brackets after the item |
| `reboot_required` | bool | `false` | |
| `apply_hint` | string | none | the command that applies the updates; shown, never run |
| `notes` | list of strings | `[]` | |

`null` is the same as leaving a field out. Unknown fields are ignored, so a
plugin may print more than this. A wrong type fails the check with a message
naming the field, e.g. ``"`items[0].name` must be a string"``.

Output is treated as untrusted text: control characters are removed from
every string, strings are cut at 200 characters (notes at 500), at most 500
items and 20 notes are kept (a note says how many items were dropped), and
more than 1 MiB of output fails the check.

## Configuration

A plugin's table takes `enabled`, `interval` and `timeout` exactly like a
built-in source (defaults: auto, 6h, 2m). Every other key is passed to the
plugin as an environment variable `TAZAA_OPT_<KEY>`, the key upper-cased
with `-` turned into `_`; strings are passed as they are, any other value as
JSON (`3`, `true`, `["a","b"]`).

```toml
[sources.rustup]
interval = "1d"
channels = "stable nightly"   # the plugin sees TAZAA_OPT_CHANNELS
```

Keys may only use letters, digits, `_` and `-`. A table for an id that is
neither built in nor present in `providers.d` is reported as a typo.

## Security

Plugins are your own programs, in your own config directory, run as you. To
keep someone else from planting one, tazaa runs nothing from a
`providers.d` that is not owned by you or is writable by everyone, and skips
any plugin file (or symlink target) that is not owned by you or is writable
by everyone. No plugin output or option is ever passed through a shell.

## Example

[`examples/rustup.sh`](../examples/rustup.sh) reports Rust toolchains with a
newer release, in plain POSIX sh:

```sh
mkdir -p ~/.config/tazaa/providers.d
cp examples/rustup.sh ~/.config/tazaa/providers.d/
chmod +x ~/.config/tazaa/providers.d/rustup.sh
tazaa status --refresh
```

```
rustup: 1 update (checked just now)
  stable-x86_64-unknown-linux-gnu  1.99.1 -> 1.101.0  (released 2026-12-22)
  apply: rustup update
```
