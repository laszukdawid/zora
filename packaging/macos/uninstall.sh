#!/usr/bin/env bash
# Unregisters the Zora login item and removes Zora.app from ~/Applications and /Applications.
# Keeps config, application support data, and logs unless --purge is passed.
set -euo pipefail

purge=false
for arg in "$@"; do
    case "$arg" in
        --purge)
            purge=true
            ;;
        -h|--help)
            cat <<'EOF'
usage: packaging/macos/uninstall.sh [--purge]

Unregisters the Zora login item and removes Zora.app from ~/Applications and
/Applications.

Options:
  --purge   Also remove config (~/.config/zora), application support data
            (~/Library/Application Support/Zora), and logs (~/Library/Logs/Zora).
EOF
            exit 0
            ;;
        *)
            echo "unknown argument: $arg (try --help)" >&2
            exit 2
            ;;
    esac
done

for app in "$HOME/Applications/Zora.app" "/Applications/Zora.app"; do
    if [ -e "$app" ] || [ -L "$app" ]; then
        if [ -x "$app/Contents/MacOS/zora" ]; then
            "$app/Contents/MacOS/zora" uninstall 2>/dev/null || true
        fi
        rm -rf -- "$app"
        echo "removed $app"
    fi
done

config_dir="$HOME/.config/zora"
support_dir="$HOME/Library/Application Support/Zora"
logs_dir="$HOME/Library/Logs/Zora"

if [ "$purge" = true ]; then
    for dir in "$config_dir" "$support_dir" "$logs_dir"; do
        if [ -e "$dir" ] || [ -L "$dir" ]; then
            rm -rf -- "$dir"
            echo "removed $dir"
        fi
    done
else
    kept=()
    for dir in "$config_dir" "$support_dir" "$logs_dir"; do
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
