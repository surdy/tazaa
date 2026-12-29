#!/bin/sh
# End-to-end check of the apt source in real Debian and Ubuntu containers.
#
# Uses images from early 2024, so once their package lists are fetched many
# upgrades, security ones included, are pending. tazaa runs as an ordinary
# user, as it would at login. Needs network access for `apt-get update`.
#
# Usage: tests/container/apt.sh   (CONTAINER_ENGINE=docker to use docker)
set -eu

engine=${CONTAINER_ENGINE:-podman}
target=x86_64-unknown-linux-musl
images="docker.io/library/debian:bookworm-20240110 docker.io/library/ubuntu:jammy-20240111"

cd "$(dirname "$0")/../.."
cargo build --quiet --release --target "$target"
binary=target/$target/release/tazaa

# Runs inside the container as root; any failed assertion exits non-zero.
inner='
set -eu
fail() { echo "FAIL: $*" >&2; exit 1; }
useradd -m tester
as_user() { su tester -c "$*"; }
cache=/home/tester/.cache/tazaa/apt.json

# --force throughout: a source checked within its interval is otherwise skipped.

# Never fetched: nothing to compare against, and status must say so.
as_user "tazaa refresh --force"
out=$(as_user "tazaa status")
echo "$out"
echo "$out" | grep -q "apt: up to date" || fail "expected nothing pending before any fetch"
echo "$out" | grep -q "never been fetched" || fail "expected never-fetched note"

# Fresh lists: old image, so upgrades and security fixes are pending.
apt-get update -qq >/dev/null
as_user "tazaa refresh --force"
out=$(as_user "tazaa status")
echo "$out"
echo "$out" | grep -Eq "apt: [0-9]+ updates" || fail "expected pending updates"
echo "$out" | grep -Eq "^  libc6 +[^ ]+ -> [^ ]+  \([a-z]+-security\)" || fail "expected libc6 from the security pocket"
echo "$out" | grep -q "apply: sudo apt upgrade" || fail "expected apply hint"
echo "$out" | grep -q "note: package lists" && fail "fresh lists reported stale"
grep -q "\"severity\": \"critical\"" "$cache" || fail "expected a critical update in the cache"

# Stale lists and a pending reboot.
for p in /var/lib/apt/lists /var/lib/apt/lists/partial /var/lib/apt/periodic/update-success-stamp; do
  [ -e "$p" ] && touch -d "10 days ago" "$p"
done
touch /var/run/reboot-required
as_user "tazaa refresh --force"
out=$(as_user "tazaa status")
echo "$out"
echo "$out" | grep -q "note: package lists are 10 days old" || fail "expected stale-lists note"
echo "$out" | grep -q "reboot needed" || fail "expected reboot flag"
echo PASS
'

status=0
for image in $images; do
  echo "=== $image"
  id=$($engine create "$image" sh -c "$inner")
  $engine cp "$binary" "$id:/usr/local/bin/tazaa"
  if ! $engine start -a "$id"; then
    echo "=== FAILED: $image" >&2
    status=1
  fi
  $engine rm -f "$id" >/dev/null
done
exit $status
