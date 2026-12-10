//! Phases 1 and 2: clone and sync one repo.

use crate::context::Ctx;
use crate::git;
use crate::github::fork::sync_fork;
use crate::repo::RepoItem;
use crate::report::Log;
use anyhow::{Context, Result};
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
    if partial.exists() {
        std::fs::remove_dir_all(&partial)
            .with_context(|| format!("failed to remove stale {}", partial.display()))?;
    }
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
