set shell := ["bash", "-uc"]

default:
    @just --list

build:
    cargo build

release:
    cargo build --release

run *args:
    cargo run -- {{args}}

check:
    cargo clippy
    cargo fmt --check
    @scripts/browser-extension.sh check

fmt:
    cargo fmt

clean:
    cargo clean

install: release
    @cp target/release/cairn ~/.local/bin/cairn
    @if [ "$(uname)" = "Darwin" ]; then codesign -s - ~/.local/bin/cairn; fi
    @echo "Installed → ~/.local/bin/cairn"

# --- Browser extension ---
# Installing is scripts/browser-extension.sh; cairn only answers the
# extension's messages. web-ext is Mozilla's tool; npx fetches it on first use.

ext_out := "target/extension"
web_ext := "npx --yes web-ext@8"
ext_sh := "scripts/browser-extension.sh"

# Connect installed browsers to cairn (optionally a library name or path)
browser library="": install
    {{ext_sh}} install {{library}}

# Which browsers are connected, and to which library
browser-status:
    @{{ext_sh}} status

# Disconnect cairn from every browser
browser-uninstall:
    @{{ext_sh}} uninstall

# Write the Chrome and Firefox extensions to target/extension/
ext-export:
    @rm -rf {{ext_out}}/chrome {{ext_out}}/firefox
    @{{ext_sh}} export {{ext_out}}

# Check the extension: IDs agree, and Mozilla's linter passes
ext-lint: ext-export
    @{{ext_sh}} check
    {{web_ext}} lint --source-dir {{ext_out}}/firefox --self-hosted

# Zip both extensions (Chrome Web Store / Edge Add-ons zip, unsigned Firefox .xpi)
ext-package: ext-export
    @cd {{ext_out}}/chrome && rm -f ../cairn-chrome.zip && zip -qr ../cairn-chrome.zip . -x '.*'
    {{web_ext}} build --source-dir {{ext_out}}/firefox --artifacts-dir {{ext_out}} --filename cairn-firefox.xpi --overwrite-dest
    @echo "→ {{ext_out}}/cairn-chrome.zip"
    @echo "→ {{ext_out}}/cairn-firefox.xpi (unsigned)"

# Needs API keys from https://addons.mozilla.org/developers/addon/api/key/
# in WEB_EXT_API_KEY and WEB_EXT_API_SECRET. Bump "version" in
# extension/manifest.json first: each version can be signed once.
#
# Have Mozilla sign the Firefox extension (unlisted) so normal Firefox keeps it
ext-sign: ext-lint
    @[ -n "${WEB_EXT_API_KEY:-}" ] && [ -n "${WEB_EXT_API_SECRET:-}" ] || { echo "Set WEB_EXT_API_KEY and WEB_EXT_API_SECRET (https://addons.mozilla.org/developers/addon/api/key/)"; exit 1; }
    {{web_ext}} sign --source-dir {{ext_out}}/firefox --artifacts-dir {{ext_out}} --channel unlisted
    @echo "→ signed .xpi in {{ext_out}}/ — drag it onto Firefox to install"
