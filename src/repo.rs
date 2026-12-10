//! A configured repo, name validation and the `--only` matcher.

use anyhow::{Result, bail};
use regex::Regex;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// Whether a repo is built and released (app) or only synced for its dependents (library).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepoKind {
    App,
    Library,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoItem {
    /// `nameWithOwner`.
    pub repo: String,
    /// `isFork` and the parent still exists; implies a non-empty `parent`.
    pub is_fork: bool,
    pub archived: bool,
    /// `viewerPermission`, or `NONE`.
    pub permission: String,
    /// Parent's default branch for forks, else the repo's own; empty if none.
    pub branch: String,
    /// Parent `nameWithOwner`, or empty.
    pub parent: String,
    pub kind: RepoKind,
}

impl RepoItem {
    pub fn name(&self) -> &str {
        self.repo
            .split_once('/')
            .map_or(&self.repo, |(_, name)| name)
    }

    pub fn owner(&self) -> &str {
        self.repo.split_once('/').map_or("", |(owner, _)| owner)
    }

    /// The parent if there is one, else the repo itself.
    pub fn upstream(&self) -> &str {
        if self.parent.is_empty() {
            &self.repo
        } else {
            &self.parent
        }
    }

    pub fn dest(&self, dest_dir: &Path) -> PathBuf {
        dest_dir.join(self.name())
    }

    /// Case-insensitive owner comparison (GitHub owners are case-insensitive).
    pub fn is_owned_by(&self, owner: &str) -> bool {
        self.owner().eq_ignore_ascii_case(owner)
    }

    /// True if `wanted` equals `owner/name`, `name`, or the parent (case-insensitive).
    pub fn matches(&self, wanted: &str) -> bool {
        wanted.eq_ignore_ascii_case(&self.repo)
            || wanted.eq_ignore_ascii_case(self.name())
            || (!self.parent.is_empty() && wanted.eq_ignore_ascii_case(&self.parent))
    }

    /// Whether the viewer can push (ADMIN, MAINTAIN or WRITE).
    pub fn can_write(&self) -> bool {
        matches!(self.permission.as_str(), "ADMIN" | "MAINTAIN" | "WRITE")
    }
}

fn is_plain_segment(s: &str) -> bool {
    static SEGMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_.-]+$").unwrap());
    SEGMENT.is_match(s) && s != "." && s != ".."
}

/// Names end up in paths, URLs and git config keys, so only plain ones pass. `what` names the value in the error.
pub fn validate_segment(what: &str, value: &str) -> Result<(), String> {
    if is_plain_segment(value) {
        Ok(())
    } else {
        Err(format!("unsafe {what} {value:?}"))
    }
}

/// Checks that a repo's `owner/name`, its parent and its branch are safe to use in paths, URLs and git config.
pub fn validate(item: &RepoItem) -> Result<(), String> {
    let plain = |s: &str| {
        s.split_once('/')
            .is_some_and(|(owner, name)| is_plain_segment(owner) && is_plain_segment(name))
    };
    let (owner, name) = item
        .repo
        .split_once('/')
        .ok_or_else(|| format!("repository {:?} is not owner/name", item.repo))?;
    validate_segment("owner", owner)?;
    validate_segment("name", name)?;
    if !item.parent.is_empty() && !plain(&item.parent) {
        return Err(format!("unsafe parent name '{}'", item.parent));
    }
    if item
        .branch
        .contains(|c: char| matches!(c, '#' | '?' | '%') || c.is_whitespace())
    {
        return Err(format!("unsafe branch name '{}'", item.branch));
    }
    Ok(())
}

pub fn ensure_unique_names(items: &[RepoItem]) -> Result<()> {
    let mut seen: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    for item in items {
        if let Some(first) = seen.insert(item.name(), &item.repo) {
            bail!(
                "{first} and {} share the directory name '{}'; narrow the selection with --only.",
                item.repo,
                item.name()
            );
        }
    }
    Ok(())
}

/// Narrow the apps to those matching any wanted name; every name must match an app.
pub fn select_only(all: &[RepoItem], wanted: &[String]) -> Result<Vec<RepoItem>> {
    let all: Vec<&RepoItem> = all.iter().filter(|i| i.kind == RepoKind::App).collect();
    let unmatched: Vec<&str> = wanted
        .iter()
        .filter(|w| !all.iter().any(|item| item.matches(w)))
        .map(String::as_str)
        .collect();
    if !unmatched.is_empty() {
        let listing: String = all.iter().map(|i| format!("\n  {}", i.repo)).collect();
        bail!(
            "--only matched no app for: {}\nApps in the config:{listing}",
            unmatched.join(" ")
        );
    }
    Ok(all
        .into_iter()
        .filter(|item| wanted.iter().any(|w| item.matches(w)))
        .map(|item| (*item).clone())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(repo: &str, parent: &str) -> RepoItem {
        RepoItem {
            repo: repo.into(),
            is_fork: !parent.is_empty(),
            archived: false,
            permission: "ADMIN".into(),
            branch: "main".into(),
            parent: parent.into(),
            kind: RepoKind::App,
        }
    }

    fn library(repo: &str) -> RepoItem {
        RepoItem {
            kind: RepoKind::Library,
            ..item(repo, "")
        }
    }

    fn wanted(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn accessors() {
        let i = item("Fork/app", "Up/app");
        assert_eq!(
            (i.name(), i.owner(), i.upstream()),
            ("app", "Fork", "Up/app")
        );
        assert_eq!(item("Me/lib", "").upstream(), "Me/lib");
        assert_eq!(i.dest(Path::new("/d")), Path::new("/d/app"));
        assert!(i.is_owned_by("fork"));
    }

    #[test]
    fn matches_repo_name_or_parent_case_insensitively() {
        let all = [item("Fork/app", "Up/app"), item("Me/lib", "")];
        for w in ["fork/APP", "APP", "up/app"] {
            assert_eq!(select_only(&all, &wanted(&[w])).unwrap().len(), 1, "{w}");
        }
        assert_eq!(
            select_only(&all, &wanted(&["me/lib", "app"]))
                .unwrap()
                .len(),
            2
        );
        assert!(select_only(&all, &wanted(&["Up/lib"])).is_err());
    }

    #[test]
    fn only_selects_apps_not_libraries() {
        let all = [item("Me/app", ""), library("Me/lib")];
        assert!(select_only(&all, &wanted(&["lib"])).is_err());
        let selected = select_only(&all, &wanted(&["app"])).unwrap();
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].kind, RepoKind::App);
    }

    #[test]
    fn names_must_be_plain() {
        assert!(
            validate_segment("name", "egui").is_ok() && validate_segment("name", "a.b-c_d").is_ok()
        );
        for bad in ["", ".", "..", "a/b", "a b"] {
            assert!(validate_segment("name", bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn validation_errors_name_the_bad_part() {
        let bad = |repo: &str| validate(&item(repo, "")).unwrap_err();
        assert_eq!(bad("Me/a b"), r#"unsafe name "a b""#);
        assert_eq!(bad("../x"), r#"unsafe owner "..""#);
        assert_eq!(bad("a/b/c"), r#"unsafe name "b/c""#);
        assert_eq!(bad("plain"), r#"repository "plain" is not owner/name"#);
        assert_eq!(
            validate_segment("fork_owner", "a/b").unwrap_err(),
            r#"unsafe fork_owner "a/b""#
        );
    }

    #[test]
    fn unmatched_names_are_listed_with_all_repos() {
        let all = [item("Me/lib", "")];
        let err = select_only(&all, &wanted(&["lib", "x", "y"]))
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "--only matched no app for: x y\nApps in the config:\n  Me/lib"
        );
    }

    #[test]
    fn same_name_under_different_owners_is_an_error() {
        assert!(ensure_unique_names(&[item("A/x", ""), item("B/y", "")]).is_ok());
        let err = ensure_unique_names(&[item("A/x", ""), item("B/x", "")]).unwrap_err();
        assert_eq!(
            err.to_string(),
            "A/x and B/x share the directory name 'x'; narrow the selection with --only."
        );
    }
}
