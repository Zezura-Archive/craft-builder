//! Phases 1 and 2: clone and sync one repo.

use crate::context::Ctx;
use crate::git;
use crate::github::fork::sync_fork;
use crate::repo::RepoItem;
use crate::report::Log;
use anyhow::{Context, Result, ensure};
use std::io::ErrorKind;
use std::path::Path;
use tokio::task::block_in_place;

#[derive(Clone, Copy)]
pub enum Step {
    Clone,
    Sync,
}

impl Step {
    /// Lowercase name, used in failure entries.
    pub fn name(self) -> &'static str {
        match self {
            Step::Clone => "clone",
            Step::Sync => "sync",
        }
    }

    pub async fn run(self, ctx: &Ctx, item: &RepoItem, log: &mut Log) -> Result<(), String> {
        match self {
            Step::Clone => clone_repo(ctx, item, log),
            Step::Sync => sync_repo(ctx, item, log).await,
        }
    }
}

/// Clones the repo if missing; on failure returns the failure entry, e.g. `owner/name (clone)`, after logging details.
pub fn clone_repo(ctx: &Ctx, item: &RepoItem, log: &mut Log) -> Result<(), String> {
    let repo = &item.repo;
    let dest = item.dest(&ctx.cfg.dest_dir);

    check_has_branch(item, log)?;
    if !dest.exists() {
        log.out(format!("Cloning into {}...", dest.display()));
        if let Err(err) = block_in_place(|| clone_atomically(item, &dest, &ctx.token, log)) {
            log.err(format!("Error: {err:#}"));
            log.err(format!("WARNING: failed to clone {repo}"));
            return Err(format!("{repo} (clone)"));
        }
    } else {
        check_clone(item, &dest, log)?;
        log.out(format!("Already cloned: {}", dest.display()));
    }
    Ok(())
}

pub fn check_has_branch(item: &RepoItem, log: &mut Log) -> Result<(), String> {
    let repo = &item.repo;
    if item.branch.is_empty() {
        log.err(format!(
            "WARNING: {repo} has no default branch (empty repo?); skipping."
        ));
        return Err(format!("{repo} (no default branch)"));
    }
    Ok(())
}

/// Clones next to `dest` and renames into place, so a failed clone never leaves a partial `dest`.
fn clone_atomically(item: &RepoItem, dest: &Path, token: &str, log: &mut Log) -> Result<()> {
    let mut name = dest
        .file_name()
        .context("destination has no name")?
        .to_owned();
    name.push(".partial");
    let partial = dest.with_file_name(name);
    remove_stale_partial(&partial)?;
    if let Err(err) = git::clone_repo(item, &partial, token) {
        remove_failed_clone(&partial, log);
        return Err(err);
    }
    std::fs::rename(&partial, dest)
        .with_context(|| format!("failed to move {} into place", partial.display()))
}

/// libgit2 may have removed the directory itself.
fn remove_failed_clone(partial: &Path, log: &mut Log) {
    if let Err(err) = std::fs::remove_dir_all(partial)
        && err.kind() != ErrorKind::NotFound
    {
        log.err(format!(
            "WARNING: failed to remove {}: {err}",
            partial.display()
        ));
    }
}

/// Removes what a failed earlier run left at `partial`; anything that isn't a partial clone is not ours to delete.
fn remove_stale_partial(partial: &Path) -> Result<()> {
    if partial.symlink_metadata().is_err() {
        return Ok(());
    }
    ensure!(
        !partial.is_symlink() && partial.join(".git").exists(),
        "{} exists and is not a partial clone; remove it and run again.",
        partial.display()
    );
    std::fs::remove_dir_all(partial)
        .with_context(|| format!("failed to remove stale {}", partial.display()))
}

/// An existing clone must have `item.repo` as origin; syncing (especially `--force`) would otherwise rewrite someone else's repo.
pub fn check_clone(item: &RepoItem, dest: &Path, log: &mut Log) -> Result<(), String> {
    if !dest.join(".git").is_dir() {
        log.err(format!(
            "WARNING: {} exists but is not a git repository; skipping.",
            dest.display()
        ));
        return Err(format!(
            "{} (not a git repo: {})",
            item.repo,
            dest.display()
        ));
    }
    git::ensure_origin(dest, &item.repo).map_err(|err| {
        log.err(format!("Error: {err:#}"));
        format!("{} (unexpected origin)", item.repo)
    })
}

/// An archived fork can't be synced.
pub fn check_not_archived(item: &RepoItem, log: &mut Log) -> Result<(), String> {
    let (repo, parent) = (&item.repo, &item.parent);
    if item.is_fork && item.archived {
        log.err(format!(
            "WARNING: {repo} is archived (read-only) on GitHub; cannot sync it from {parent}."
        ));
        return Err(format!("{repo} (archived on GitHub)"));
    }
    Ok(())
}

/// Only a clone on the default branch can be synced.
pub fn check_branch(item: &RepoItem, dest: &Path, log: &mut Log) -> Result<(), String> {
    let (repo, branch) = (&item.repo, &item.branch);
    let current = match git::head_branch(dest) {
        Ok(Some(head)) if head == *branch => return Ok(()),
        Ok(Some(head)) => head,
        Ok(None) => "a detached HEAD".into(),
        Err(err) => {
            log.err(format!("Error: {err:#}"));
            return Err(format!("{repo} (local update)"));
        }
    };
    log.err(format!(
        "WARNING: {} is on {current}, not {branch}; not syncing it. Check out {branch} and run again.",
        dest.display()
    ));
    Err(format!("{repo} (working tree not on {branch})"))
}

/// Syncs the fork on GitHub, then fast-forwards the local clone; failures as for [`clone_repo`].
pub async fn sync_repo(ctx: &Ctx, item: &RepoItem, log: &mut Log) -> Result<(), String> {
    let (repo, branch) = (&item.repo, &item.branch);
    let dest = item.dest(&ctx.cfg.dest_dir);

    let parent = &item.parent;
    check_not_archived(item, log)?;
    // Before the GitHub sync, so a clone that can't follow leaves every ref alone.
    check_branch(item, &dest, log)?;

    if item.is_fork {
        log.out(format!(
            "Syncing {repo}:{branch} from {parent}:{branch} on GitHub..."
        ));
        if let Err(err) = sync_fork(&ctx.gh, item, ctx.cfg.force).await {
            log.err(format!("Error: {err:#}"));
            log.err(format!(
                "WARNING: failed to sync {repo} from {parent} (diverged? retry with --force)."
            ));
            return Err(format!("{repo} (GitHub sync)"));
        }
    }

    match block_in_place(|| git::update_local(&dest, branch, ctx.cfg.force, &ctx.token)) {
        Ok(kept_tags) => {
            for tag in kept_tags {
                log.err(format!(
                    "WARNING: kept local tag {tag}, which differs from origin's; --force overwrites it."
                ));
            }
        }
        Err(err) => {
            log.err(format!("Error: {err:#}"));
            log.err(format!(
                "WARNING: failed to update local {branch} in {}",
                dest.display()
            ));
            return Err(format!("{repo} (local update)"));
        }
    }
    log.out(format!("Up to date: {} ({branch})", dest.display()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{self, FakeGitHub, TempDir};
    use serde_json::json;
    use std::path::PathBuf;

    #[test]
    fn only_a_partial_clone_is_removed() {
        let root = std::env::temp_dir().join(format!("craft-builder-sync-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (clone, other, missing) = (root.join("a"), root.join("b"), root.join("c"));
        std::fs::create_dir_all(clone.join(".git")).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("notes.txt"), "x").unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&other, &link).unwrap();

        remove_stale_partial(&clone).unwrap();
        remove_stale_partial(&missing).unwrap();
        let errors = [&other, &link].map(|p| remove_stale_partial(p).unwrap_err().to_string());
        let survived = (!clone.exists(), other.join("notes.txt").exists());
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(survived, (true, true));
        for err in errors {
            assert!(err.contains("is not a partial clone"), "{err}");
        }
    }

    /// A context whose clone `r` tracks a local origin; returns that origin and the clone too.
    fn cloned(root: &TempDir, gh: &FakeGitHub) -> (Ctx, PathBuf, PathBuf) {
        let ctx = gh.ctx(testing::config(root));
        let (origin, clone) = (root.join("origin"), ctx.cfg.dest_dir.join("r"));
        testing::init(&origin);
        testing::commit(&origin, "a", "one");
        testing::clone(&origin, &clone);
        (ctx, origin, clone)
    }

    async fn sync(ctx: &Ctx, item: &RepoItem) -> Result<(), String> {
        sync_repo(ctx, item, &mut Log::buffered()).await
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sync_updates_the_fork_then_the_clone() {
        let root = TempDir::new();
        let gh = FakeGitHub::start(&[("POST /repos/O/r/merge-upstream", 200, json!({}))]);
        let (ctx, origin, clone) = cloned(&root, &gh);
        let sha = testing::commit(&origin, "b", "two");
        assert_eq!(sync(&ctx, &testing::fork("r")).await, Ok(()));
        assert_eq!(git::rev_parse(&clone, "HEAD").unwrap(), sha);
        assert_eq!(gh.requests().len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn non_fork_is_only_updated_locally() {
        let root = TempDir::new();
        let gh = FakeGitHub::start(&[]);
        let (ctx, origin, clone) = cloned(&root, &gh);
        let sha = testing::commit(&origin, "b", "two");
        let mut item = testing::fork("r");
        item.is_fork = false;
        assert_eq!(sync(&ctx, &item).await, Ok(()));
        assert_eq!(git::rev_parse(&clone, "HEAD").unwrap(), sha);
        assert!(gh.requests().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failed_github_sync_leaves_the_clone_alone() {
        let root = TempDir::new();
        let gh = FakeGitHub::start(&[]);
        let (ctx, origin, clone) = cloned(&root, &gh);
        let old = git::rev_parse(&clone, "HEAD").unwrap();
        testing::commit(&origin, "b", "two");
        let result = sync(&ctx, &testing::fork("r")).await;
        assert_eq!(result, Err("O/r (GitHub sync)".into()));
        assert_eq!(git::rev_parse(&clone, "HEAD").unwrap(), old);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn archived_fork_is_not_synced() {
        let root = TempDir::new();
        let gh = FakeGitHub::start(&[]);
        let ctx = gh.ctx(testing::config(&root));
        let mut item = testing::fork("r");
        item.archived = true;
        let result = sync(&ctx, &item).await;
        assert_eq!(result, Err("O/r (archived on GitHub)".into()));
        assert!(gh.requests().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn diverged_clone_fails_unless_forced() {
        let root = TempDir::new();
        let merge = ("POST /repos/O/r/merge-upstream", 200, json!({}));
        let gh = FakeGitHub::start(&[merge.clone(), merge]);
        let (mut ctx, origin, clone) = cloned(&root, &gh);
        testing::commit(&clone, "local", "local");
        let sha = testing::commit(&origin, "b", "two");
        let item = testing::fork("r");
        assert_eq!(sync(&ctx, &item).await, Err("O/r (local update)".into()));
        ctx.cfg.force = true;
        assert_eq!(sync(&ctx, &item).await, Ok(()));
        assert_eq!(git::rev_parse(&clone, "HEAD").unwrap(), sha);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn clone_off_the_default_branch_fails_even_with_force() {
        let root = TempDir::new();
        let gh = FakeGitHub::start(&[]);
        let (mut ctx, origin, clone) = cloned(&root, &gh);
        testing::commit(&origin, "b", "two");
        let cases: [(&[&str], bool, &str); 2] = [
            (&["checkout", "-q", "-b", "mine"], false, "mine"),
            (&["checkout", "-q", "--detach"], true, "a detached HEAD"),
        ];
        for (checkout, force, current) in cases {
            testing::git(&clone, checkout);
            ctx.cfg.force = force;
            let refs = testing::git(&clone, &["show-ref"]);
            let mut log = Log::buffered();
            let result = sync_repo(&ctx, &testing::fork("r"), &mut log).await;
            assert_eq!(result, Err("O/r (working tree not on main)".into()));
            assert_eq!(testing::git(&clone, &["show-ref"]), refs);
            let log = log.into_buffer();
            assert!(log.contains(&format!("is on {current}, not main")), "{log}");
        }
        assert!(gh.requests().is_empty());
    }

    #[test]
    fn only_a_real_cleanup_failure_is_reported() {
        let root = TempDir::new();
        let file = root.join("file");
        std::fs::write(&file, "").unwrap();
        let warning = |partial: &Path| {
            let mut log = Log::buffered();
            remove_failed_clone(partial, &mut log);
            log.into_buffer()
        };
        assert_eq!(warning(&root.join("missing")), "");
        assert!(warning(&file).contains("failed to remove"));
    }

    #[tokio::test]
    async fn existing_destination_must_be_a_clone_of_the_repo() {
        let root = TempDir::new();
        let ctx = FakeGitHub::start(&[]).ctx(testing::config(&root));
        let dest = &ctx.cfg.dest_dir;
        for (name, origin) in [("ours", "O/ours"), ("theirs", "Else/theirs")] {
            testing::init(&dest.join(name));
            let url = format!("https://github.com/{origin}.git");
            testing::git(&dest.join(name), &["remote", "add", "origin", &url]);
        }
        let plain = dest.join("plain");
        std::fs::create_dir(&plain).unwrap();
        let clone = |item: &RepoItem| clone_repo(&ctx, item, &mut Log::buffered());
        assert_eq!(clone(&testing::fork("ours")), Ok(()));
        let foreign = clone(&testing::fork("theirs"));
        assert_eq!(foreign, Err("O/theirs (unexpected origin)".into()));
        let not_git = format!("O/plain (not a git repo: {})", plain.display());
        assert_eq!(clone(&testing::fork("plain")), Err(not_git));
        let mut empty = testing::fork("empty");
        empty.branch.clear();
        assert_eq!(clone(&empty), Err("O/empty (no default branch)".into()));
    }
}
