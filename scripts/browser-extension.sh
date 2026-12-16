#!/usr/bin/env bash
# Connect the cairn browser extension (extension/) to Chrome-based browsers
# and Firefox. cairn itself only answers the extension's messages (native
# messaging); everything about installing lives here.
#
#   scripts/browser-extension.sh install [LIBRARY]   connect installed browsers
#   scripts/browser-extension.sh status              show what is connected
#   scripts/browser-extension.sh uninstall           disconnect every browser
#   scripts/browser-extension.sh export DIR          write DIR/chrome, DIR/firefox
#   scripts/browser-extension.sh check               check the IDs below still match
#
# LIBRARY (a name from config.toml or a path) is pinned for the browser;
# without it the browser uses cairn's default library. Set CAIRN_BIN to use
# another cairn executable (default: `cairn` on PATH, else ~/.local/bin/cairn).
set -euo pipefail

HOST_NAME="com.cairn.bookmarks"   # must match HOST in extension/cairn.js
CHROME_ID="apmffhelebkdeealnkhiaohpdmjkphlo"   # from "key" in manifest.json
FIREFOX_ID="cairn-bookmarks@local"   # must match FIREFOX_EXTENSION_ID in src/browser.rs

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
src="$repo/extension"
data="${XDG_DATA_HOME:-$HOME/.local/share}"
[[ "$data" = /* ]] || data="$HOME/.local/share"
data="$data/cairn"

die() { echo "error: $*" >&2; exit 1; }
tilde() { local p="$1"; [[ "$p" == "$HOME"/* ]] && p="~${p#"$HOME"}"; echo "$p"; }
command -v jq >/dev/null || die "jq is required"

# One line per browser: name|family|host-manifest dir|app names (macOS) or
# executables (Linux), comma-separated. Firefox, Developer Edition and
# Nightly share one folder.
browsers() {
    if [[ "$(uname)" == Darwin ]]; then
        local s="$HOME/Library/Application Support"
        cat <<EOF
Google Chrome|chrome|$s/Google/Chrome/NativeMessagingHosts|Google Chrome.app
Chrome Beta|chrome|$s/Google/Chrome Beta/NativeMessagingHosts|Google Chrome Beta.app
Chromium|chrome|$s/Chromium/NativeMessagingHosts|Chromium.app
Brave|chrome|$s/BraveSoftware/Brave-Browser/NativeMessagingHosts|Brave Browser.app
Microsoft Edge|chrome|$s/Microsoft Edge/NativeMessagingHosts|Microsoft Edge.app
Arc|chrome|$s/Arc/User Data/NativeMessagingHosts|Arc.app
Firefox|firefox|$s/Mozilla/NativeMessagingHosts|Firefox.app,Firefox Developer Edition.app,Firefox Nightly.app
EOF
    else
        local c="${XDG_CONFIG_HOME:-$HOME/.config}"
        cat <<EOF
Google Chrome|chrome|$c/google-chrome/NativeMessagingHosts|google-chrome,google-chrome-stable
Chromium|chrome|$c/chromium/NativeMessagingHosts|chromium,chromium-browser
Brave|chrome|$c/BraveSoftware/Brave-Browser/NativeMessagingHosts|brave,brave-browser
Microsoft Edge|chrome|$c/microsoft-edge/NativeMessagingHosts|microsoft-edge,microsoft-edge-stable
Firefox|firefox|$HOME/.mozilla/native-messaging-hosts|firefox,firefox-developer-edition,firefox-nightly
EOF
    fi
}

# Is the browser itself installed? A leftover settings folder is not enough:
# tools such as 1Password write into every browser's folder.
installed() {
    local app
    IFS=, read -ra apps <<<"$1"
    for app in "${apps[@]}"; do
        if [[ "$(uname)" == Darwin ]]; then
            [[ -d "/Applications/$app" || -d "$HOME/Applications/$app" ]] && return 0
        else
            command -v "$app" >/dev/null && return 0
        fi
    done
    return 1
}

# The extension for one family, in DIR. Firefox's manifest is Chrome's with
# its ID set by browser_specific_settings instead of a public key, and a
# background script instead of a service worker.
write_extension() {
    local family="$1" dir="$2"
    mkdir -p "$dir"
    # Replace the files, but keep the host wrapper that lives alongside.
    find "$dir" -mindepth 1 -maxdepth 1 ! -name cairn-host.sh -exec rm -rf {} +
    cp -R "$src/." "$dir/"
    if [[ "$family" == firefox ]]; then
        jq --arg id "$FIREFOX_ID" '
            del(.key, .minimum_chrome_version)
            | .background = { scripts: ["background.js"], type: "module" }
            | .browser_specific_settings = { gecko: {
                id: $id,
                strict_min_version: "128.0",
                data_collection_permissions: { required: ["none"] } } }
        ' "$src/manifest.json" >"$dir/manifest.json"
    fi
}

quote() { printf "'%s'" "${1//\'/\'\\\'\'}"; }

cmd_install() {
    local library="${1:-}" cairn="${CAIRN_BIN:-}"
    if [[ -z "$cairn" ]]; then
        cairn="$(command -v cairn || true)"
        [[ -n "$cairn" ]] || cairn="$HOME/.local/bin/cairn"
    fi
    [[ -x "$cairn" ]] || die "cairn not found at $cairn (set CAIRN_BIN, or run \`just install\`)"
    cairn="$(cd "$(dirname "$cairn")" && pwd -P)/$(basename "$cairn")"
    # Catch a wrong library now rather than in the browser. `cairn
    # libraries` marks the selected one with `*` and says if it's missing.
    local selected
    selected="$("$cairn" ${library:+--library "$library"} libraries 2>&1 | grep '^\*' || true)"
    [[ -n "$selected" ]] || die "unknown library: $library"
    case "$selected" in
        *"bookmarks)") ;;
        *) die "no usable cairn library: ${selected#\* }" ;;
    esac
    # Pin a path given on the command line as an absolute one.
    if [[ -n "$library" && -e "$library" ]]; then
        library="$(cd "$(dirname "$library")" && pwd -P)/$(basename "$library")"
    fi

    local family found=0
    for family in chrome firefox; do
        local names=() name fam hosts apps
        while IFS='|' read -r name fam hosts apps; do
            [[ "$fam" == "$family" ]] && installed "$apps" || continue
            names+=("$name")
        done < <(browsers)
        ((${#names[@]})) || continue
        found=1

        local ext="$data/$family-extension" wrapper
        write_extension "$family" "$ext"
        wrapper="$ext/cairn-host.sh"
        {
            echo "#!/bin/sh"
            echo "# Started by the browser for the cairn extension. Written by scripts/browser-extension.sh."
            echo "exec $(quote "$cairn")${library:+ --library $(quote "$library")} \"\$@\""
        } >"$wrapper"
        chmod 755 "$wrapper"

        local manifest
        if [[ "$family" == chrome ]]; then
            manifest="$(jq -n --arg n "$HOST_NAME" --arg p "$wrapper" --arg o "chrome-extension://$CHROME_ID/" \
                '{name: $n, description: "cairn bookmark manager", path: $p, type: "stdio", allowed_origins: [$o]}')"
        else
            manifest="$(jq -n --arg n "$HOST_NAME" --arg p "$wrapper" --arg id "$FIREFOX_ID" \
                '{name: $n, description: "cairn bookmark manager", path: $p, type: "stdio", allowed_extensions: [$id]}')"
        fi
        while IFS='|' read -r name fam hosts apps; do
            [[ "$fam" == "$family" ]] && installed "$apps" || continue
            mkdir -p "$hosts"
            echo "$manifest" >"$hosts/$HOST_NAME.json"
        done < <(browsers)

        local joined
        joined="$(printf '%s, ' "${names[@]}")"
        echo "Connected cairn to ${joined%, }."
        echo "  library    ${library:-the default (see: cairn libraries)}"
        echo "  extension  $(tilde "$ext")"
        echo
        if [[ "$family" == chrome ]]; then
            echo "To add the extension (once): open chrome://extensions (or edge://extensions),"
            echo "turn on Developer mode, click \"Load unpacked\" and choose $(tilde "$ext")."
            echo "After changing the extension, run this again and click reload on its card."
        else
            echo "To add it for this session: about:debugging#/runtime/this-firefox →"
            echo "\"Load Temporary Add-on\" → $(tilde "$ext")/manifest.json. To keep it, use"
            echo "\`just ext-sign\`, or Developer Edition/Nightly with xpinstall.signatures.required=false."
        fi
        echo
    done
    ((found)) || die "no supported browser found (Chrome, Chromium, Brave, Edge, Arc, Firefox)"
}

cmd_status() {
    local name fam hosts apps any=0
    while IFS='|' read -r name fam hosts apps; do
        installed "$apps" || continue
        local manifest="$hosts/$HOST_NAME.json" wrapper
        if [[ ! -f "$manifest" ]]; then
            printf '%-16s not connected\n' "$name"
            continue
        fi
        any=1
        wrapper="$(jq -r '.path // empty' "$manifest" 2>/dev/null || true)"
        if [[ -n "$wrapper" && -x "$wrapper" ]]; then
            local lib
            lib="$(sed -n "s/.* --library '\(.*\)' \"\$@\"$/\1/p" "$wrapper" | sed "s/'\\\\''/'/g")"
            printf '%-16s connected → %s\n' "$name" "${lib:-the default library}"
        else
            printf '%-16s broken: run install again\n' "$name"
        fi
    done < <(browsers)
    ((any)) || echo "Not connected. Run: $0 install"
}

cmd_uninstall() {
    local name fam hosts apps removed=0
    # Every known browser, installed or not, so nothing is left behind.
    while IFS='|' read -r name fam hosts apps; do
        if [[ -f "$hosts/$HOST_NAME.json" ]]; then
            rm "$hosts/$HOST_NAME.json"
            echo "Disconnected $name."
            removed=1
        fi
    done < <(browsers)
    ((removed)) || echo "cairn was not connected to any browser."
    echo "Remove the extension itself in chrome://extensions or about:addons."
    echo "Its files are in $(tilde "$data")/{chrome,firefox}-extension."
}

# The IDs above are repeated in the extension and in cairn; check they agree.
cmd_check() {
    local id fail=0
    # Chrome's ID: SHA-256 of the manifest's public key, first 32 hex digits
    # with 0-f spelled a-p.
    id="$(jq -r .key "$src/manifest.json" | base64 -d | shasum -a 256 | cut -c1-32 | tr 0-9a-f a-p)"
    [[ "$id" == "$CHROME_ID" ]] || { echo "CHROME_ID is $CHROME_ID but manifest.json's key gives $id"; fail=1; }
    grep -q "HOST = \"$HOST_NAME\"" "$src/cairn.js" || { echo "HOST in extension/cairn.js is not $HOST_NAME"; fail=1; }
    grep -q "const FIREFOX_EXTENSION_ID: &str = \"$FIREFOX_ID\"" "$repo/src/browser.rs" || { echo "FIREFOX_EXTENSION_ID in src/browser.rs is not $FIREFOX_ID"; fail=1; }
    ((fail)) || echo "extension IDs match"
    return "$fail"
}

cmd_export() {
    local dir="${1:?usage: $0 export DIR}"
    write_extension chrome "$dir/chrome"
    write_extension firefox "$dir/firefox"
}

case "${1:-}" in
    install) shift; cmd_install "$@" ;;
    status) cmd_status ;;
    uninstall) cmd_uninstall ;;
    export) shift; cmd_export "$@" ;;
    check) cmd_check ;;
    *) sed -n '2,14p' "$0" | sed 's/^# \{0,1\}//'; exit 2 ;;
esac
