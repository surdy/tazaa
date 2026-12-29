#!/bin/sh
# End-to-end check of `tazaa apt enable-refresh` in real Debian and Ubuntu
# containers, run as an ordinary user with passwordless sudo, as on a
# workstation. Containers have no running systemd, so this covers the path
# where the config is written and the timer is only explained; the systemd
# path is covered by the fakes in tests/apt_helper.rs. On Debian it then runs
# apt's own daily job to show the setting makes it refresh the lists. The
# Ubuntu image switches all periodic jobs off (APT::Periodic::Enable "0"),
# which tazaa must refuse to override. Needs network access to install sudo.
#
# Usage: tests/container/apt-helper.sh   (CONTAINER_ENGINE=docker to use docker)
set -eu

engine=${CONTAINER_ENGINE:-podman}
target=x86_64-unknown-linux-musl

cd "$(dirname "$0")/../.."
cargo build --quiet --release --target "$target"
binary=target/$target/release/tazaa

# Runs inside the container as root; any failed assertion exits non-zero.
debian='
set -eu
fail() { echo "FAIL: $*" >&2; exit 1; }
conf=/etc/apt/apt.conf.d/99tazaa-periodic
apt-get update -qq >/dev/null
apt-get install -qq -y sudo >/dev/null
useradd -m tester
echo "tester ALL=(ALL) NOPASSWD:ALL" > /etc/sudoers.d/tester
as_user() { su tester -c "$*"; }
periodic() { apt-config shell V "$1"; }

[ -z "$(periodic APT::Periodic::Update-Package-Lists)" ] || fail "expected the refresh to start unset"

# The stale-lists note points at the helper.
rm -rf /var/lib/apt/lists/*
as_user "tazaa refresh --force"
as_user "tazaa status" | grep -q "tazaa apt enable-refresh" || fail "expected the note to name the helper"

# No terminal and no --yes: refuse, change nothing.
if out=$(as_user "tazaa apt enable-refresh </dev/null" 2>&1); then fail "expected a refusal: $out"; fi
echo "$out"
echo "$out" | grep -q "re-run with --yes" || fail "expected a hint to use --yes"
[ ! -e "$conf" ] || fail "refusal wrote $conf"

out=$(as_user "tazaa apt enable-refresh --dry-run")
echo "$out" | grep -q "Dry run: nothing changed." || fail "expected a dry run"
[ ! -e "$conf" ] || fail "dry run wrote $conf"

out=$(as_user "tazaa apt enable-refresh --yes")
echo "$out"
echo "$out" | grep -q "^+ sudo install -m 0644 -o root -g root .* $conf$" || fail "expected the install command to be printed"
echo "$out" | grep -q "could not be checked or enabled" || fail "expected the no-systemd note"
[ "$(periodic APT::Periodic::Update-Package-Lists)" = "V='"'"'1'"'"'" ] || fail "effective value not 1"
[ -z "$(periodic APT::Periodic::Unattended-Upgrade)" ] || fail "Unattended-Upgrade was touched"
[ "$(stat -c "%U:%G %a" "$conf")" = "root:root 644" ] || fail "wrong owner or mode: $(stat -c "%U:%G %a" "$conf")"
cat > /tmp/expected <<EOF
// Written by \`tazaa apt enable-refresh\`: refresh the package lists once a
// day, via apt-daily.timer. This only downloads the lists; it does not
// install anything (that is APT::Periodic::Unattended-Upgrade, left alone).
// Delete this file to undo.
APT::Periodic::Update-Package-Lists "1";
EOF
cmp /tmp/expected "$conf" || fail "unexpected contents of $conf"
ls /tmp/tazaa-apt-periodic-* 2>/dev/null && fail "staged copy left behind"

out=$(as_user "tazaa apt enable-refresh --yes")
echo "$out" | grep -q "already enabled" || fail "expected already-enabled on the second run"

# What apt-daily.service runs: with the setting on, it fetches the lists.
/usr/lib/apt/apt.systemd.daily update
[ -e /var/lib/apt/periodic/update-stamp ] || fail "the daily job did not refresh the lists"
ls /var/lib/apt/lists | grep -q InRelease || fail "no lists fetched by the daily job"
as_user "tazaa refresh --force"
as_user "tazaa status" | grep -q "note: package lists" && fail "lists still reported stale"
echo PASS
'

ubuntu='
set -eu
fail() { echo "FAIL: $*" >&2; exit 1; }
useradd -m tester
if out=$(su tester -c "tazaa apt enable-refresh --yes" 2>&1); then fail "expected a refusal: $out"; fi
echo "$out"
echo "$out" | grep -q "APT::Periodic::Enable is \"0\"" || fail "expected the Enable=0 refusal"
[ ! -e /etc/apt/apt.conf.d/99tazaa-periodic ] || fail "refusal wrote the file"
echo PASS
'

status=0
check() {
  image=$1 script=$2
  echo "=== $image"
  id=$($engine create "$image" sh -c "$script")
  $engine cp "$binary" "$id:/usr/local/bin/tazaa"
  if ! $engine start -a "$id"; then
    echo "=== FAILED: $image" >&2
    status=1
  fi
  $engine rm -f "$id" >/dev/null
}
check docker.io/library/debian:bookworm-20240110 "$debian"
check docker.io/library/ubuntu:jammy-20240111 "$ubuntu"
exit $status
