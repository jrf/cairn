use anyhow::Result;

use crate::db::Store;

pub struct ValidateResult {
    pub total: usize,
    pub fixed: usize,
    pub issues: Vec<String>,
}

impl ValidateResult {
    pub fn summary(&self) -> String {
        if self.issues.is_empty() && self.fixed == 0 {
            format!("Library OK — {} bookmarks", self.total)
        } else if self.fixed > 0 && self.issues.is_empty() {
            format!("Fixed {} issues", self.fixed)
        } else if self.fixed > 0 {
            format!(
                "{} issues, fixed {}",
                self.issues.len() + self.fixed,
                self.fixed
            )
        } else {
            format!("{} issues found", self.issues.len())
        }
    }
}

/// Check the library. With `fix`, repair what can be repaired automatically:
/// missing `added` dates, and a search index out of sync with the data.
pub fn validate(store: &mut Store, fix: bool) -> Result<ValidateResult> {
    let mut fixed = 0;
    if fix {
        fixed += store.fix_missing_added()?;
        let needs_reindex = store
            .check()?
            .iter()
            .any(|issue| issue.starts_with("search index"));
        if needs_reindex {
            store.rebuild_search()?;
            fixed += 1;
        }
    }
    Ok(ValidateResult {
        total: store.count()?,
        fixed,
        issues: store.check()?,
    })
}

pub fn run(store: &mut Store, fix: bool) -> Result<()> {
    let result = validate(store, fix)?;
    println!("{}", result.summary());
    for issue in &result.issues {
        println!("  {}", issue);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;
    use crate::db::NewBookmark;
    use crate::model::Bookmark;

    #[test]
    fn validation_is_read_only_without_fix() {
        let temp = tempdir().unwrap();
        let mut store = Store::open(&temp.path().join("lib.db")).unwrap();
        store
            .add(NewBookmark::new(Bookmark {
                url: "https://example.com/synthetic".to_string(),
                title: "Synthetic bookmark".to_string(),
                description: None,
                authors: vec![],
                site: Some("example.com".to_string()),
                year: None,
                tags: vec![],
                added: None,
            }))
            .unwrap();

        let result = validate(&mut store, false).unwrap();
        assert_eq!(result.fixed, 0);
        assert!(result.issues.iter().any(|i| i.contains("missing added")));

        let result = validate(&mut store, true).unwrap();
        assert_eq!(result.fixed, 1);
        assert!(result.issues.is_empty(), "{:?}", result.issues);
    }
}
