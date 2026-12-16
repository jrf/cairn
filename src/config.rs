use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use serde::Deserialize;

#[derive(Debug, Deserialize, Clone)]
pub struct Config {
    /// Default library: a name from `[libraries]` or a database file path.
    pub library: Option<String>,
    /// Named libraries, in config-file order: `name = "path"`.
    #[serde(default)]
    pub libraries: toml::Table,
    pub editor: Option<String>,
    pub browser: Option<String>,
    pub theme: Option<String>,
    pub theme_catalog: Option<String>,
    pub layout: Option<String>,
}

impl Config {
    pub fn load() -> Result<Self> {
        let path = Self::config_path();
        if path.exists() {
            let contents = std::fs::read_to_string(&path)?;
            let config: Self = toml::from_str(&contents)?;
            config.check_libraries()?;
            Ok(config)
        } else {
            Ok(Self {
                library: None,
                libraries: toml::Table::new(),
                editor: None,
                browser: None,
                theme: None,
                theme_catalog: None,
                layout: None,
            })
        }
    }

    fn check_libraries(&self) -> Result<()> {
        for (name, value) in &self.libraries {
            if !value.is_str() {
                bail!(
                    "[libraries] {} in {} must be a path string",
                    name,
                    Self::config_path().display()
                );
            }
        }
        Ok(())
    }

    /// Named libraries from `[libraries]`, in config-file order.
    pub fn libraries(&self) -> Vec<Library> {
        self.libraries
            .iter()
            .filter_map(|(name, value)| {
                Some(Library {
                    name: Some(name.clone()),
                    path: expand(value.as_str()?),
                })
            })
            .collect()
    }

    /// Resolve the library to use.
    ///
    /// Order: explicit selection (`--library`) > `$CAIRN_LIBRARY` >
    /// `library` in config > `~/Bookmarks`. Each may be a name from
    /// `[libraries]` or a directory path.
    pub fn resolve_library(&self, selected: Option<&str>) -> Result<Library> {
        if let Some(selected) = selected {
            return self.lookup_library(selected);
        }
        // `$CAIRN_LIBRARY` and `library` predate named libraries and have
        // always been plain paths, so anything that is not a name stays a path.
        if let Ok(val) = std::env::var("CAIRN_LIBRARY")
            && !val.is_empty()
        {
            return Ok(self.name_or_path(&val));
        }
        if let Some(ref lib) = self.library {
            return Ok(self.name_or_path(lib));
        }
        Ok(self.label(default_library_path()))
    }

    fn find_named(&self, name: &str) -> Option<Library> {
        self.libraries()
            .into_iter()
            .find(|lib| lib.name.as_deref() == Some(name))
    }

    fn name_or_path(&self, value: &str) -> Library {
        self.find_named(value)
            .unwrap_or_else(|| self.label(expand(value)))
    }

    /// Strict lookup for an explicit `--library`: a name, or something that
    /// is clearly a path, so a typo in a name is reported rather than
    /// silently creating a new library directory.
    fn lookup_library(&self, selected: &str) -> Result<Library> {
        if let Some(library) = self.find_named(selected) {
            return Ok(library);
        }
        if looks_like_path(selected) || Path::new(selected).exists() {
            return Ok(self.label(expand(selected)));
        }
        let names: Vec<String> = self
            .libraries()
            .into_iter()
            .filter_map(|l| l.name)
            .collect();
        if names.is_empty() {
            bail!(
                "Unknown library \"{}\". Define it under [libraries] in {}, or pass a path.",
                selected,
                Self::config_path().display()
            );
        }
        bail!(
            "Unknown library \"{}\". Known libraries: {}",
            selected,
            names.join(", ")
        );
    }

    /// Attach the configured name to a library path when one matches.
    fn label(&self, path: PathBuf) -> Library {
        let name = self
            .libraries()
            .into_iter()
            .find(|lib| same_path(&lib.path, &path))
            .and_then(|lib| lib.name);
        Library { name, path }
    }

    pub fn editor(&self) -> String {
        std::env::var("EDITOR")
            .ok()
            .or_else(|| self.editor.clone())
            .unwrap_or_else(|| "vi".to_string())
    }

    pub fn browser(&self) -> String {
        std::env::var("CAIRN_BROWSER")
            .ok()
            .or_else(|| self.browser.clone())
            .unwrap_or_else(|| "open".to_string())
    }

    fn config_path() -> PathBuf {
        config_dir().join("config.toml")
    }
}

/// A bookmark library: one SQLite database file.
#[derive(Debug, Clone, PartialEq)]
pub struct Library {
    pub name: Option<String>,
    pub path: PathBuf,
}

impl Library {
    /// Short label for display: the configured name, else the path.
    pub fn label(&self) -> String {
        match &self.name {
            Some(name) => name.clone(),
            None => tilde_path(&self.path),
        }
    }
}

fn expand(path: &str) -> PathBuf {
    PathBuf::from(shellexpand::tilde(path).as_ref())
}

fn looks_like_path(s: &str) -> bool {
    s.contains(std::path::MAIN_SEPARATOR)
        || s.starts_with('~')
        || s.starts_with('.')
        || s.ends_with(".db")
}

fn same_path(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a.components().eq(b.components()),
    }
}

/// Display a path with the home directory shortened to `~`.
pub fn tilde_path(path: &Path) -> String {
    if let Some(home) = dirs::home_dir()
        && let Ok(rest) = path.strip_prefix(&home)
    {
        return if rest.as_os_str().is_empty() {
            "~".to_string()
        } else {
            format!("~/{}", rest.display())
        };
    }
    path.display().to_string()
}

/// Default library: `$XDG_DATA_HOME/cairn/bookmarks.db`, else
/// `~/.local/share/cairn/bookmarks.db` (also on macOS, alongside
/// `~/.config/cairn`, rather than `~/Library/Application Support`).
pub fn default_library_path() -> PathBuf {
    data_dir_from(
        std::env::var_os("XDG_DATA_HOME").map(PathBuf::from),
        dirs::home_dir(),
    )
    .join("cairn")
    .join("bookmarks.db")
}

fn data_dir_from(xdg_data_home: Option<PathBuf>, home: Option<PathBuf>) -> PathBuf {
    // The XDG spec says relative values must be ignored.
    match xdg_data_home {
        Some(dir) if dir.is_absolute() => dir,
        _ => home
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".local")
            .join("share"),
    }
}

pub fn config_dir() -> PathBuf {
    for candidate in config_dir_candidates() {
        if candidate.exists() {
            return candidate;
        }
    }
    // Nothing exists yet — return the preferred default for this platform.
    config_dir_candidates()
        .into_iter()
        .next()
        .unwrap_or_else(|| PathBuf::from("."))
}

fn config_dir_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(val) = std::env::var("XDG_CONFIG_HOME") {
        out.push(PathBuf::from(val).join("cairn"));
    }
    if let Some(home) = dirs::home_dir() {
        out.push(home.join(".config").join("cairn"));
    }
    if let Some(native) = dirs::config_dir() {
        let native = native.join("cairn");
        if !out.contains(&native) {
            out.push(native);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_library_follows_xdg_data_home() {
        let home = Some(PathBuf::from("/home/u"));
        assert_eq!(
            data_dir_from(None, home.clone()),
            PathBuf::from("/home/u/.local/share")
        );
        assert_eq!(
            data_dir_from(Some(PathBuf::from("/data")), home.clone()),
            PathBuf::from("/data")
        );
        assert_eq!(
            data_dir_from(Some(PathBuf::from("relative")), home),
            PathBuf::from("/home/u/.local/share"),
            "relative XDG_DATA_HOME is ignored"
        );
    }

    fn config(toml_src: &str) -> Config {
        let config: Config = toml::from_str(toml_src).unwrap();
        config.check_libraries().unwrap();
        config
    }

    #[test]
    fn libraries_keep_config_order_and_expand_tilde() {
        let c = config(
            r#"
            [libraries]
            work = "~/.local/share/cairn/work.db"
            alpha = "/tmp/alpha"
            "#,
        );
        let libs = c.libraries();
        let names: Vec<_> = libs.iter().map(|l| l.label()).collect();
        assert_eq!(names, vec!["work", "alpha"]);
        assert!(!libs[0].path.to_string_lossy().starts_with('~'));
    }

    #[test]
    fn selection_accepts_names_and_paths() {
        let c = config(
            r#"
            library = "work"
            [libraries]
            personal = "/tmp/cairn-personal.db"
            work = "/tmp/cairn-work.db"
            "#,
        );
        let lib = c.lookup_library("personal").unwrap();
        assert_eq!(lib.path, PathBuf::from("/tmp/cairn-personal.db"));

        // A path that matches a configured library picks up its name.
        let lib = c.lookup_library("/tmp/cairn-work.db").unwrap();
        assert_eq!(lib.name.as_deref(), Some("work"));

        let lib = c.lookup_library("/tmp/elsewhere").unwrap();
        assert_eq!(lib.name, None);

        let err = c.lookup_library("typo").unwrap_err().to_string();
        assert!(err.contains("personal, work"), "{}", err);

        // Env/config values fall back to a path instead of erroring.
        assert_eq!(c.name_or_path("work").name.as_deref(), Some("work"));
        assert_eq!(c.name_or_path("typo").path, PathBuf::from("typo"));
    }

    #[test]
    fn non_string_library_is_rejected() {
        let c: Config = toml::from_str("[libraries]\nwork = 3\n").unwrap();
        assert!(c.check_libraries().is_err());
    }
}
