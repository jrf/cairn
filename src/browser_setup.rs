//! `cairn browser install|status|uninstall|export`: connect the browser
//! extension in `extension/` in one step. The messages themselves are
//! answered by [`crate::browser`].
//!
//! Installing does three things:
//!
//! 1. Writes the unpacked extension, which is embedded in this binary, to
//!    `~/.local/share/cairn/{chrome,firefox}-extension` so the browser can
//!    "Load unpacked" from it. Both get the same files and differ only in
//!    the manifest: `extension/manifest.chrome.json` carries a public `key`,
//!    which pins the extension ID, and `extension/manifest.firefox.json`
//!    fixes Firefox's ID with `browser_specific_settings` and runs the
//!    background as a script rather than a service worker.
//! 2. Writes a small wrapper script that starts cairn on the library in use
//!    at install time. Browsers start the host without a shell and add their
//!    own arguments, so they cannot be given `--library` directly.
//! 3. Writes a native-messaging host manifest into every installed browser
//!    that points at the wrapper and allows only our extension.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::browser::{FIREFOX_EXTENSION_ID, HOST_NAME};
use crate::config::{self, Library};
use crate::db::Store;

/// The extension's fixed ID, derived from the public `key` in
/// `extension/manifest.chrome.json` (a test checks they agree). Chrome only lets
/// this extension start cairn.
pub const EXTENSION_ID: &str = "apmffhelebkdeealnkhiaohpdmjkphlo";

/// Files shared by both extensions, embedded so `cairn browser install` can
/// write them next to the database without needing the source tree.
const SHARED_FILES: &[(&str, &[u8])] = &[
    (
        "background.js",
        include_bytes!("../extension/background.js"),
    ),
    ("cairn.js", include_bytes!("../extension/cairn.js")),
    ("omnibox.js", include_bytes!("../extension/omnibox.js")),
    ("page.js", include_bytes!("../extension/page.js")),
    ("popup.html", include_bytes!("../extension/popup.html")),
    ("popup.css", include_bytes!("../extension/popup.css")),
    ("popup.js", include_bytes!("../extension/popup.js")),
    ("search.html", include_bytes!("../extension/search.html")),
    ("search.js", include_bytes!("../extension/search.js")),
    (
        "icons/icon16.png",
        include_bytes!("../extension/icons/icon16.png"),
    ),
    (
        "icons/icon32.png",
        include_bytes!("../extension/icons/icon32.png"),
    ),
    (
        "icons/icon48.png",
        include_bytes!("../extension/icons/icon48.png"),
    ),
    (
        "icons/icon128.png",
        include_bytes!("../extension/icons/icon128.png"),
    ),
];
const CHROME_MANIFEST: &[u8] = include_bytes!("../extension/manifest.chrome.json");
const FIREFOX_MANIFEST: &[u8] = include_bytes!("../extension/manifest.firefox.json");

/// Which extension a browser runs, and how its host manifest names it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Family {
    Chrome,
    Firefox,
}

/// A browser: its name, where it looks for native-messaging host manifests
/// (per user), and how to tell it is installed.
struct BrowserDir {
    name: &'static str,
    family: Family,
    hosts_dir: PathBuf,
    /// macOS app bundle names; on Linux, executable names on `PATH`.
    apps: &'static [&'static str],
}

fn browser_dirs() -> Vec<BrowserDir> {
    let home = dirs::home_dir().unwrap_or_default();
    let b = |name, hosts_dir: PathBuf, apps| BrowserDir {
        name,
        family: Family::Chrome,
        hosts_dir,
        apps,
    };
    // Firefox, Developer Edition and Nightly share one folder.
    let firefox = |hosts_dir: PathBuf, apps| BrowserDir {
        name: "Firefox",
        family: Family::Firefox,
        hosts_dir,
        apps,
    };
    if cfg!(target_os = "macos") {
        let support = home.join("Library/Application Support");
        vec![
            b(
                "Google Chrome",
                support.join("Google/Chrome/NativeMessagingHosts"),
                &["Google Chrome.app"],
            ),
            b(
                "Chrome Beta",
                support.join("Google/Chrome Beta/NativeMessagingHosts"),
                &["Google Chrome Beta.app"],
            ),
            b(
                "Chromium",
                support.join("Chromium/NativeMessagingHosts"),
                &["Chromium.app"],
            ),
            b(
                "Brave",
                support.join("BraveSoftware/Brave-Browser/NativeMessagingHosts"),
                &["Brave Browser.app"],
            ),
            b(
                "Microsoft Edge",
                support.join("Microsoft Edge/NativeMessagingHosts"),
                &["Microsoft Edge.app"],
            ),
            b(
                "Arc",
                support.join("Arc/User Data/NativeMessagingHosts"),
                &["Arc.app"],
            ),
            firefox(
                support.join("Mozilla/NativeMessagingHosts"),
                &[
                    "Firefox.app",
                    "Firefox Developer Edition.app",
                    "Firefox Nightly.app",
                ],
            ),
        ]
    } else {
        let config = home.join(".config");
        vec![
            b(
                "Google Chrome",
                config.join("google-chrome/NativeMessagingHosts"),
                &["google-chrome", "google-chrome-stable"],
            ),
            b(
                "Chromium",
                config.join("chromium/NativeMessagingHosts"),
                &["chromium", "chromium-browser"],
            ),
            b(
                "Brave",
                config.join("BraveSoftware/Brave-Browser/NativeMessagingHosts"),
                &["brave", "brave-browser"],
            ),
            b(
                "Microsoft Edge",
                config.join("microsoft-edge/NativeMessagingHosts"),
                &["microsoft-edge", "microsoft-edge-stable"],
            ),
            firefox(
                home.join(".mozilla/native-messaging-hosts"),
                &["firefox", "firefox-developer-edition", "firefox-nightly"],
            ),
        ]
    }
}

/// Is the browser itself installed? A leftover settings folder is not
/// enough: tools such as 1Password write into every browser's folder.
fn browser_installed(browser: &BrowserDir) -> bool {
    if cfg!(target_os = "macos") {
        let home = dirs::home_dir().unwrap_or_default();
        browser.apps.iter().any(|app| {
            Path::new("/Applications").join(app).is_dir()
                || home.join("Applications").join(app).is_dir()
        })
    } else {
        let path = std::env::var_os("PATH").unwrap_or_default();
        browser
            .apps
            .iter()
            .any(|exe| std::env::split_paths(&path).any(|dir| dir.join(exe).is_file()))
    }
}

fn installed_browsers() -> Vec<BrowserDir> {
    browser_dirs()
        .into_iter()
        .filter(browser_installed)
        .collect()
}

/// Where the unpacked extension for `family` is written for loading.
fn extension_dir(family: Family) -> PathBuf {
    config::default_library_path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(match family {
            Family::Chrome => "chrome-extension",
            Family::Firefox => "firefox-extension",
        })
}

/// The browser starts the host without a shell or arguments of our
/// choosing, so a small wrapper pins the library: the one in use when
/// installing.
fn wrapper_script(cairn: &Path, library: &Path) -> String {
    format!(
        "#!/bin/sh\n# Started by the browser for the cairn extension. Written by `cairn browser install`.\nexec {} --library {} \"$@\"\n",
        shell_quote(&cairn.display().to_string()),
        shell_quote(&library.display().to_string()),
    )
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn host_manifest(family: Family, wrapper: &Path) -> Value {
    let mut manifest = json!({
        "name": HOST_NAME,
        "description": "cairn bookmark manager",
        "path": wrapper.display().to_string(),
        "type": "stdio",
    });
    match family {
        Family::Chrome => {
            manifest["allowed_origins"] = json!([format!("chrome-extension://{EXTENSION_ID}/")]);
        }
        Family::Firefox => manifest["allowed_extensions"] = json!([FIREFOX_EXTENSION_ID]),
    }
    manifest
}

pub fn install(library: &Library) -> Result<()> {
    let cairn = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .context("Could not find the cairn executable")?;
    Store::open_existing(&library.path).with_context(|| {
        format!(
            "No cairn library at {} yet. Add a bookmark first, or pass --library.",
            config::tilde_path(&library.path)
        )
    })?;

    let browsers = installed_browsers();
    if browsers.is_empty() {
        bail!(
            "No supported browser found (looked for Chrome, Chromium, Brave, Edge, Arc and Firefox)."
        );
    }

    for family in [Family::Chrome, Family::Firefox] {
        let here: Vec<&BrowserDir> = browsers.iter().filter(|b| b.family == family).collect();
        if here.is_empty() {
            continue;
        }
        let ext_dir = extension_dir(family);
        write_extension(&ext_dir, family)?;
        let wrapper = ext_dir.join("cairn-host.sh");
        write_executable(&wrapper, &wrapper_script(&cairn, &library.path))?;
        let manifest = serde_json::to_string_pretty(&host_manifest(family, &wrapper))? + "\n";
        for browser in &here {
            let dir = &browser.hosts_dir;
            std::fs::create_dir_all(dir)
                .with_context(|| format!("Failed to create {}", dir.display()))?;
            let path = dir.join(format!("{HOST_NAME}.json"));
            std::fs::write(&path, &manifest)
                .with_context(|| format!("Failed to write {}", path.display()))?;
        }

        let names: Vec<&str> = here.iter().map(|b| b.name).collect();
        println!("Connected cairn to {}.", names.join(", "));
        println!("  library    {}", config::tilde_path(&library.path));
        println!("  extension  {}", config::tilde_path(&ext_dir));
        println!();
        match family {
            Family::Chrome => {
                println!("To add the extension (once):");
                println!("  1. Open chrome://extensions");
                println!("  2. Turn on \"Developer mode\" (top right)");
                println!(
                    "  3. Click \"Load unpacked\" and choose {}",
                    config::tilde_path(&ext_dir)
                );
                println!();
                println!("After upgrading cairn, run `cairn browser install` again and click the");
                println!("reload button on the extension's card in chrome://extensions.");
            }
            Family::Firefox => {
                println!("To add the extension:");
                println!("  1. Open about:debugging#/runtime/this-firefox");
                println!(
                    "  2. Click \"Load Temporary Add-on\" and choose {}/manifest.json",
                    config::tilde_path(&ext_dir)
                );
                println!();
                println!("Firefox removes temporary add-ons when it quits. To keep it, use");
                println!("Firefox Developer Edition or Nightly with xpinstall.signatures.required");
                println!("set to false in about:config, or sign it yourself with `web-ext sign`.");
            }
        }
        println!();
    }
    Ok(())
}

/// The extension's files for `family`, as written: the shared files plus
/// that browser's manifest as `manifest.json`.
fn extension_files(family: Family) -> impl Iterator<Item = (&'static str, &'static [u8])> {
    let manifest = match family {
        Family::Chrome => CHROME_MANIFEST,
        Family::Firefox => FIREFOX_MANIFEST,
    };
    std::iter::once(("manifest.json", manifest)).chain(SHARED_FILES.iter().copied())
}

fn write_extension(dir: &Path, family: Family) -> Result<()> {
    for (name, bytes) in extension_files(family) {
        let path = dir.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create {}", parent.display()))?;
        }
        std::fs::write(&path, bytes)
            .with_context(|| format!("Failed to write {}", path.display()))?;
    }
    Ok(())
}

/// Write both versions of the extension under `dir`, for `web-ext build`
/// or `web-ext sign`. Unlike `install`, this touches no browser.
pub fn export(dir: &Path) -> Result<()> {
    for (family, name) in [(Family::Chrome, "chrome"), (Family::Firefox, "firefox")] {
        let out = dir.join(name);
        write_extension(&out, family)?;
        println!("{}", out.display());
    }
    Ok(())
}

fn write_executable(path: &Path, contents: &str) -> Result<()> {
    std::fs::write(path, contents)
        .with_context(|| format!("Failed to write {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let mut removed = 0;
    // Every known browser, installed or not, so nothing is left behind.
    for browser in browser_dirs() {
        let name = browser.name;
        let path = browser.hosts_dir.join(format!("{HOST_NAME}.json"));
        if path.exists() {
            std::fs::remove_file(&path)
                .with_context(|| format!("Failed to remove {}", path.display()))?;
            println!("Disconnected {name}.");
            removed += 1;
        }
    }
    if removed == 0 {
        println!("cairn was not connected to any browser.");
    }
    println!(
        "Remove the extension itself from chrome://extensions or about:addons. Its files are in {} and {}.",
        config::tilde_path(&extension_dir(Family::Chrome)),
        config::tilde_path(&extension_dir(Family::Firefox)),
    );
    Ok(())
}

pub fn status() -> Result<()> {
    let mut any = false;
    for browser in installed_browsers() {
        let name = browser.name;
        let path = browser.hosts_dir.join(format!("{HOST_NAME}.json"));
        let Ok(text) = std::fs::read_to_string(&path) else {
            println!("{name:16} not connected");
            continue;
        };
        any = true;
        let wrapper = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v["path"].as_str().map(PathBuf::from));
        let library = wrapper
            .as_deref()
            .and_then(|w| std::fs::read_to_string(w).ok())
            .and_then(|script| wrapper_library(&script));
        match (wrapper, library) {
            (Some(w), Some(lib)) if w.exists() => {
                println!("{name:16} connected → {lib}");
            }
            _ => println!("{name:16} broken: run `cairn browser install` again"),
        }
    }
    if !any {
        println!("Run `cairn browser install` to connect the browser extension.");
    }
    Ok(())
}

/// The library path pinned in a wrapper script, for `status`.
fn wrapper_library(script: &str) -> Option<String> {
    let line = script.lines().find(|l| l.starts_with("exec "))?;
    let after = line.split(" --library ").nth(1)?;
    let quoted = after.strip_prefix('\'')?;
    let end = quoted.find("' ")?;
    Some(config::tilde_path(Path::new(
        &quoted[..end].replace(r"'\''", "'"),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn extension_id_matches_the_manifest_key() {
        use base64::Engine;
        let key = base64::engine::general_purpose::STANDARD
            .decode(manifest(CHROME_MANIFEST)["key"].as_str().unwrap())
            .unwrap();
        // Chrome's ID: first 16 bytes of SHA-256(key), hex digits 0-f as a-p.
        let digest = <sha2::Sha256 as sha2::Digest>::digest(&key);
        let id: String = digest[..16]
            .iter()
            .flat_map(|b| [b >> 4, b & 0xf])
            .map(|n| (b'a' + n) as char)
            .collect();
        assert_eq!(id, EXTENSION_ID);
    }

    #[test]
    fn wrapper_pins_the_library_and_status_can_read_it_back() {
        let script = wrapper_script(
            Path::new("/Users/me/.local/bin/cairn"),
            Path::new("/Users/me/it's here/bookmarks.db"),
        );
        assert!(script.starts_with("#!/bin/sh\n"));
        assert!(script.contains("exec '/Users/me/.local/bin/cairn' --library '/Users/me/it'\\''s here/bookmarks.db' \"$@\""));
        assert_eq!(
            wrapper_library(&script).as_deref(),
            Some("/Users/me/it's here/bookmarks.db")
        );
    }

    #[test]
    fn host_manifest_only_allows_our_extension() {
        let manifest = host_manifest(Family::Chrome, Path::new("/x/cairn-host.sh"));
        assert_eq!(manifest["name"], HOST_NAME);
        assert_eq!(manifest["type"], "stdio");
        assert_eq!(
            manifest["allowed_origins"],
            json!([format!("chrome-extension://{EXTENSION_ID}/")])
        );
        assert!(manifest.get("allowed_extensions").is_none());

        let manifest = host_manifest(Family::Firefox, Path::new("/x/cairn-host.sh"));
        assert_eq!(manifest["name"], HOST_NAME);
        assert_eq!(
            manifest["allowed_extensions"],
            json!([FIREFOX_EXTENSION_ID])
        );
        assert!(manifest.get("allowed_origins").is_none());
    }

    fn manifest(bytes: &[u8]) -> Value {
        serde_json::from_slice(bytes).unwrap()
    }

    #[test]
    fn firefox_id_matches_the_manifest() {
        let firefox = manifest(FIREFOX_MANIFEST);
        assert_eq!(
            firefox["browser_specific_settings"]["gecko"]["id"],
            FIREFOX_EXTENSION_ID
        );
        assert!(firefox.get("key").is_none());
        assert_eq!(firefox["background"]["scripts"], json!(["background.js"]));
        assert!(firefox["background"].get("service_worker").is_none());
    }

    #[test]
    fn both_manifests_describe_the_same_extension() {
        let chrome = manifest(CHROME_MANIFEST);
        let firefox = manifest(FIREFOX_MANIFEST);
        assert_eq!(
            chrome["background"]["service_worker"],
            firefox["background"]["scripts"][0]
        );
        // Everything except the browser-specific fields.
        let shared = |mut m: Value| {
            let fields = m.as_object_mut().unwrap();
            for browser_only in [
                "key",
                "minimum_chrome_version",
                "background",
                "browser_specific_settings",
            ] {
                fields.remove(browser_only);
            }
            m
        };
        assert_eq!(
            shared(chrome),
            shared(firefox),
            "manifest.chrome.json and manifest.firefox.json differ"
        );
    }

    #[test]
    fn every_file_the_manifests_reference_is_bundled() {
        let bundled: Vec<&str> = SHARED_FILES.iter().map(|(name, _)| *name).collect();
        for bytes in [CHROME_MANIFEST, FIREFOX_MANIFEST] {
            let m = manifest(bytes);
            let mut referenced = vec![m["action"]["default_popup"].as_str().unwrap()];
            referenced.extend(
                m["icons"]
                    .as_object()
                    .unwrap()
                    .values()
                    .filter_map(Value::as_str),
            );
            referenced.extend(
                m["action"]["default_icon"]
                    .as_object()
                    .unwrap()
                    .values()
                    .filter_map(Value::as_str),
            );
            referenced.push(
                m["background"]["service_worker"]
                    .as_str()
                    .or_else(|| m["background"]["scripts"][0].as_str())
                    .unwrap(),
            );
            for file in referenced {
                assert!(bundled.contains(&file), "{file} is not in SHARED_FILES");
            }
        }
    }

    #[test]
    fn every_extension_file_is_embedded() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("extension");
        let mut on_disk = Vec::new();
        for entry in walk(&dir) {
            on_disk.push(
                entry
                    .strip_prefix(&dir)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/"),
            );
        }
        on_disk.sort();
        let mut embedded: Vec<String> = SHARED_FILES
            .iter()
            .map(|(n, _)| n.to_string())
            .chain([
                "manifest.chrome.json".into(),
                "manifest.firefox.json".into(),
            ])
            .collect();
        embedded.sort();
        assert_eq!(
            on_disk, embedded,
            "update SHARED_FILES in src/browser_setup.rs"
        );
    }

    #[test]
    fn export_writes_both_extensions_without_a_host() {
        let temp = tempdir().unwrap();
        export(temp.path()).unwrap();
        for (name, family) in [("chrome", Family::Chrome), ("firefox", Family::Firefox)] {
            let dir = temp.path().join(name);
            for (file, bytes) in extension_files(family) {
                assert_eq!(
                    std::fs::read(dir.join(file)).unwrap(),
                    bytes,
                    "{name}/{file}"
                );
            }
            assert!(!dir.join("cairn-host.sh").exists());
        }
        let firefox: Value = serde_json::from_slice(
            &std::fs::read(temp.path().join("firefox/manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            firefox["browser_specific_settings"]["gecko"]["id"],
            FIREFOX_EXTENSION_ID
        );
    }

    #[test]
    fn host_name_matches_the_extension() {
        let js = std::str::from_utf8(include_bytes!("../extension/cairn.js")).unwrap();
        assert!(js.contains(&format!("HOST = \"{HOST_NAME}\"")));
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                out.extend(walk(&path));
            } else {
                out.push(path);
            }
        }
        out
    }
}
