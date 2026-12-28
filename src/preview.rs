//! `--dry-run`: says what a run would do, reading only.

use crate::context::Ctx;
use crate::git;
use crate::gitenv::GitEnv;
use crate::github::fork::{compare_with_parent, diverged_error};
use crate::github::release;
use crate::repo::{RepoItem, RepoKind};
use crate::report::Log;
use crate::sync;
use anyhow::{Context, Result};
use serde_json::Value;
use std::process::ExitCode;
use tokio::task::block_in_place;

const NOT_RELEASED: &str = "would build it, but not release it";

/// Previews every repo; fails if one of them can't be synced or looked up.
pub async fn run(ctx: &Ctx, items: &[RepoItem]) -> ExitCode {
    let env = GitEnv::new(&ctx.cfg, &ctx.token);
    let mut log = Log::live();
    let mut failures = Vec::new();
    for item in items {
        log.header(&item.repo);
        if let Err(failure) = preview_repo(ctx, &env, item, &mut log).await {
            failures.push(failure);
        }
    }
    log.out("");
    log.out("Dry run: nothing was changed.");
    if failures.is_empty() {
        return ExitCode::SUCCESS;
    }
    log.err(format!("{} repo(s) would fail:", failures.len()));
    for failure in failures {
        log.err(format!("  {failure}"));
    }
    ExitCode::FAILURE
}

/// Failures as for [`sync::clone_repo`].
async fn preview_repo(
    ctx: &Ctx,
    env: &GitEnv,
    item: &RepoItem,
    log: &mut Log,
) -> Result<(), String> {
    let dest = item.dest(&ctx.cfg.dest_dir);
    sync::check_has_branch(item, log)?;
    if dest.exists() {
        sync::check_clone(item, &dest, log)?;
    }
    sync::check_not_archived(item, log)?;
    if dest.exists() {
        sync::check_branch(item, &dest, log)?;
    }

    let result = async {
        let changes = preview_sync(ctx, item, log).await?;
        if item.kind == RepoKind::App && ctx.cfg.build {
            preview_build(ctx, env, item, changes, log).await?;
        }
        anyhow::Ok(())
    }
    .await;
    result.map_err(|err| {
        log.err(format!("Error: {err:#}"));
        format!("{} (preview)", item.repo)
    })
}

/// Whether the clone would change, so that what it holds now isn't what would be built.
async fn preview_sync(ctx: &Ctx, item: &RepoItem, log: &mut Log) -> Result<bool> {
    let (repo, branch, parent) = (&item.repo, &item.branch, &item.parent);
    let mut fork_changes = false;
    if item.is_fork {
        match compare_with_parent(&ctx.gh, item).await?.as_str() {
            "diverged" if !ctx.cfg.force => return Err(diverged_error(branch)),
            "diverged" => {
                log.out(format!(
                    "Would reset {repo}:{branch} to {parent}:{branch} on GitHub, discarding its own commits."
                ));
                fork_changes = true;
            }
            "behind" => {
                log.out(format!(
                    "Would sync {repo}:{branch} from {parent}:{branch} on GitHub."
                ));
                fork_changes = true;
            }
            _ => log.out(format!("{repo} has every commit of {parent}:{branch}.")),
        }
    }

    let dest = item.dest(&ctx.cfg.dest_dir);
    if !dest.exists() {
        log.out(format!("Would clone into {}.", dest.display()));
        return Ok(true);
    }
    let remote = remote_head(ctx, item).await?;
    let local = git::rev_parse(&dest, "HEAD")?;
    let edited = !git::uncommitted_paths(&dest, false)?.is_empty();
    let dest_name = dest.display();
    if ctx.cfg.force {
        let resets = fork_changes || remote != local || edited;
        log.out(if resets {
            format!("Would reset {dest_name}, discarding local commits and changes.")
        } else {
            format!("Up to date: {dest_name}")
        });
        return Ok(resets);
    }
    if !fork_changes && remote == local {
        log.out(format!("Up to date: {dest_name}"));
        return Ok(false);
    }
    if !fork_changes && git::contains(&dest, &local, &remote)? {
        log.out(format!("{dest_name} has commits that {repo} lacks."));
        return Ok(false);
    }
    log.out(format!(
        "Would fast-forward {dest_name}, or fail if it has diverged or local changes are in the way."
    ));
    Ok(true)
}

async fn remote_head(ctx: &Ctx, item: &RepoItem) -> Result<String> {
    let (repo, branch) = (&item.repo, &item.branch);
    let head: Value = ctx
        .gh
        .get(format!("/repos/{repo}/git/ref/heads/{branch}"), None::<&()>)
        .await
        .with_context(|| format!("failed to read {branch} of {repo}"))?;
    let sha = head["object"]["sha"]
        .as_str()
        .with_context(|| format!("no sha for {branch} of {repo}"))?;
    Ok(sha.to_owned())
}

/// `changes` is the result of [`preview_sync`]; the version isn't known yet if it is true. Fails if the release would.
async fn preview_build(
    ctx: &Ctx,
    env: &GitEnv,
    item: &RepoItem,
    changes: bool,
    log: &mut Log,
) -> Result<()> {
    if !ctx.cfg.release {
        log.out("Would build it.");
    } else if !item.is_owned_by(&ctx.cfg.fork_owner) {
        log.out(format!(
            "Would build it, but not release it: owned by {}, not {}.",
            item.owner(),
            ctx.cfg.fork_owner
        ));
    } else if changes {
        let dest = item.dest(&ctx.cfg.dest_dir);
        if dest.exists() {
            // A reset removes changes to tracked files, but not untracked ones.
            release::ensure_committed(&dest, !ctx.cfg.force).context(NOT_RELEASED)?;
        }
        log.out("Would build the new commit and release it, unless it is already released.");
    } else {
        let dest = item.dest(&ctx.cfg.dest_dir);
        let source =
            block_in_place(|| release::snapshot(&dest, env, item)).context(NOT_RELEASED)?;
        let (tag, sha) = (source.tag(), &source.sha);
        log.out(if release::is_released(&ctx.gh, item, &source).await? {
            format!("Would not build it: {tag} is already released from {sha}.")
        } else {
            format!("Would build it and release {tag} from {sha}.")
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::testing::{self, FakeGitHub, TempDir};
    use serde_json::json;
    use std::path::{Path, PathBuf};

    const COMPARE: &str = "GET /repos/O/app/compare/Up:main...O:main";

    fn config(root: &Path) -> Config {
        Config {
            fork_owner: "O".into(),
            ..testing::config(root)
        }
    }

    async fn preview(ctx: &Ctx) -> (Result<(), String>, String) {
        let mut log = Log::buffered();
        let env = testing::git_env(&ctx.cfg);
        let result = preview_repo(ctx, &env, &testing::fork("app"), &mut log).await;
        (result, log.into_buffer())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn missing_repo_is_announced_but_not_cloned() {
        let root = TempDir::new();
        let gh = FakeGitHub::start(&[]);
        let ctx = gh.ctx(config(&root));
        let (result, log) = preview(&ctx).await;
        assert_eq!(result, Ok(()));
        for expected in ["Would sync O/app:main", "Would clone into", "release it"] {
            assert!(log.contains(expected), "{log}");
        }
        assert!(gh.requests().is_empty());
        assert!(!ctx.cfg.dest_dir.exists());
    }

    /// A clone of the app at the head of its origin; returns that commit too.
    fn cloned(root: &Path) -> (Config, PathBuf, String) {
        let cfg = config(root);
        let (origin, clone) = (root.join("origin"), cfg.dest_dir.join("app"));
        testing::init(&origin);
        testing::commit_app(&origin, "app");
        testing::clone(&origin, &clone);
        let url = "https://github.com/O/app.git";
        testing::git(&clone, &["remote", "set-url", "origin", url]);
        let sha = testing::git(&origin, &["rev-parse", "HEAD"]);
        (cfg, clone, sha)
    }

    /// Previews against a fork that is level with its parent, with its branch at `head`.
    async fn preview_at(cfg: Config, head: &str) -> (Result<(), String>, String) {
        let head = json!({ "object": { "type": "commit", "sha": head } });
        let releases = "GET /repos/O/app/releases?per_page=100&page=1";
        let gh = FakeGitHub::start(&[
            (COMPARE, 200, json!({ "status": "identical" })),
            ("GET /repos/O/app/git/ref/heads/main", 200, head),
            (releases, 200, json!([])),
        ]);
        let result = preview(&gh.ctx(cfg)).await;
        assert!(gh.requests().iter().all(|r| r.starts_with("GET ")));
        result
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn current_clone_shows_what_would_be_released() {
        let root = TempDir::new();
        let (cfg, _, sha) = cloned(&root);
        let (result, log) = preview_at(cfg, &sha).await;
        assert_eq!(result, Ok(()), "{log}");
        assert!(log.contains("Up to date"), "{log}");
        let expected = format!("Would build it and release v1.2.3-forked from {sha}.");
        assert!(log.contains(&expected), "{log}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unpushed_commit_would_not_be_released() {
        let root = TempDir::new();
        let (cfg, clone, sha) = cloned(&root);
        testing::commit(&clone, "local", "mine");
        let (result, log) = preview_at(cfg, &sha).await;
        assert!(result.is_err(), "{log}");
        assert!(log.contains("has commits that O/app lacks"), "{log}");
        assert!(log.contains("unpushed"), "{log}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn forced_run_would_discard_edits_but_not_untracked_files() {
        let root = TempDir::new();
        let (mut cfg, clone, sha) = cloned(&root);
        cfg.force = true;
        std::fs::write(clone.join("Cargo.toml"), "edited").unwrap();
        let (result, log) = preview_at(cfg.clone(), &sha).await;
        assert_eq!(result, Ok(()), "{log}");
        assert!(
            log.contains("discarding local commits and changes"),
            "{log}"
        );

        std::fs::write(clone.join("untracked"), "").unwrap();
        let (result, log) = preview_at(cfg, &sha).await;
        assert!(result.is_err(), "{log}");
        assert!(log.contains("not release it"), "{log}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn untracked_file_blocks_the_release_of_new_commits() {
        let root = TempDir::new();
        let (cfg, clone, _) = cloned(&root);
        std::fs::write(clone.join("untracked"), "").unwrap();
        let (result, log) = preview_at(cfg, &"1".repeat(40)).await;
        assert!(result.is_err(), "{log}");
        assert!(log.contains("Would fast-forward"), "{log}");
        assert!(log.contains("not release it"), "{log}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn diverged_fork_would_fail_unless_forced() {
        for (force, expected) in [
            (false, "diverging changes"),
            (true, "Would reset O/app:main"),
        ] {
            let root = TempDir::new();
            let gh = FakeGitHub::start(&[(COMPARE, 200, json!({ "status": "diverged" }))]);
            let mut ctx = gh.ctx(config(&root));
            ctx.cfg.force = force;
            let (result, log) = preview(&ctx).await;
            assert_eq!(result.is_ok(), force);
            assert!(log.contains(expected), "{log}");
        }
    }
}
