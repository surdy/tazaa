#!/bin/sh
# Follows the README from nothing to a working banner and back, as a new
# unprivileged user in a clean Debian container, with the stock /etc/skel
# startup files: the binary in ~/.local/bin, first run, `tazaa install`, an
# interactive login shell on a pseudo-terminal (as over ssh) that must show
# the banner when something is pending and print nothing extra when nothing
# is, then `tazaa uninstall`, which must leave ~/.bashrc as it was. Debian's
# ~/.profile reads ~/.bashrc before it puts ~/.local/bin on PATH, so the
# login shell also proves that the hook runs the binary by its full path;
# moving the binary away must leave that shell silent, and `tazaa doctor`
# must say why. The README's commands are quoted in the comments below;
# keep the two in step. The container has no systemd, so this also covers
# install and uninstall without a user manager. Needs no network.
#
# Usage: tests/container/install.sh   (CONTAINER_ENGINE=docker to use docker)
set -eu

engine=${CONTAINER_ENGINE:-podman}
target=x86_64-unknown-linux-musl
image=docker.io/library/debian:bookworm-20240110

cd "$(dirname "$0")/../.."
cargo build --quiet --release --target "$target"
binary=target/$target/release/tazaa

# Runs inside the container as root; any failed assertion exits non-zero.
# The binary is at /tmp/tazaa, standing in for target/release/tazaa.
inner='
set -eu
fail() { echo "FAIL: $*" >&2; exit 1; }
useradd -m -s /bin/bash tester
# A login shell for each step, as a new ssh session would be.
as_user() { su - tester -c "$*"; }
# An interactive login shell on a pseudo-terminal that runs one command and
# exits; prints everything it wrote, without carriage returns. The command
# prints "session-ok" on a line of its own (the terminal echoes the command
# itself as "echo session-ok"), proving the shell got past its startup files.
session() {
  printf "echo session-ok; exit\n" | su - tester -c "script -qec \"bash -il\" /dev/null" | tr -d "\r"
}
started() { echo "$1" | grep -qx "session-ok" || fail "the shell did not finish starting: $1"; }
plugins=/home/tester/.config/tazaa/providers.d
rc=/home/tester/.bashrc
units=/home/tester/.config/systemd/user

# README, Install:
#   install -Dm755 target/release/tazaa ~/.local/bin/tazaa
as_user "install -Dm755 /tmp/tazaa ~/.local/bin/tazaa"
# README, Put it on PATH: on Debian the stock ~/.profile adds ~/.local/bin at
# login once it exists. ~/.bashrc stays as /etc/skel made it.
cmp /etc/skel/.bashrc "$rc" || fail "~/.bashrc is not the stock one"
cp "$rc" /tmp/bashrc.orig
before=$(session)
started "$before"
#   command -v tazaa   (in a new shell)
[ "$(as_user "command -v tazaa")" = /home/tester/.local/bin/tazaa ] || fail "tazaa is not on PATH"

# README, First run:
#   tazaa refresh
#   tazaa
as_user "tazaa refresh" || fail "tazaa refresh failed"
out=$(as_user "tazaa")
echo "$out"
echo "$out" | grep -q "^apt: up to date" || fail "expected the apt source in the status"

# README, Show the banner in every new shell:
#   tazaa install
status=0
out=$(as_user "tazaa install" 2>&1) || status=$?
echo "$out"
# No systemd user manager here: the units and the hook are still written,
# and the exit status says the timer is not running.
[ "$status" = 1 ] || fail "expected exit status 1 without systemd, got $status"
echo "$out" | grep -q "the timer is not running" || fail "expected the timer note"
echo "$out" | grep -q "Added the shell hook to $rc" || fail "expected the hook to be added"
[ -f "$units/tazaa-refresh.service" ] || fail "no service unit"
[ -f "$units/tazaa-refresh.timer" ] || fail "no timer unit"
grep -q "^ExecStart=\"/home/tester/.local/bin/tazaa\" refresh$" "$units/tazaa-refresh.service" || fail "service does not run the binary on PATH"
# The hook runs the binary by its full path (q is a single quote).
q=$(printf "\047")
exe=/home/tester/.local/bin/tazaa
cat > /tmp/block <<EOF

# >>> tazaa: show pending updates at shell start (added by \`tazaa install\`) >>>
if [ -x $q$exe$q ]; then eval "\$($q$exe$q init bash 2>/dev/null)"; fi
# <<< tazaa <<<
EOF
cat /tmp/bashrc.orig /tmp/block | cmp - "$rc" || fail "~/.bashrc is not the original plus the hook block"

# Nothing pending: the shell prints exactly what it did before install.
[ "$(session)" = "$before" ] || fail "a clean shell printed something extra"

# Something pending, from a plugin as docs/plugins.md describes.
as_user "mkdir -p $plugins"
as_user "cat > $plugins/demo.sh" <<EOF
#!/bin/sh
echo "{\"items\": [{\"name\": \"widget\", \"current\": \"1.0\", \"available\": \"1.1\", \"severity\": \"critical\"}]}"
EOF
as_user "chmod +x $plugins/demo.sh"
as_user "tazaa refresh" || fail "refresh with the plugin failed"
out=$(session)
echo "$out"
started "$out"
echo "$out" | grep -q "Updates pending (run .tazaa. for details):" || fail "no banner when an update is pending"
echo "$out" | grep -q "demo.*1 update, .*1 critical: widget" || fail "the banner does not name the pending update"

# The binary moved away: the shell starts as if tazaa were not installed,
# without a word, and doctor (run from the new place) says why.
as_user "mkdir -p ~/elsewhere && mv $exe ~/elsewhere/tazaa"
[ "$(session)" = "$before" ] || fail "a shell whose hook binary is gone printed something"
out=$(as_user "~/elsewhere/tazaa doctor" 2>&1) || true
echo "$out"
echo "$out" | grep -q "runs $exe (missing)" || fail "doctor does not show the missing hook binary"
echo "$out" | grep -q "warn   the shell hook runs $exe, which is not there any more" || fail "doctor does not warn about the missing hook binary"
as_user "mv ~/elsewhere/tazaa $exe"
echo "$(session)" | grep -q "Updates pending" || fail "no banner once the binary is back"

# Back to nothing pending: silent again.
as_user "cat > $plugins/demo.sh" <<EOF
#!/bin/sh
echo "{\"items\": []}"
EOF
as_user "tazaa refresh --force" || fail "refresh failed"
[ "$(session)" = "$before" ] || fail "a clean shell printed something extra after the update went away"

# README, Uninstall:
#   tazaa uninstall
out=$(as_user "tazaa uninstall" 2>&1) || fail "tazaa uninstall failed: $out"
echo "$out"
cmp /tmp/bashrc.orig "$rc" || fail "~/.bashrc is not back to what it was"
[ ! -e "$units/tazaa-refresh.service" ] || fail "service unit left behind"
[ ! -e "$units/tazaa-refresh.timer" ] || fail "timer unit left behind"
[ "$(session)" = "$before" ] || fail "the shell is not back to what it was"
echo PASS
'

id=$($engine create "$image" sh -c "$inner")
$engine cp "$binary" "$id:/tmp/tazaa"
status=0
$engine start -a "$id" || status=1
$engine rm -f "$id" >/dev/null
[ $status = 0 ] || echo "=== FAILED: $image" >&2
exit $status
