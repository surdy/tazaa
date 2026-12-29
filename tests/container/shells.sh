#!/bin/sh
# The zsh and fish hooks, run by the real shells, as a new unprivileged user
# in a clean Debian container whose login shell is zsh: `tazaa install` (for
# $SHELL, so zsh) and `tazaa install --shell fish`; an interactive shell on a
# pseudo-terminal must show the banner when something is pending and print
# nothing extra when nothing is; a non-interactive shell, even on a terminal,
# must stay silent; a moved binary must leave both shells silent; and
# `tazaa uninstall` must leave ~/.zshrc, ~/.bashrc and fish's config as they
# were, with fish's conf.d file gone. Needs the network, for apt-get to
# install zsh and fish.
#
# Usage: tests/container/shells.sh   (CONTAINER_ENGINE=docker to use docker)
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
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq >/dev/null
apt-get install -y -qq --no-install-recommends zsh fish >/dev/null
# Back to the image as it was, with no package lists: otherwise the fresh
# lists make the apt source report updates in the image as pending.
apt-get clean
rm -rf /var/lib/apt/lists/*
useradd -m -s /usr/bin/zsh tester
as_user() { su - tester -c "$*"; }
# An interactive shell ($1: "zsh -i" or "fish -i") on a pseudo-terminal that
# runs one command and exits; prints everything it wrote, without carriage
# returns or escape sequences. "session-ok" on a line of its own proves the
# shell got past its startup files (the terminal echoes the typed command).
session() {
  printf "echo session-ok; exit\n" | su - tester -c "TERM=xterm script -qec \"$1\" /dev/null" \
    | tr -d "\r" | sed "s/\x1b\[[0-9;?]*[a-zA-Z]//g; s/\x1b\][^\x07]*\x07//g; s/\x1b[()][0-9A-Za-z]//g; s/\x1b[=>]//g"
}
started() { echo "$1" | grep -qx "session-ok" || fail "the shell did not finish starting: $1"; }
# A non-interactive shell on a pseudo-terminal, as `ssh -t host cmd` runs.
script_run() { su - tester -c "script -qec \"$1\" /dev/null" | tr -d "\r"; }

h=/home/tester
exe=$h/.local/bin/tazaa
zshrc=$h/.zshrc
fishconf=$h/.config/fish/config.fish
fishfile=$h/.config/fish/conf.d/tazaa.fish
plugins=$h/.config/tazaa/providers.d

as_user "install -Dm755 /tmp/tazaa $exe"
# Startup files of the user, with a fixed prompt and no greeting. zsh
# would otherwise start its new-user wizard.
cat > "$zshrc" <<EOF
# my zshrc
PROMPT="%% "
EOF
mkdir -p "$h/.config/fish"
cat > "$fishconf" <<EOF
set -g fish_greeting
function fish_prompt; echo -n "> "; end
status is-interactive; and echo config-done
EOF
chown -R tester: "$zshrc" "$h/.config"
cp "$zshrc" /tmp/zshrc.orig
cp "$fishconf" /tmp/config.fish.orig
cp "$h/.bashrc" /tmp/bashrc.orig
zsh_before=$(session "zsh -i")
started "$zsh_before"
fish_before=$(session "fish -i")
started "$fish_before"

as_user "$exe refresh" || fail "tazaa refresh failed"

# $SHELL is zsh: only zsh gets the hook.
out=$(as_user "$exe install" 2>&1) || fail "tazaa install failed: $out"
echo "$out"
echo "$out" | grep -q "Added the shell hook to $zshrc" || fail "expected the zsh hook to be added"
cmp /tmp/bashrc.orig "$h/.bashrc" || fail "install for zsh changed ~/.bashrc"
[ ! -e "$fishfile" ] || fail "install for zsh wrote the fish file"
q=$(printf "\047")
cat > /tmp/block <<EOF

# >>> tazaa: show pending updates at shell start (added by \`tazaa install\`) >>>
if [ -x $q$exe$q ]; then eval "\$($q$exe$q init zsh 2>/dev/null)"; fi
# <<< tazaa <<<
EOF
cat /tmp/zshrc.orig /tmp/block | cmp - "$zshrc" || fail "~/.zshrc is not the original plus the hook block"

out=$(as_user "$exe install --no-timer --shell fish" 2>&1) || fail "tazaa install --shell fish failed: $out"
echo "$out"
echo "$out" | grep -q "Added the shell hook to $fishfile" || fail "expected the fish hook to be added"
cmp /tmp/config.fish.orig "$fishconf" || fail "install changed config.fish"
cat "$fishfile"
fish -n "$fishfile" || fail "the fish file does not parse"
# Again, with no --shell: both kept, nothing changed.
out=$(as_user "$exe install --no-timer" 2>&1)
[ "$(echo "$out" | grep -c "The shell hook is already in")" = 2 ] || fail "a second install changed a hook: $out"

out=$(as_user "$exe doctor" 2>&1) || true
echo "$out"
echo "$out" | grep -q "hook    installed in $zshrc, runs $exe$" || fail "doctor does not show the zsh hook"
echo "$out" | grep -q "hook    installed in $fishfile, runs $exe$" || fail "doctor does not show the fish hook"

# Nothing pending: both shells print exactly what they did before install.
same() { [ "$1" = "$2" ] || { printf "%s\n--- expected ---\n%s\n" "$1" "$2" | od -c | tail -40 >&2; false; }; }
same "$(session "zsh -i")" "$zsh_before" || fail "a clean zsh printed something extra"
same "$(session "fish -i")" "$fish_before" || fail "a clean fish printed something extra"

# Something pending, from a plugin as docs/plugins.md describes.
as_user "mkdir -p $plugins"
as_user "cat > $plugins/demo.sh" <<EOF
#!/bin/sh
echo "{\"items\": [{\"name\": \"widget\", \"current\": \"1.0\", \"available\": \"1.1\", \"severity\": \"critical\"}]}"
EOF
as_user "chmod +x $plugins/demo.sh"
as_user "$exe refresh" || fail "refresh with the plugin failed"
for sh in zsh fish; do
  out=$(session "$sh -i")
  echo "$out"
  started "$out"
  echo "$out" | grep -q "Updates pending (run .tazaa. for details):" || fail "$sh: no banner when an update is pending"
  echo "$out" | grep -q "demo.*1 update, .*1 critical: widget" || fail "$sh: the banner does not name the pending update"
done
# fish: after config.fish, which may set PATH or XDG_CACHE_HOME, as in bash.
echo "$out" | sed -n "/config-done/,\$p" | grep -q "Updates pending" || fail "fish showed the banner before config.fish ran"

# Not interactive: silent, on a terminal or not.
[ "$(as_user "zsh -c \". $zshrc; echo done\"")" = done ] || fail "zsh -c printed the banner"
[ "$(script_run "zsh -c \\\". $zshrc; echo done\\\"")" = done ] || fail "zsh -c on a terminal printed the banner"
[ "$(as_user "fish -c \"echo done\"")" = done ] || fail "fish -c printed the banner"
[ "$(script_run "fish -c \\\"echo done\\\"")" = done ] || fail "fish -c on a terminal printed the banner"
printf "echo done\n" | as_user "fish -i" 2>&1 | grep -q "Updates pending" && fail "fish -i from a pipe printed the banner"
printf "echo done\n" | as_user "zsh -i" 2>&1 | grep -q "Updates pending" && fail "zsh -i from a pipe printed the banner"

# The binary moved away: both shells start without a word.
as_user "mkdir -p ~/elsewhere && mv $exe ~/elsewhere/tazaa"
out=$(session "zsh -i")
started "$out"
echo "$out" | grep -q "Updates pending" && fail "zsh showed a banner with the binary gone"
[ "$out" = "$zsh_before" ] || fail "a zsh whose hook binary is gone printed something: $out"
out=$(session "fish -i")
started "$out"
[ "$out" = "$fish_before" ] || fail "a fish whose hook binary is gone printed something: $out"
out=$(as_user "~/elsewhere/tazaa doctor" 2>&1) || true
echo "$out" | grep -q "warn   the zsh hook runs $exe, which is not there any more" || fail "doctor does not warn about the zsh hook"
echo "$out" | grep -q "warn   the fish hook runs $exe, which is not there any more" || fail "doctor does not warn about the fish hook"
as_user "mv ~/elsewhere/tazaa $exe"
echo "$(session "fish -i")" | grep -q "Updates pending" || fail "no fish banner once the binary is back"

# Uninstall: everything as it was.
out=$(as_user "$exe uninstall" 2>&1) || fail "tazaa uninstall failed: $out"
echo "$out"
cmp /tmp/zshrc.orig "$zshrc" || fail "~/.zshrc is not back to what it was"
cmp /tmp/config.fish.orig "$fishconf" || fail "config.fish is not back to what it was"
cmp /tmp/bashrc.orig "$h/.bashrc" || fail "~/.bashrc is not back to what it was"
[ ! -e "$fishfile" ] || fail "the fish file is left behind"
for sh in zsh fish; do
  out=$(session "$sh -i")
  started "$out"
  echo "$out" | grep -q "Updates pending" && fail "$sh shows the banner after uninstall"
done
[ "$(session "zsh -i")" = "$zsh_before" ] || fail "zsh is not back to what it was"
[ "$(session "fish -i")" = "$fish_before" ] || fail "fish is not back to what it was"
echo PASS
'

id=$($engine create "$image" sh -c "$inner")
$engine cp "$binary" "$id:/tmp/tazaa"
status=0
$engine start -a "$id" || status=1
$engine rm -f "$id" >/dev/null
[ $status = 0 ] || echo "=== FAILED: $image" >&2
exit $status
