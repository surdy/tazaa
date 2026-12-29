#!/bin/sh
# tazaa plugin: Rust toolchains with a newer release, from `rustup check`.
# Install: copy to ~/.config/tazaa/providers.d/rustup.sh and chmod +x it.
# Option: [sources.rustup] channels = "stable" limits it to toolchains whose
# name starts with one of the space-separated channels (TAZAA_OPT_CHANNELS).
# Plain POSIX sh with no external tools besides rustup itself.

# rustup check exits 100 when an update is available; only output matters.
out=$(rustup check 2>/dev/null)
if [ -z "$out" ]; then
    echo "rustup check printed nothing" >&2
    exit 1
fi

wanted() {
    [ -z "$TAZAA_OPT_CHANNELS" ] && return 0
    for channel in $TAZAA_OPT_CHANNELS; do
        case "$1" in "$channel"*) return 0 ;; esac
    done
    return 1
}

printf '{"apply_hint": "rustup update", "items": ['
sep=
# Lines look like (older rustup: "Update available :"):
#   stable-x86_64-unknown-linux-gnu - update available: 1.80.0 (hash date) -> 1.81.0 (hash date)
printf '%s\n' "$out" | while IFS= read -r line; do
    name=${line%% - *}
    rest=${line#* - }
    case "$rest" in
        [Uu]"pdate available"*) ;;
        *) continue ;;
    esac
    wanted "$name" || continue
    versions=${rest#*: }
    current=${versions%% -> *}
    current=${current%% (*}
    available=${versions#* -> }
    released=${available##* }
    released=${released%)}
    available=${available%% (*}
    # Toolchain names, versions and dates never contain quotes or backslashes.
    printf '%s{"name": "%s", "current": "%s", "available": "%s", "detail": "released %s"}' \
        "$sep" "$name" "$current" "$available" "$released"
    sep=', '
done
printf ']}\n'
