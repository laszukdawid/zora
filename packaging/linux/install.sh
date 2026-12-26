#!/usr/bin/env bash
# Builds zorad and the Linux plugins, installs them into ~/.local/bin with a systemd user unit, and downloads the
# speech model. Build needs: pkg-config, clang/libclang, ALSA and PipeWire headers (see docs/development.md).
set -euo pipefail
cd "$(dirname "$0")/../.."

if [ -t 1 ] && [ -z "${NO_COLOR:-}" ]; then
    BOLD=$'\033[1m'
    DIM=$'\033[2m'
    CYAN=$'\033[36m'
    GREEN=$'\033[32m'
    YELLOW=$'\033[33m'
    RED=$'\033[31m'
    RESET=$'\033[0m'
else
    BOLD='' DIM='' CYAN='' GREEN='' YELLOW='' RED='' RESET=''
fi

step() { printf '\n%s==>%s %s%s%s\n' "${BOLD}${CYAN}" "${RESET}" "${BOLD}" "$1" "${RESET}"; }
ok()   { printf '%s✓%s %s\n' "${GREEN}" "${RESET}" "$1"; }
warn() { printf '%s!%s %s\n' "${BOLD}${YELLOW}" "${RESET}" "$1"; }
cmd()  { printf '    %s%s%s\n' "${BOLD}${CYAN}" "$1" "${RESET}"; }

step "Building Zora"
cargo build --release -p zorad -p zora-listen -p zora-linux

step "Installing binaries to ~/.local/bin"
for bin in zorad zora-listen zora-speak zora-dictation zora-desktop zora-platform; do
    install -Dm755 "target/release/$bin" "$HOME/.local/bin/$bin"
done
ok "Installed zorad, zora-listen, zora-speak, zora-dictation, zora-desktop, zora-platform"

step "Installing desktop icon"
install -Dm644 docs/assets/zora-icon.svg "$HOME/.local/share/icons/hicolor/scalable/apps/zora.svg"
gtk-update-icon-cache -f -t "$HOME/.local/share/icons/hicolor" 2>/dev/null || true
ok "Installed ~/.local/share/icons/hicolor/scalable/apps/zora.svg"

step "Installing systemd user unit"
install -Dm644 packaging/linux/zora.service "$HOME/.config/systemd/user/zora.service"
systemctl --user daemon-reload
# An enabled unit keeps its old links when the file changes (it used to start from default.target).
if systemctl --user is-enabled --quiet zora 2>/dev/null; then
    systemctl --user reenable zora
fi
ok "Installed ~/.config/systemd/user/zora.service"

step "Setting up speech model"
"$HOME/.local/bin/zora-listen" setup

step "Checking configuration"
# The same path zorad reads (it does not follow XDG_CONFIG_HOME). A hard link never replaces an existing file, so
# a config written meanwhile is kept.
config="$HOME/.config/zora/config.json"
mkdir -p "$(dirname "$config")"
tmp="$(mktemp "$(dirname "$config")/.config.json.XXXXXX")"
trap 'rm -f -- "$tmp"' EXIT
install -m600 packaging/linux/config.json "$tmp"
if [ -e "$config" ] || [ -L "$config" ]; then
    warn "${BOLD}${config}${RESET} already exists"
    printf '  %sMerge the "plugins" and "dictation" parts of %spackaging/linux/config.json%s%s into it.%s\n' \
        "${DIM}" "${RESET}${BOLD}" "${RESET}" "${DIM}" "${RESET}"
elif ln -T -- "$tmp" "$config"; then
    ok "Wrote ${BOLD}${config}${RESET}"
    printf '  1. Set %sharnesses.claude.workspace%s in %s\n' "${BOLD}" "${RESET}" "$config"
    printf '  2. Name your dictation tool in %sdictation.linuxApps%s (or set %sdictation.monitor%s to %s"none"%s):\n' \
        "${BOLD}" "${RESET}" "${BOLD}" "${RESET}" "${BOLD}" "${RESET}"
    cmd "zora-dictation watch"
elif [ -e "$config" ] || [ -L "$config" ]; then
    warn "${BOLD}${config}${RESET} appeared meanwhile; merge ${BOLD}packaging/linux/config.json${RESET} into it by hand"
else
    printf '%s✗%s cannot write %s\n' "${BOLD}${RED}" "${RESET}" "$config" >&2
    exit 1
fi

printf '\n%sNext steps:%s\n\n' "${BOLD}${GREEN}" "${RESET}"
cmd "zorad status && systemctl --user enable zora && systemctl --user restart zora"
printf '\n'
