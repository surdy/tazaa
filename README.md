# tazaa

[![CI](https://github.com/surdy/tazaa/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/surdy/tazaa/actions/workflows/ci.yml)

Tells you at shell start which updates your machine is waiting on.

When you open a terminal or log in over ssh, tazaa prints a short summary of
pending updates from your distro's packages, the system image, firmware,
Flatpak and Homebrew, and says which ones are critical. When nothing is
pending it prints nothing.

- [What it does and does not do](#what-it-does-and-does-not-do)
- [What it looks like](#what-it-looks-like)
- [Install](#install)
- [First run](#first-run)
- [Show the banner in every new shell](#show-the-banner-in-every-new-shell)
- [How the cache stays fresh](#how-the-cache-stays-fresh)
- [Commands](#commands)
- [Configuration](#configuration)
- [Sources](#sources)
- [What counts as critical](#what-counts-as-critical)
- [Troubleshooting: `tazaa doctor`](#troubleshooting-tazaa-doctor)
- [apt: refreshing the package lists](#apt-refreshing-the-package-lists)
- [Plugins](#plugins)
- [Uninstall](#uninstall)
- [Limitations](#limitations)
- [Licence](#licence)

## What it does and does not do

- It only reports. It never installs, upgrades or downloads updates. For each
  source it prints the command that would apply the updates, for you to run.
- It runs as your user and never needs root. Nothing is installed
  system-wide. The one exception is opt-in and Debian/Ubuntu only:
  [`tazaa apt enable-refresh`](#apt-refreshing-the-package-lists) uses
  `sudo` to turn on apt's own daily list refresh.
- The banner never waits on a slow check. It only reads a cache. The checks
  run in the background and the next shell shows what they found.
- It works on Linux only, for now.

## What it looks like

The banner, printed when an interactive shell starts:

```
Updates pending (run `tazaa` for details):
  fwupd  3 updates, 2 critical: UEFI CA, UEFI dbx
  image  1 update, reboot needed
```

The detailed status, from `tazaa` (the same as `tazaa status`):

```
brew: up to date (checked just now)

flatpak: up to date (checked just now)

fwupd: 3 updates, 2 critical (checked just now)
  System Firmware  1.33.1 -> 1.36.0  (low urgency, reboots to apply)
! UEFI CA          2011 -> 2023  (high urgency, reboots to apply)  critical: marked by fwupd
! UEFI dbx         20230501 -> 20250507  (high urgency, reboots to apply)  critical: marked by fwupd
  apply: fwupdmgr update

image: 1 update, reboot needed (checked just now)
  ghcr.io/ublue-os/aurora-dx-nvidia-open:stable  45.20261222.1 -> 45.20261229.1  (security advisories: 2 low, 2 moderate)
  note: packages: 155 upgraded, 1 removed
  apply: systemctl reboot
```

Both are from a Fedora Atomic machine with a new image staged and firmware
updates on offer. "reboot needed" means an update has already been applied
and takes effect at the next boot.

## Install

Each [release](https://github.com/surdy/tazaa/releases) has a static binary
for x86_64 and aarch64 Linux that runs on any distro. This downloads the
latest one into `~/.local/bin`:

```sh
mkdir -p ~/.local/bin
curl -fsSL "https://github.com/surdy/tazaa/releases/latest/download/tazaa-$(uname -m)-linux.tar.gz" \
  | tar -xz -C ~/.local/bin tazaa
```

To update, run it again. Each release also has a `SHA256SUMS` file if you
want to check the download first.

### Build from source

You need a recent stable Rust toolchain (from [rustup](https://rustup.rs)
or your distro) and a C linker.

Build and install straight from GitHub:

```sh
cargo install --git https://github.com/surdy/tazaa
```

This puts `tazaa` in `~/.cargo/bin`.

Or build from a clone and copy the binary into `~/.local/bin`:

```sh
git clone https://github.com/surdy/tazaa
cd tazaa
cargo build --release
install -Dm755 target/release/tazaa ~/.local/bin/tazaa
```

(`cargo install --path .` in the clone installs to `~/.cargo/bin` instead.)

### Put it on PATH

So that you can type `tazaa`, its directory must be on PATH. (The shell
hook does not need this: it runs the binary by its full path.)

- `~/.cargo/bin`: rustup's installer adds it in `~/.bashrc`. With your
  distro's Rust, add `export PATH="$HOME/.cargo/bin:$PATH"` to `~/.bashrc`.
- `~/.local/bin` on Fedora: the default `~/.bashrc` adds it.
- `~/.local/bin` on Debian and Ubuntu: the default `~/.profile` adds it at
  login if it exists, so log in again after creating it.

Then, in a new shell, check that it is found:

```sh
command -v tazaa
```

## First run

Run the checks, then show what they found:

```sh
tazaa refresh
tazaa
```

`tazaa refresh` runs the checks that apply to this machine and writes the
results to `~/.cache/tazaa` (`$XDG_CACHE_HOME/tazaa`). A check can take a few
seconds. `tazaa` with no command shows the cache and runs no checks;
`tazaa status --refresh` checks every source first.

## Show the banner in every new shell

```sh
tazaa install
```

This does two things, both for your user only:

1. It writes two systemd user units to `~/.config/systemd/user/`:
   `tazaa-refresh.service`, which runs `tazaa refresh` at low priority, and
   `tazaa-refresh.timer`, which starts it a few minutes after your user
   session starts and then hourly. It enables the timer and starts a first
   refresh.
2. It adds the shell hook for your login shell (`$SHELL`): bash, zsh or
   fish (bash if it is something else). For bash, this block goes at the
   end of `~/.bashrc`:

   ```sh
   # >>> tazaa: show pending updates at shell start (added by `tazaa install`) >>>
   if [ -x '/home/you/.local/bin/tazaa' ]; then eval "$('/home/you/.local/bin/tazaa' init bash 2>/dev/null)"; fi
   # <<< tazaa <<<
   ```

   For zsh, the same block, with `init zsh`, goes at the end of
   `~/.zshrc` (`$ZDOTDIR/.zshrc` if you set `ZDOTDIR`). For fish, tazaa
   writes a file of its own, `~/.config/fish/conf.d/tazaa.fish`, which fish
   reads at every start; `config.fish` is not touched.

The hook prints the banner only in an interactive shell whose input and
output are a terminal, so scripts, `scp` and `ssh host command` are not
affected.

Running `tazaa install` again is safe: it updates the units and the hook in
place, including a hook written by an older version.

### Other shells

To choose the shells yourself, name them; `--shell` can be repeated:

```sh
tazaa install --shell zsh --shell fish
```

Without `--shell`, a later `tazaa install` also keeps up to date the hooks
it added earlier for other shells.

### Adding the hook by hand

`tazaa init bash`, `tazaa init zsh` and `tazaa init fish` print exactly what
the hook runs. To add it yourself, put `eval "$(tazaa init bash)"` in
`~/.bashrc` (`init zsh` in `~/.zshrc`), or `tazaa init fish | source` in
`config.fish`. `tazaa install` leaves a hook you added yourself alone and
does not add a second one.

### Moving or updating the binary

The hook and the timer run the binary by its full path. That is why the
banner shows even where `~/.bashrc` runs before PATH is complete, as on an
ssh login to Debian or Ubuntu.

- Replacing the binary in the same place needs nothing else.
- If `tazaa` was found through a symlink, the hook keeps the symlink, so
  re-pointing it at a new version needs nothing else for the hook. Run
  `tazaa install` again to update the timer.
- If you move or delete the binary, shells start silently and the timer
  skips its runs. Run `tazaa install` again from the new place. `tazaa
  doctor` reports a hook whose binary is gone.

### Without systemd

`tazaa install --no-timer` adds only the hook. On a machine without a systemd
user instance (a container, WSL without systemd, some minimal distros)
`tazaa install` does the same by itself: it says that it skipped the timer
and succeeds. Shells then keep the cache fresh themselves, as described
below. If systemd is there but enabling the timer fails, `tazaa install`
still adds the hook, and exits with status 1.

## How the cache stays fresh

Every source has an interval: 6 hours by default, 1 day for firmware. A
refresh only checks the sources that are due. Two things start a refresh:

- **The timer**, a few minutes after your user session starts and then
  every hour.
- **A new shell.** The banner prints from the cache and, if any source is
  due, starts a refresh in the background without waiting for it, at most
  once every 5 minutes. Its results show in the next shell.

A failed check is retried after 15 minutes.

### After you apply updates

- **With a reboot** (firmware, a new image, a kernel): a source last checked
  before the machine booted is due whatever its interval, so the timer's
  first run, or your first shell, checks it again. The first shell may still
  show the old result; the next one has the new.
- **Without a reboot** (`brew upgrade`, `flatpak update`, `sudo dnf
  upgrade`, `sudo apt upgrade`): the updates are still reported until that
  source's next check, up to its interval later. To check every source now:

  ```sh
  tazaa refresh --force
  ```

### Logging out during a refresh

When a systemd user manager is running, a refresh started by a new shell
runs as a user service (the installed one, or a transient one through
`systemd-run`), so it is not killed at logout on systems with
`KillUserProcesses=yes`. Otherwise it runs in the login session, and `tazaa
doctor` warns if logind would end it at logout.

## Commands

| Command | What it does |
|---|---|
| `tazaa`, `tazaa status` | Show pending updates in detail, from the cache. `--refresh` checks every source first. |
| `tazaa refresh` | Check every source that is due and update the cache. `--force` checks every source. Exits with status 3 when a source's check failed. |
| `tazaa banner` | Print the compact banner from the cache; silent when nothing is pending. |
| `tazaa install` | Add the timer and the shell hook. `--shell`, `--no-timer`. |
| `tazaa uninstall` | Remove the timer and the shell hooks. |
| `tazaa init <shell>` | Print the shell hook for bash, zsh or fish. |
| `tazaa doctor` | Explain what tazaa sees and what is wrong. |
| `tazaa apt enable-refresh` | Turn on apt's daily list refresh (Debian/Ubuntu; uses `sudo`). |

Interrupting a refresh (Ctrl-C) stops the checks it started.

## Configuration

The config file is `~/.config/tazaa/config.toml`
(`$XDG_CONFIG_HOME/tazaa/config.toml`). It is optional: without it every
source runs when it is detected, with its default interval and timeout. Every
key is optional. A typo in a source name or option is reported as an error by
`tazaa status` and `tazaa refresh`. The banner never reports config errors: it
uses what it can read, and the defaults if the file does not parse.

```toml
# Every source takes enabled, interval and timeout.
[sources.flatpak]
enabled = "auto"   # "auto" (the default): run if detected; true: always run; false: never
interval = "6h"    # re-check at most this often: "90s", "30m", "1d", "1h30m"
timeout = "2m"     # stop a check that takes longer than this

[sources.fwupd]
interval = "1d"    # the default for firmware

# Some sources have options of their own.
[sources.brew]
update_first = true           # run `brew update` before `brew outdated` (default true)
check_vulnerabilities = false # true: mark formulae `brew vulns` reports as vulnerable critical (default false)

[sources.dnf]
force_on_image_based = false # check dnf even on an image-based system (default false)

[sources.apt]
stale_after = "7d"           # note when the package lists are older than this (default 7d)

[rules]
watchlist = ["openssl*", "kernel*", "brew:git", "flatpak:org.mozilla.*"]
pending_longer_than = "14d"        # off unless set
reboot_pending_longer_than = "3d"  # off unless set
```

Rules are applied when the cache is read, so a change to `[rules]` shows in
the next shell without a refresh. A change to a source's interval or options
takes effect at the next refresh.

## Sources

| Source | Used when | What it runs | Critical when | Apply hint |
|---|---|---|---|---|
| `flatpak` | `flatpak` is on PATH | `flatpak remote-ls --updates` and `flatpak list`, for the user and system installations | only by [rules](#what-counts-as-critical) | `flatpak update` |
| `brew` | `brew` is on PATH | `brew update --quiet` (unless `update_first = false`), then `brew outdated --json=v2`, then, only with `check_vulnerabilities = true`, `brew vulns --json` for the outdated formulae | none by default; with `check_vulnerabilities = true`, the formula has an open vulnerability in OSV.dev, as Homebrew 7.0.10 or later reports it | `brew upgrade` |
| `image` | the system boots from an ostree image (`/run/ostree-booted` exists) and `rpm-ostree` is on PATH | `rpm-ostree status --json` | the staged image carries an Important or Critical security advisory | `systemctl reboot` |
| `fwupd` | `fwupdmgr` is on PATH | `fwupdmgr get-updates --json` and `fwupdmgr get-devices --json` | the release's urgency is high or critical | `fwupdmgr update` |
| `apt` | `apt-get` is on PATH | `apt-get -s --with-new-pkgs upgrade`: a simulation against the lists already fetched | the new version comes from a `-security` suite | `sudo apt upgrade` |
| `dnf` | `dnf5` or `dnf` is on PATH, and the system is not image-based (unless `force_on_image_based = true`) | `dnf check-upgrade`, the security advisories (`dnf5 advisory list` or `dnf updateinfo list`), `rpm -q` for installed versions, and `needs-restarting` for a pending reboot | the package is covered by an Important or Critical security advisory | `sudo dnf upgrade` |

Notes:

- A source whose check fails keeps its error in the cache. `tazaa status`
  shows it; the banner does not.
- `image` reports a new image once it has been downloaded and staged, by
  `rpm-ostree upgrade` or the system's automatic updates. It then says
  "reboot needed".
- `dnf` stays out of the way on image-based Fedora, where the system updates
  as a whole image and the `image` source applies instead.
- `dnf` takes "reboot needed" from dnf's own `needs-restarting` check. On
  dnf4 that comes from `dnf-plugins-core`; without it, upgrades are still
  reported, and `tazaa status` and `tazaa doctor` say the reboot state is
  unknown (the banner stays quiet about it). A failing check is noted the
  same way.
- `apt` never runs `apt update`, which needs root. If the lists were never
  fetched or are older than `stale_after`, `tazaa status` says so. See
  [apt: refreshing the package lists](#apt-refreshing-the-package-lists).

### brew: the vulnerability check

`brew` has no critical signal of its own unless you turn one on:

```toml
[sources.brew]
check_vulnerabilities = true
```

It is off by default because the scan sends the names and versions of your
outdated formulae to OSV.dev. With it on, tazaa asks Homebrew's own scanner
(`brew vulns`, the check behind `brew outdated --vulnerable`; Homebrew
7.0.10 or later) about the outdated formulae, and only when there are some.
This adds about two seconds to the check.

- A formula with any open vulnerability is critical, whatever its severity.
  The item says why, e.g. `(formula, vulnerable: CVE-2026-137992 (high), +5
  more)`.
- Casks are never marked, nor are formulae brew cannot scan (no supported
  source URL, or installed without an SBOM).
- With an older brew, or when the scan fails (for example offline) or would
  overrun the source's timeout, the check reports as it would with the
  option off, with no error.

## What counts as critical

An update is critical when its source says so (the "Critical when" column
above) or when one of your rules says so. Critical updates are named in the
banner and marked with `!` in `tazaa status`, which also says why. Rules can
only make an update critical, never the reverse.

### Watchlist

```toml
[rules]
watchlist = [
    "openssl*",                     # in any source
    "kernel*",
    "brew:git",                     # only in the brew source
    "flatpak:org.mozilla.firefox",
    "image:aurora*",                # the image ghcr.io/ublue-os/aurora...:stable
]
```

A pending update whose name matches an entry is critical. Matching:

- An entry may start with a source id and `:` to match in that source only.
- Patterns are globs matched against the whole name, ignoring case: `*`
  matches any run of characters, `?` exactly one.
- A pattern also matches the last `/`-separated part of a name, and either
  form without a trailing `:suffix`. So `aurora*` matches the image
  `ghcr.io/ublue-os/aurora:stable`, and `libc6` matches apt's `libc6:i386`.
- Flatpak names are full application ids: use `org.mozilla.firefox` or
  `*firefox*`, not `firefox`.

Watch the colon: text before the first `:` that is a plain word (letters,
digits, `-`, `_`) is read as a source id. `libc6:i386` alone is rejected
because `libc6` is not a source; write `apt:libc6:i386`, or just `libc6`.
Likewise write an image tag as `image:aurora:stable`, or just `aurora`.

### Age

```toml
[rules]
pending_longer_than = "14d"
reboot_pending_longer_than = "3d"
```

Both are off unless set.

- `pending_longer_than`: an update that has been pending longer than this is
  critical. `tazaa status` shows how long each update has been pending.
- `reboot_pending_longer_than`: a "reboot needed" that has been waiting
  longer than this is critical.

Each refresh records when it first saw an update or a pending reboot. An
update's clock keeps running while newer versions of it come out, and starts
again once you install any update to that package. A reboot's clock starts
again after you reboot. A failed check does not reset anything.

## Troubleshooting: `tazaa doctor`

```sh
tazaa doctor
```

It explains what tazaa sees, without running any check or writing anything:

- each source's state (active, not applicable, disabled), its last check and
  when the next is due;
- the config and cache locations;
- whether the timer is installed, and the shell hook for your login shell
  and for any other shell that has one;
- whether `tazaa` is on PATH;
- each problem, with the command that fixes it.

It exits non-zero when a source's last check failed or the config is
invalid.

## apt: refreshing the package lists

On Debian and Ubuntu, tazaa can only see updates in package lists that apt
has already fetched. Ubuntu refreshes them daily by default; stock Debian does
not. To turn on apt's own daily refresh:

```sh
tazaa apt enable-refresh
```

It shows what it will change and asks first, then uses `sudo` to write one
file, `/etc/apt/apt.conf.d/99tazaa-periodic`, which sets
`APT::Periodic::Update-Package-Lists "1"`, and enables `apt-daily.timer` if
needed. This only downloads the lists; it never installs anything. Use
`--dry-run` to see the change without making it, and `--yes` to skip the
question. Delete the file to undo. This is the only command that uses `sudo`.

## Plugins

Any executable in `~/.config/tazaa/providers.d/` that prints a report as JSON
is a source, with the same interval, timeout, cache, rules and banner as the
built-in ones. See [docs/plugins.md](docs/plugins.md) for the format and an
example.

## Uninstall

```sh
tazaa uninstall
```

This disables and stops the timer, removes both unit files, removes the
marked block from `~/.bashrc` and `~/.zshrc`, and deletes
`~/.config/fish/conf.d/tazaa.fish` if `tazaa install` wrote it, whichever
shell you are in. It leaves the cache (`~/.cache/tazaa`), the
config and the binary; delete those yourself if you want them gone:

```sh
rm -rf ~/.cache/tazaa ~/.config/tazaa
rm ~/.local/bin/tazaa     # or: cargo uninstall tazaa
```

## Limitations

- Linux only. macOS is planned but not started.
- The shell hook is for bash, zsh and fish only.
- Updates applied without a reboot are still reported until the source's
  next check; `tazaa refresh --force` checks at once.
- `image` reports what rpm-ostree has staged. It does not look for newer
  images that have not been downloaded yet.
- Flatpak publishes no security metadata, and Homebrew's is opt-in and
  covers formulae only, so other updates from them are critical only when a
  watchlist entry or an age rule applies to them.
- The timer needs a systemd user manager. Without one, refreshes happen only
  when a new shell starts one or when you run `tazaa refresh`.
- Unless lingering is enabled for your user (`loginctl enable-linger`),
  systemd stops your user services shortly after your last session ends, so
  a refresh started just before you log out can be cut short. The next
  login checks again.

## Licence

MIT. See [LICENSE](LICENSE).
