#!/usr/bin/env bash
# End-to-end check of the dnf source against real dnf5 (Fedora) and dnf4
# (Rocky Linux 9) in containers with known-outdated packages, run as an
# unprivileged user. Also checks "reboot needed" both ways: a pending kernel
# upgrade alone must not set it, and a core library installed after boot
# must. needs-restarting takes the container's start (the start time of its
# pid 1) as boot time, so restarting the container stands in for a reboot
# and reinstalling glibc afterwards is a real "updated since boot". Takes no
# arguments. Needs cargo with the
# x86_64-unknown-linux-musl target, and podman or docker
# (CONTAINER_ENGINE=docker).
set -euo pipefail

engine=${CONTAINER_ENGINE:-podman}
root=$(cd "$(dirname "$0")/../.." && pwd)
images=(
    "registry.fedoraproject.org/fedora:latest"
    "docker.io/rockylinux/rockylinux:9"
)

cargo build --quiet --release --target x86_64-unknown-linux-musl --manifest-path "$root/Cargo.toml"
bin="$root/target/x86_64-unknown-linux-musl/release/tazaa"

# Runs as root inside the container: make sure some packages are behind the
# repos, and that one of them is the kernel. Prints what dnf itself says the
# Important/Critical security advisories for pending updates are, so the
# caller can compare tazaa against it.
setup=$(cat <<'SETUP'
set -euo pipefail
exec 3>&1 >/tmp/setup.log 2>&1
trap '[ $? -eq 0 ] || cat /tmp/setup.log >&2' EXIT
if command -v dnf5 >/dev/null; then
    installed_sec() { dnf5 advisory list --installed --security --advisory-severities=important,critical; }
    pending_sec() { dnf5 advisory list --updates --security --advisory-severities=important,critical; }
else
    installed_sec() { dnf updateinfo list --installed --security --sec-severity=Important; }
    pending_sec() { dnf updateinfo list --updates --security --sec-severity=Important --sec-severity=Critical; }
fi
dnf -y makecache
# Outdate up to three packages that have had an Important/Critical fix, so
# the outdated set carries a severity tazaa must flag.
if [ -z "$(pending_sec | grep -E "(Important|Critical)" || true)" ]; then
    done=0
    for name in $(installed_sec | grep -oE "[^ ]+-[^ -]+-[^ -]+\.(noarch|x86_64|i686|aarch64)" \
        | sed -E "s/-[^-]+-[^-]+$//" | sort -u); do
        case $name in glibc*|rpm*|dnf*|libdnf*|python*|libsolv*|systemd*|shadow*|bash|filesystem|setup|*release*) continue ;; esac
        dnf -y downgrade "$name" && done=$((done + 1)) || true
        [ "$done" -ge 3 ] && break
    done
fi
# An old kernel-core, recorded in the rpm database only: enough for dnf to
# offer the kernel upgrade without installing a kernel into the container.
# Sort the download URLs by file name, not by mirror, to get the oldest.
url=$(dnf -q repoquery --location kernel-core 2>/dev/null \
    | awk -F/ '{print $NF " " $0}' | sort -V | head -n1 | cut -d' ' -f2)
if [ -n "$url" ]; then
    curl -sSfL -o /tmp/kernel-core.rpm "$url"
    rpm -i --justdb --nodeps --noscripts /tmp/kernel-core.rpm
    status=0
    dnf -q check-upgrade kernel-core || status=$?
    [ "$status" -ne 100 ] || echo "kernel" >&3
fi
useradd -m tester
if ! command -v dnf5 >/dev/null; then
    # Without dnf-plugins-core dnf4 has no needs-restarting: tazaa must still
    # report upgrades, claim no reboot, and say the reboot state is unknown.
    # The plugin is installed after.
    status=0
    dnf needs-restarting -r || status=$?
    [ "$status" -eq 0 ] || echo "no-plugin" >&3
fi
pending_sec | grep -E "(Important|Critical)" | sed 's/^/critical /' >&3 || true
SETUP
)

# Install dnf4's needs-restarting, as root (Fedora's dnf5 has it built in).
plugin='command -v dnf5 >/dev/null || dnf -y -q install dnf-plugins-core >/dev/null'
# A core library installed after boot, as root: what needs-restarting looks for.
core_update='dnf -y -q reinstall glibc >/dev/null 2>&1 || dnf -y -q upgrade glibc >/dev/null'

fail=0
check() {
    if eval "$2"; then
        echo "  ok: $1"
    else
        echo "  FAIL: $1"
        fail=1
    fi
}
for image in "${images[@]}"; do
    echo "== $image"
    name="tazaa-dnf-test-$$-${RANDOM}"
    # Not --rm: the container is restarted below.
    "$engine" run -d --name "$name" -v "$bin:/usr/local/bin/tazaa:ro,z" "$image" sleep 900 >/dev/null
    trap '"$engine" rm -f "$name" >/dev/null 2>&1 || true' EXIT
    as_tester() { "$engine" exec -u tester -w /home/tester "$name" "$@"; }
    refresh() {
        refresh_status=0
        as_tester tazaa refresh --force || refresh_status=$?
        status=$(as_tester tazaa status)
        echo "$status" | sed 's/^/    /'
    }
    facts=$("$engine" exec "$name" bash -c "$setup")

    if grep -q '^no-plugin$' <<<"$facts"; then
        echo "-- dnf4 without needs-restarting"
        refresh
        check "refresh succeeded without needs-restarting" '[ "$refresh_status" -eq 0 ]'
        check "upgrades still listed" 'grep -qE "^dnf: [0-9]+ updates?" <<<"$status"'
        check "no reboot claimed" '! grep -q "^dnf: .*reboot needed" <<<"$status"'
        check "note says the reboot state is unknown" 'grep -q "^  note: reboot state unknown: needs-restarting is not installed; run \`sudo dnf install dnf-plugins-core\`" <<<"$status"'
        banner=$(as_tester tazaa banner)
        check "banner does not mention the note" '! grep -qi "unknown\|needs-restarting" <<<"$banner"'
        doctor=$(as_tester tazaa doctor || true)
        check "doctor names the fix" 'grep -q "fix: sudo dnf install dnf-plugins-core" <<<"$doctor"'
    elif [[ $image == *rockylinux* ]]; then
        check "Rocky Linux 9 image starts without dnf-plugins-core" false
    fi

    # Everything set up so far was installed "before boot".
    "$engine" exec "$name" bash -c "$plugin"
    "$engine" restart -t 0 "$name" >/dev/null

    echo "-- pending upgrades, nothing installed since boot"
    refresh
    cache=$(as_tester cat /home/tester/.cache/tazaa/dnf.json || true)
    check "refresh succeeded" '[ "$refresh_status" -eq 0 ]'
    check "pending updates listed" 'grep -qE "^dnf: [0-9]+ updates?" <<<"$status"'
    check "versions shown as current -> available" 'grep -qE "^(  |! )[^ ]+ +[^ ]+ -> [^ ]+" <<<"$status"'
    check "apply hint" 'grep -q "apply: sudo dnf upgrade" <<<"$status"'
    check "no reboot needed before anything is installed" '! grep -q "^dnf: .*reboot needed" <<<"$status"'
    check "reboot state known" '! grep -q "reboot state unknown" <<<"$status"'
    if grep -q '^kernel$' <<<"$facts"; then
        check "pending kernel says it reboots to apply" 'grep -qE "^(  |! )kernel-core .*reboots to apply" <<<"$status"'
    else
        echo "  skip: no older kernel-core in the repos"
    fi
    if grep -q '^critical ' <<<"$facts"; then
        check "Important/Critical advisory marked critical in the cache" 'grep -q "\"severity\": \"critical\"" <<<"$cache"'
        # Every package dnf itself says has a pending Important/Critical fix.
        for pkg in $(grep '^critical ' <<<"$facts" \
            | grep -oE "[^ ]+-[^ -]+-[^ -]+\.(noarch|x86_64|i686|aarch64)" \
            | sed -E "s/-[^-]+-[^-]+$//" | sort -u); do
            re=$(sed 's/[][\.*^$+?(){}|]/\\&/g' <<<"$pkg")
            check "$pkg marked critical" 'grep -qE "^! $re +.*\((.*, )?(important|critical) " <<<"$status"'
        done
    else
        echo "  skip: no Important/Critical advisory pending here; severity mapping is covered by fixture tests"
    fi

    echo "-- glibc installed since boot"
    "$engine" exec "$name" bash -c "$core_update"
    refresh
    check "refresh succeeded" '[ "$refresh_status" -eq 0 ]'
    check "reboot needed once a core library is installed" 'grep -q "^dnf: .*reboot needed" <<<"$status"'
    check "note names the updated package" 'grep -q "note: updated since boot: .*glibc" <<<"$status"'
    "$engine" rm -f "$name" >/dev/null 2>&1 || true
done
exit "$fail"
