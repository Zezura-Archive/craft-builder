//! Phases 1 and 2: clone and sync one repo.

use crate::context::Ctx;
use crate::git;
use crate::github::fork::sync_fork;
use crate::repo::RepoItem;
use crate::report::Log;
use anyhow::{Context, Result, ensure};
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
    let (repo, branch) = (&item.repo, &item.branch);
    let dest = item.dest(&ctx.cfg.dest_dir);

    if branch.is_empty() {
        log.err(format!(
            "WARNING: {repo} has no default branch (empty repo?); skipping."
        ));
        return Err(format!("{repo} (no default branch)"));
    }

    if !dest.exists() {
        log.out(format!("Cloning into {}...", dest.display()));
        if let Err(err) = block_in_place(|| clone_atomically(item, &dest, &ctx.token, log)) {
            log.err(format!("Error: {err:#}"));
            log.err(format!("WARNING: failed to clone {repo}"));
            return Err(format!("{repo} (clone)"));
        }
    } else if !dest.join(".git").is_dir() {
        log.err(format!(
            "WARNING: {} exists but is not a git repository; skipping.",
            dest.display()
        ));
        return Err(format!("{repo} (not a git repo: {})", dest.display()));
    } else {
        check_origin(item, &dest, log)?;
        log.out(format!("Already cloned: {}", dest.display()));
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
        if let Err(cleanup) = std::fs::remove_dir_all(&partial) {
            log.err(format!(
                "WARNING: failed to remove {}: {cleanup}",
                partial.display()
            ));
        }
        return Err(err);
    }
    std::fs::rename(&partial, dest)
        .with_context(|| format!("failed to move {} into place", partial.display()))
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
fn check_origin(item: &RepoItem, dest: &Path, log: &mut Log) -> Result<(), String> {
    git::ensure_origin(dest, &item.repo).map_err(|err| {
        log.err(format!("Error: {err:#}"));
        format!("{} (unexpected origin)", item.repo)
    })
}

/// Syncs the fork on GitHub, then fast-forwards the local clone; failures as for [`clone_repo`].
pub async fn sync_repo(ctx: &Ctx, item: &RepoItem, log: &mut Log) -> Result<(), String> {
    let (repo, branch) = (&item.repo, &item.branch);
    let dest = item.dest(&ctx.cfg.dest_dir);

    if item.is_fork {
        let parent = &item.parent;
        if item.archived {
            log.err(format!(
                "WARNING: {repo} is archived (read-only) on GitHub; cannot sync it from {parent}."
            ));
            return Err(format!("{repo} (archived on GitHub)"));
        }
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

    if let Err(err) = block_in_place(|| git::update_local(&dest, branch, ctx.cfg.force, &ctx.token))
    {
        log.err(format!("Error: {err:#}"));
        log.err(format!(
            "WARNING: failed to update local {branch} in {}",
            dest.display()
        ));
        return Err(format!("{repo} (local update)"));
    }
    log.out(format!("Up to date: {} ({branch})", dest.display()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
