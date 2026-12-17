#!/bin/sh
# Build kaji from this checkout with its default features and install the
# binary into ${KAJI_INSTALL_DIR:-$HOME/.local/bin}. Never runs sudo.
set -eu

repo=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
install_dir=${KAJI_INSTALL_DIR:-$HOME/.local/bin}

fail() {
    printf '%s\n' "$@" >&2
    exit 1
}

check_debian_packages() {
    missing=""
    for pkg in build-essential pkg-config libssl-dev libdbus-1-dev libxcb1-dev curl ca-certificates; do
        status=$(dpkg-query -W -f='${Status}' "$pkg" 2>/dev/null || true)
        case "$status" in
            *"install ok installed"*) ;;
            *) missing="$missing $pkg" ;;
        esac
    done
    if [ -n "$missing" ]; then
        fail "Missing packages:$missing" \
            "Install them, then run ./install.sh again:" \
            "  sudo apt-get update && sudo apt-get install -y$missing"
    fi
}

check_other_linux() {
    for cmd in cc pkg-config curl; do
        command -v "$cmd" >/dev/null 2>&1 || fail "Missing command: $cmd" \
            "Install a C toolchain, pkg-config and curl with your package manager."
    done
    for lib in openssl dbus-1 xcb; do
        pkg-config --exists "$lib" || fail "Missing development files for $lib (pkg-config module '$lib')." \
            "Install the -dev/-devel package for $lib with your package manager."
    done
}

case "$(uname -s)" in
    Linux)
        if command -v dpkg-query >/dev/null 2>&1; then
            check_debian_packages
        else
            check_other_linux
        fi
        ;;
    Darwin)
        command -v cc >/dev/null 2>&1 || fail "Missing C compiler." \
            "Install the Xcode command line tools: xcode-select --install"
        ;;
    *)
        fail "Unsupported system: $(uname -s). Linux and macOS are supported."
        ;;
esac

# Hermit's activation script and launcher are bash scripts.
command -v bash >/dev/null 2>&1 || fail "Missing command: bash (required by bin/activate-hermit)."

built=$(bash -c '
set -e
cd "$1"
. bin/activate-hermit
cargo build --release --locked -p kaji-cli --bin kaji
cargo metadata --format-version 1 --no-deps |
    sed -n "s/.*\"target_directory\":\"\([^\"]*\)\".*/\1/p" >&3
' install.sh "$repo" 3>&1 1>&2)
built="$built/release/kaji"
[ -x "$built" ] || fail "Build finished but $built is missing."

mkdir -p "$install_dir"
# Write next to the destination, then rename: replacing a running binary in
# place gets it killed on macOS, and a rename is atomic on the same filesystem.
tmp=$(mktemp "$install_dir/.kaji.XXXXXX")
trap 'rm -f "$tmp"' EXIT
cp "$built" "$tmp"
chmod 755 "$tmp"
mv -f "$tmp" "$install_dir/kaji"
trap - EXIT

"$install_dir/kaji" --version
echo "Installed $install_dir/kaji"

case ":$PATH:" in
    *":$install_dir:"*) ;;
    *)
        echo "$install_dir is not on your PATH. Add this line to your shell profile:"
        echo "  export PATH=\"$install_dir:\$PATH\""
        ;;
esac
