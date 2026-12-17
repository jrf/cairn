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

# Everything CI runs (fmt, check, clippy -D warnings, tests)
check-all:
    ./scripts/check-all

fmt:
    cargo fmt

clean:
    cargo clean

install: release
    @cp target/release/cairn ~/.local/bin/cairn
    @if [ "$(uname)" = "Darwin" ]; then codesign -s - ~/.local/bin/cairn; fi
    @echo "Installed → ~/.local/bin/cairn"

# --- Browser extension ---
# Connecting browsers is `cairn browser install|status|uninstall`; these
# recipes package and sign the extension. web-ext is Mozilla's tool; npx
# fetches it on first use.

ext_out := "target/extension"
web_ext := "npx --yes web-ext@8"

# Install cairn, then connect installed browsers to a library (default: the current one)
browser library="": install
    ~/.local/bin/cairn {{ if library != "" { "--library " + quote(library) } else { "" } }} browser install

# Write the Chrome and Firefox extensions to target/extension/
ext-export: build
    @rm -rf {{ext_out}}/chrome {{ext_out}}/firefox
    @target/debug/cairn browser export {{ext_out}} >/dev/null

# Check the Firefox extension with Mozilla's linter
ext-lint: ext-export
    {{web_ext}} lint --source-dir {{ext_out}}/firefox --self-hosted

# Zip both extensions (Chrome Web Store / Edge Add-ons zip, unsigned Firefox .xpi)
ext-package: ext-export
    @cd {{ext_out}}/chrome && rm -f ../cairn-chrome.zip && zip -qr ../cairn-chrome.zip . -x '.*'
    {{web_ext}} build --source-dir {{ext_out}}/firefox --artifacts-dir {{ext_out}} --filename cairn-firefox.xpi --overwrite-dest
    @echo "→ {{ext_out}}/cairn-chrome.zip"
    @echo "→ {{ext_out}}/cairn-firefox.xpi (unsigned)"

# Needs API keys from https://addons.mozilla.org/developers/addon/api/key/
# in WEB_EXT_API_KEY and WEB_EXT_API_SECRET. Bump "version" in
# extension/manifest.firefox.json (and manifest.chrome.json) first: each
# version can be signed once.
#
# Have Mozilla sign the Firefox extension (unlisted) so normal Firefox keeps it
ext-sign: ext-lint
    @[ -n "${WEB_EXT_API_KEY:-}" ] && [ -n "${WEB_EXT_API_SECRET:-}" ] || { echo "Set WEB_EXT_API_KEY and WEB_EXT_API_SECRET (https://addons.mozilla.org/developers/addon/api/key/)"; exit 1; }
    {{web_ext}} sign --source-dir {{ext_out}}/firefox --artifacts-dir {{ext_out}} --channel unlisted
    @echo "→ signed .xpi in {{ext_out}}/ — drag it onto Firefox to install"
