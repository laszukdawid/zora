#!/usr/bin/env bash
# Stops and removes the zora systemd user unit and the binaries installed by packaging/linux/install.sh.
# Keeps config, downloaded speech models and state unless --purge is passed.
set -euo pipefail

purge=false
for arg in "$@"; do
    case "$arg" in
        --purge)
            purge=true
            ;;
        -h|--help)
            cat <<'EOF'
usage: packaging/linux/uninstall.sh [--purge]

Stops and disables the zora systemd user service, removes its unit file, and
deletes the Zora binaries from ~/.local/bin.

Options:
  --purge   Also remove config (~/.config/zora), downloaded speech models
            ($XDG_DATA_HOME/zora), and runtime state ($XDG_STATE_HOME/zora).
EOF
            exit 0
            ;;
        *)
            echo "unknown argument: $arg (try --help)" >&2
            exit 2
            ;;
    esac
done

unit="$HOME/.config/systemd/user/zora.service"
if command -v systemctl >/dev/null 2>&1; then
    systemctl --user disable --now zora 2>/dev/null || true
fi
if [ -e "$unit" ] || [ -L "$unit" ]; then
    rm -f -- "$unit"
    echo "removed $unit"
fi
if command -v systemctl >/dev/null 2>&1; then
    systemctl --user daemon-reload 2>/dev/null || true
    systemctl --user reset-failed zora 2>/dev/null || true
fi

for bin in zorad zora-listen zora-dictation zora-desktop zora-platform; do
    target="$HOME/.local/bin/$bin"
    if [ -e "$target" ] || [ -L "$target" ]; then
        rm -f -- "$target"
        echo "removed $target"
    fi
done

# Match the XDG fallback logic in zora-listen and zorad (only use XDG_* when absolute).
if [ -n "${XDG_DATA_HOME:-}" ] && [[ "$XDG_DATA_HOME" == /* ]]; then
    data_dir="$XDG_DATA_HOME/zora"
else
    data_dir="$HOME/.local/share/zora"
fi

if [ -n "${XDG_STATE_HOME:-}" ] && [[ "$XDG_STATE_HOME" == /* ]]; then
    state_dir="$XDG_STATE_HOME/zora"
else
    state_dir="$HOME/.local/state/zora"
fi

config_dir="$HOME/.config/zora"

if [ "$purge" = true ]; then
    for dir in "$data_dir" "$config_dir" "$state_dir"; do
        if [ -e "$dir" ] || [ -L "$dir" ]; then
            rm -rf -- "$dir"
            echo "removed $dir"
        fi
    done
else
    kept=()
    for dir in "$config_dir" "$data_dir" "$state_dir"; do
        if [ -e "$dir" ] || [ -L "$dir" ]; then
            kept+=("$dir")
        fi
    done
    if [ "${#kept[@]}" -gt 0 ]; then
        echo "kept user data (re-run with --purge to remove):"
        for dir in "${kept[@]}"; do
            echo "  $dir"
        done
    fi
fi
