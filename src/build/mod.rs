//! Phase 3: build one synced repo for Linux and Windows.

pub mod deps;
pub mod fonts;
pub mod kind;
pub mod target;

use crate::config::Config;
use crate::git;
use crate::gitenv::GitEnv;
use crate::repo::RepoItem;
use crate::report::Log;
use anyhow::{Context, Result, anyhow};
use deps::Sources;
use kind::BuildKind;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use target::{LINUX, WINDOWS};

/// Creates `parent/name` with mode 0700, failing if it exists, and returns its path.
pub(crate) fn create_private_dir(parent: &Path, name: &str) -> Result<PathBuf> {
    let dir = parent.join(name);
    std::fs::create_dir_all(parent)
        .with_context(|| format!("failed to create {}", parent.display()))?;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .with_context(|| {
            format!(
                "failed to create {}; remove it if it is stale",
                dir.display()
            )
        })?;
    Ok(dir)
}

#[derive(Debug, Default)]
pub struct BuildOutcome {
    /// Failure entries to record, e.g. `owner/name (build: linux-x86_64)`.
    pub failures: Vec<String>,
    /// Fully built binary repo, to be released in phase 4.
    pub releasable: bool,
}

/// Builds one synced repo; `env` carries the git rewrites from [`deps::setup_rewrites`].
pub fn build_repo(
    cfg: &Config,
    env: &GitEnv,
    sources: &Sources,
    item: &RepoItem,
    log: &mut Log,
) -> BuildOutcome {
    let (repo, branch, name) = (&item.repo, &item.branch, item.name());
    let dir = item.dest(&cfg.dest_dir);
    let mut out = BuildOutcome::default();
    let fail =
        |out: &mut BuildOutcome, what: &str| out.failures.push(format!("{repo} (build: {what})"));

    if !matches!(git::head_branch(&dir), Ok(Some(head)) if head == *branch) {
        log.err(format!(
            "WARNING: {} is not on {branch}; not building it.",
            dir.display()
        ));
        fail(&mut out, &format!("working tree not on {branch}"));
        return out;
    }

    let build = match kind::repo_build(&dir, name, env) {
        Ok(build) => build,
        Err(err) => {
            log.err(format!("Error: {err:#}"));
            log.err(format!(
                "WARNING: failed to read the cargo metadata of {}; not building it.",
                dir.display()
            ));
            fail(&mut out, "cargo metadata");
            return out;
        }
    };
    let kind = build.kind;
    if kind == BuildKind::None {
        log.out(format!(
            "Not building {repo}: no binary or library targets (sync only)."
        ));
        return out;
    }

    let mut env = env.clone();
    match fonts::craft_fonts_ref(&dir) {
        Err(err) => {
            log.err(format!("Error: {err:#}"));
            log.err(format!(
                "WARNING: can't tell which storytold/craft-fonts commit {repo} releases with; not building it."
            ));
            fail(&mut out, "craft-fonts ref");
            return out;
        }
        Ok(None) => {}
        Ok(Some(git_ref)) => {
            if let Err(err) = fonts::prepare_craft_fonts(cfg, &env, &git_ref, log) {
                log.err(format!("Error: {err:#}"));
                log.err(format!("WARNING: failed to prepare storytold/craft-fonts@{git_ref}; not building {repo}."));
                fail(&mut out, &format!("craft-fonts {git_ref}"));
                return out;
            }
            env.set("CRAFT_FONTS_DIR", cfg.craft_fonts_cache.to_string_lossy());
            env.set("CRAFT_FONTS_REQUIRED", "1");
        }
    }

    let from_forks = match deps::prepare_git_deps(sources, &dir, &env, log) {
        Ok(from_forks) => from_forks,
        Err(err) => {
            log.err(format!("Error: {err:#}"));
            log.err(format!(
                "WARNING: failed to prepare the git dependencies {repo} pins; not building it."
            ));
            fail(&mut out, "git dependencies");
            return out;
        }
    };

    if let Err(err) = deps::fetch_dependencies(&dir, &cfg.cache_root, &env, from_forks, log) {
        log.err(format!("Error: {err:#}"));
        log.err(format!(
            "WARNING: failed to fetch the dependencies of {repo}; not building it."
        ));
        fail(&mut out, "fetch dependencies");
        return out;
    }

    let mut built = true;
    let windows_result = if kind == BuildKind::WindowsLib {
        log.out(format!(
            "Not building {repo} for Linux: it only declares Windows targets."
        ));
        target::build_target(cfg, &env, build, &dir, name, &WINDOWS, log)
    } else {
        let (linux_result, windows_result, windows_log) = std::thread::scope(|scope| {
            let windows = scope.spawn(|| {
                let mut windows_log = Log::buffered();
                let result =
                    target::build_target(cfg, &env, build, &dir, name, &WINDOWS, &mut windows_log);
                (result, windows_log.into_buffer())
            });
            let linux_result = target::build_target(cfg, &env, build, &dir, name, &LINUX, log);
            let (windows_result, windows_log) = windows
                .join()
                .unwrap_or_else(|_| (Err(anyhow!("the Windows build panicked")), String::new()));
            (linux_result, windows_result, windows_log)
        });
        if let Err(err) = linux_result {
            log.err(format!("Error: {err:#}"));
            log.err(format!("WARNING: Linux build of {repo} failed"));
            fail(&mut out, LINUX.label);
            built = false;
        }
        log.write_block(&windows_log);
        windows_result
    };
    if let Err(err) = windows_result {
        log.err(format!("Error: {err:#}"));
        log.err(format!("WARNING: Windows build of {repo} failed"));
        fail(&mut out, WINDOWS.label);
        built = false;
    }
    out.releasable = built && kind == BuildKind::Bin;
    out
}
