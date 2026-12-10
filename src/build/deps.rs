//! Cargo git dependencies redirected to local clones or forks.

use crate::gitenv::GitEnv;
use crate::repo::RepoItem;
use crate::report::{CARGO_TIMEOUT, Log};
use anyhow::{Context, Result, ensure};
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

/// Where git dependencies come from; lives across all repos of a run.
#[derive(Debug, Default)]
pub struct Sources {
    /// Upstream `owner/name` to the clone in `dest_dir`.
    pub local: HashMap<String, PathBuf>,
    /// Upstream `owner/name` to our fork, for forks without a clone.
    pub fork: HashMap<String, String>,
}

/// Adds `insteadOf` rewrites to `env` for every configured app and library; returns where each upstream now comes from.
pub fn setup_rewrites(
    items: &[RepoItem],
    dest_dir: &Path,
    env: &mut GitEnv,
    log: &mut Log,
) -> Sources {
    let mut sources = Sources::default();
    for item in items {
        let upstream = item.upstream();
        let clone = item.dest(dest_dir);
        if clone.join(".git").is_dir() {
            log.out(format!(
                "Fetching git dependencies on {upstream} from {}.",
                clone.display()
            ));
            let key = format!("url.file://{}.insteadOf", clone.display());
            env.push_config(&key, format!("https://github.com/{upstream}.git"));
            env.push_config(&key, format!("https://github.com/{upstream}"));
            sources.local.insert(upstream.to_owned(), clone);
        } else if item.is_fork {
            log.out(format!(
                "Fetching git dependencies on {upstream} from {}.",
                item.repo
            ));
            env.push_config(
                format!("url.https://github.com/{}.insteadOf", item.repo),
                format!("https://github.com/{upstream}"),
            );
            sources.fork.insert(upstream.to_owned(), item.repo.clone());
        }
    }
    sources
}

/// Ensures the commits pinned in `dir/Cargo.lock` exist in their redirected clones, fetching missing ones.
/// Errors if there is no tracked `Cargo.lock` or a git dependency would come from upstream.
pub fn prepare_git_deps(sources: &Sources, dir: &Path, env: &GitEnv, log: &mut Log) -> Result<()> {
    let lock = dir.join("Cargo.lock");
    ensure!(
        lock.is_file() && crate::git::is_tracked(dir, "Cargo.lock")?,
        "{} has no Cargo.lock tracked by git; commit one so builds use the pinned dependencies.",
        dir.display()
    );
    let text = std::fs::read_to_string(&lock)
        .with_context(|| format!("failed to read {}", lock.display()))?;

    let mut seen = HashSet::new();
    let mut unredirected: Vec<String> = Vec::new();
    let mut missing: Vec<(PathBuf, Vec<String>)> = Vec::new();
    for (upstream, sha) in text.lines().filter_map(parse_git_source) {
        if !seen.insert((upstream.clone(), sha.clone())) {
            continue;
        }
        if let Some(clone) = sources.local.get(&upstream) {
            if crate::git::has_commit(clone, &sha) {
                continue;
            }
            match missing.iter_mut().find(|(d, _)| d == clone) {
                Some((_, shas)) => shas.push(sha),
                None => missing.push((clone.clone(), vec![sha])),
            }
        } else if !sources.fork.contains_key(&upstream) && !unredirected.contains(&upstream) {
            unredirected.push(upstream);
        }
    }
    ensure!(
        unredirected.is_empty(),
        "git dependencies would come from upstream: {}; add each one's fork to `libraries` in the config.",
        unredirected.join(", ")
    );

    for (clone, shas) in missing {
        log.out(format!(
            "Fetching {} pinned commit(s) into {}...",
            shas.len(),
            clone.display()
        ));
        let refs: Vec<&str> = shas.iter().map(String::as_str).collect();
        crate::git::fetch_cli(&clone, &refs, env, log)?;
    }
    Ok(())
}

/// Downloads every crate `dir/Cargo.lock` pins, with the GitHub token. `cargo fetch` runs no build code,
/// so the builds can then run `--offline` without credentials.
pub fn fetch_dependencies(dir: &Path, env: &GitEnv, log: &mut Log) -> Result<()> {
    let status = log
        .run_with_timeout(&mut fetch_command(dir, env), CARGO_TIMEOUT)
        .context("failed to run cargo fetch")?;
    ensure!(status.success(), "cargo fetch failed ({status})");
    Ok(())
}

fn fetch_command(dir: &Path, env: &GitEnv) -> Command {
    let mut cmd = Command::new("cargo");
    cmd.args(["fetch", "--locked"]).current_dir(dir);
    env.apply(&mut cmd);
    cmd
}

/// A GitHub URL gives `owner/name`; any other URL is returned whole.
fn parse_git_source(line: &str) -> Option<(String, String)> {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"^source = "git\+([^?#"]+)(\?[^#]*)?#([0-9a-f]{40})"$"#).unwrap()
    });
    static GITHUB: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^https://github\.com/([^/]+/.+)$").unwrap());
    let caps = RE.captures(line)?;
    let url = caps[1].strip_suffix(".git").unwrap_or(&caps[1]);
    let upstream = GITHUB
        .captures(url)
        .map_or(url, |c| c.get(1).unwrap().as_str());
    Some((upstream.to_owned(), caps[3].to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Options;
    use crate::config::Config;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn parse(line: &str) -> Option<(String, String)> {
        parse_git_source(line)
    }

    #[test]
    fn parses_source_lines_and_strips_dot_git() {
        let want = Some(("o/r".to_owned(), SHA.to_owned()));
        for url in ["o/r", "o/r.git"] {
            let line = format!(r#"source = "git+https://github.com/{url}#{SHA}""#);
            assert_eq!(parse(&line), want, "{url}");
        }
        let line = format!(r#"source = "git+https://github.com/o/r?branch=main#{SHA}""#);
        assert_eq!(parse(&line), want);
    }

    #[test]
    fn ignores_other_lines() {
        for line in [
            r#"source = "registry+https://github.com/rust-lang/crates.io-index""#,
            r#"source = "git+https://github.com/o/r#0123""#,
            r#" source = "git+https://github.com/o/r#0123456789abcdef0123456789abcdef01234567""#,
            "",
        ] {
            assert_eq!(parse(line), None, "{line}");
        }
    }

    #[test]
    fn non_github_urls_are_kept_whole() {
        let line = format!(r#"source = "git+https://gitlab.com/o/r.git?rev=x#{SHA}""#);
        assert_eq!(
            parse(&line),
            Some(("https://gitlab.com/o/r".to_owned(), SHA.to_owned()))
        );
    }

    fn env() -> GitEnv {
        let cfg = Config::from_lookup(
            &Options::default(),
            &Default::default(),
            Path::new("/home/u"),
            |_| None,
        );
        GitEnv::with_inherited_count(&cfg, "tok", 0)
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("craft-builder-deps-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn fetch_command_is_locked_and_carries_the_token() {
        let cmd = fetch_command(Path::new("."), &env());
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["fetch", "--locked"]);
        let token = cmd.get_envs().find(|(k, _)| *k == "CRAFT_BUILDER_GH_TOKEN");
        assert_eq!(token.and_then(|(_, v)| v), Some("tok".as_ref()));
    }

    /// A git repo at `dir` that tracks `Cargo.lock` with `lock` as its content.
    fn repo_with_lock(dir: &Path, lock: &str) {
        let repo = git2::Repository::init(dir).unwrap();
        std::fs::write(dir.join("Cargo.lock"), lock).unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("Cargo.lock")).unwrap();
        index.write().unwrap();
    }

    #[test]
    fn missing_or_untracked_lock_is_an_error() {
        let dir = temp_dir("lock");
        git2::Repository::init(&dir).unwrap();
        for _ in 0..2 {
            let err = prepare_git_deps(&Sources::default(), &dir, &env(), &mut Log::buffered())
                .unwrap_err()
                .to_string();
            assert!(err.contains("no Cargo.lock tracked by git"), "{err}");
            std::fs::write(dir.join("Cargo.lock"), "").unwrap();
        }
    }

    #[test]
    fn unredirected_sources_are_an_error() {
        let dir = temp_dir("unredirected");
        let github = format!(r#"source = "git+https://github.com/o/r#{SHA}""#);
        let gitlab = format!(r#"source = "git+https://gitlab.com/o/x#{SHA}""#);
        repo_with_lock(&dir, &format!("{github}\n{github}\n{gitlab}\n"));
        let err = prepare_git_deps(&Sources::default(), &dir, &env(), &mut Log::buffered())
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "git dependencies would come from upstream: o/r, https://gitlab.com/o/x; add each one's fork to `libraries` in the config."
        );
    }

    #[test]
    fn fork_source_is_fine() {
        let dir = temp_dir("fork");
        repo_with_lock(
            &dir,
            &format!(r#"source = "git+https://github.com/o/r#{SHA}""#),
        );
        let mut sources = Sources::default();
        sources.fork.insert("o/r".into(), "me/r".into());
        let mut log = Log::buffered();
        prepare_git_deps(&sources, &dir, &env(), &mut log).unwrap();
        assert_eq!(log.into_buffer(), "");
    }
}
