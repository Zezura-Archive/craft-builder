//! Cargo git dependencies redirected to local clones or forks.

use super::{create_private_dir, read_regular_file, root_lock_args};
use crate::git;
use crate::gitenv::GitEnv;
use crate::repo::RepoItem;
use crate::report::{CARGO_TIMEOUT, Log};
use anyhow::{Context, Result, ensure};
use regex::Regex;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

const MAX_LOCK_SIZE: u64 = 16 << 20;

/// The only git-based registry index allowed in a lock.
const CRATES_IO: &str = "registry+https://github.com/rust-lang/crates.io-index";

/// Where git dependencies come from; lives across all repos of a run.
#[derive(Debug, Default)]
pub struct Sources {
    /// Upstream `owner/name` to the clone in `dest_dir`.
    pub local: HashMap<String, PathBuf>,
    /// Upstream `owner/name` to our fork, for forks without a clone.
    pub fork: HashMap<String, String>,
}

/// Where each configured app and library's upstream now comes from.
pub fn find_sources(items: &[RepoItem], dest_dir: &Path, log: &mut Log) -> Sources {
    let mut sources = Sources::default();
    for item in items {
        let upstream = item.upstream();
        let clone = item.dest(dest_dir);
        if is_trusted_clone(item, &clone, log) {
            log.out(format!(
                "Fetching git dependencies on {upstream} from {}.",
                clone.display()
            ));
            sources.local.insert(upstream.to_owned(), clone);
        } else if item.is_fork {
            log.out(format!(
                "Fetching git dependencies on {upstream} from {}.",
                item.repo
            ));
            sources.fork.insert(upstream.to_owned(), item.repo.clone());
        }
    }
    sources
}

/// A clone is a source only if its origin is the configured repo; `--only` skips the clone phase's check for unselected items.
fn is_trusted_clone(item: &RepoItem, clone: &Path, log: &mut Log) -> bool {
    if !clone.join(".git").is_dir() {
        return false;
    }
    match git::ensure_origin(clone, &item.repo) {
        Ok(()) => true,
        Err(err) => {
            log.err(format!(
                "WARNING: not using {} for git dependencies: {err:#}",
                clone.display()
            ));
            false
        }
    }
}

/// Ensures the commits pinned in `dir/Cargo.lock` exist in their redirected clones, fetching missing ones,
/// and adds the redirects to `env`. Errors if there is no tracked `Cargo.lock` or a git dependency would come
/// from upstream. Returns whether some git dependency comes from a fork on GitHub, which is what makes
/// [`fetch_dependencies`] need the token.
pub fn prepare_git_deps(
    sources: &Sources,
    dir: &Path,
    env: &mut GitEnv,
    log: &mut Log,
) -> Result<bool> {
    let lock = dir.join("Cargo.lock");
    ensure!(
        lock.is_file() && git::is_tracked(dir, "Cargo.lock")?,
        "{} has no Cargo.lock tracked by git; commit one so builds use the pinned dependencies.",
        dir.display()
    );
    let text = read_regular_file(&lock, MAX_LOCK_SIZE)?;

    let mut seen = HashSet::new();
    let mut from_forks = false;
    let mut unredirected: Vec<String> = Vec::new();
    let mut missing: Vec<(PathBuf, Vec<String>)> = Vec::new();
    for (upstream, sha) in git_sources(&text)? {
        if !seen.insert((upstream.clone(), sha.clone())) {
            continue;
        }
        if let Some((name, clone)) = find_repo(&sources.local, &upstream) {
            let target = format!("file://{}", clone.display());
            redirect(env, &target, [&upstream, name]);
            if git::has_commit(clone, &sha) {
                continue;
            }
            match missing.iter_mut().find(|(d, _)| d == clone) {
                Some((_, shas)) => shas.push(sha),
                None => missing.push((clone.clone(), vec![sha])),
            }
        } else if let Some((name, fork)) = find_repo(&sources.fork, &upstream) {
            let target = format!("https://github.com/{fork}");
            redirect(env, &target, [&upstream, name]);
            env.allow_token_for(fork);
            from_forks = true;
        } else if !unredirected.contains(&upstream) {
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
        for sha in &shas {
            git::fetch_ref(&clone, sha, env.token())?;
        }
    }
    Ok(from_forks)
}

/// GitHub ignores case in `owner/name`, so this does too.
fn find_repo<'a, T>(repos: &'a HashMap<String, T>, name: &str) -> Option<(&'a str, &'a T)> {
    repos
        .iter()
        .find(|(repo, _)| repo.eq_ignore_ascii_case(name))
        .map(|(repo, value)| (repo.as_str(), value))
}

/// Makes git read `target` for the GitHub repo spelled either way: the lock's and the configured one, since
/// cargo passes git the manifest's. `insteadOf` matches prefixes, so `o/r` also catches `o/r-x`; every locked
/// repo is redirected or refused, and its own longer rewrite wins.
fn redirect(env: &mut GitEnv, target: &str, spellings: [&str; 2]) {
    for repo in HashSet::from(spellings) {
        for suffix in [".git", ""] {
            env.push_config(
                format!("url.{target}.insteadOf"),
                format!("https://github.com/{repo}{suffix}"),
            );
        }
    }
}

/// Downloads every crate `dir/Cargo.lock` pins, so the builds can run `--offline` without credentials.
/// `cargo fetch` runs no build scripts, but cargo and rustup take `.cargo/config.toml` and `rust-toolchain.toml`
/// from the current directory, and those can name programs to run.
///
/// Without a token it runs from `dir`, so the repo's own cargo config applies, with the same trust as the
/// build that runs its code from there. A fork redirect (`from_forks`) needs the token, so then it runs from
/// an empty directory under `cache_root`, not `dir` and not a world-writable one, and ignores that config.
pub fn fetch_dependencies(
    dir: &Path,
    cache_root: &Path,
    env: &GitEnv,
    from_forks: bool,
    log: &mut Log,
) -> Result<()> {
    let neutral = from_forks
        .then(|| create_neutral_dir(cache_root))
        .transpose()?;
    let mut cmd = fetch_command(dir, neutral.as_deref(), env);
    let result = log.run_with_timeout(&mut cmd, CARGO_TIMEOUT);
    if let Some(neutral) = &neutral {
        let _ = std::fs::remove_dir_all(neutral);
    }
    let status = result.context("failed to run cargo fetch")?;
    ensure!(status.success(), "cargo fetch failed ({status})");
    Ok(())
}

fn create_neutral_dir(cache_root: &Path) -> Result<PathBuf> {
    create_private_dir(cache_root, &format!("fetch-{}", std::process::id()))
}

/// With `neutral`, runs there with the token; otherwise runs in `dir` without it.
fn fetch_command(dir: &Path, neutral: Option<&Path>, env: &GitEnv) -> Command {
    let mut cmd = Command::new("cargo");
    cmd.args(["fetch", "--locked"])
        .args(root_lock_args(dir))
        .arg("--manifest-path")
        .arg(dir.join("Cargo.toml"));
    match neutral {
        Some(cwd) => {
            cmd.current_dir(cwd);
            env.apply(&mut cmd);
        }
        None => {
            cmd.current_dir(dir);
            env.apply_without_token(&mut cmd);
        }
    }
    // cargo runs rustc through a wrapper, and an sccache server it starts would keep this environment.
    cmd.env("RUSTC_WRAPPER", "")
        .env("RUSTC_WORKSPACE_WRAPPER", "");
    cmd
}

#[derive(Deserialize)]
struct Lockfile {
    #[serde(default)]
    package: Vec<LockedPackage>,
    #[serde(default)]
    patch: Patches,
}

/// Unused patches, which cargo fetches all the same.
#[derive(Default, Deserialize)]
struct Patches {
    #[serde(default)]
    unused: Vec<LockedPackage>,
}

#[derive(Deserialize)]
struct LockedPackage {
    source: Option<String>,
}

/// `(upstream, sha)` of every git source in a `Cargo.lock`. The lock is parsed as TOML, as cargo does,
/// so no spelling of a source can hide it. Errors on a git-based registry other than crates.io.
fn git_sources(lock: &str) -> Result<Vec<(String, String)>> {
    let lock: Lockfile = toml::from_str(lock).context("failed to parse Cargo.lock")?;
    let mut sources = Vec::new();
    let packages = lock.package.iter().chain(&lock.patch.unused);
    for source in packages.filter_map(|p| p.source.as_deref()) {
        if let Some(git) = source.strip_prefix("git+") {
            sources.push(parse_git_source(git)?);
        } else {
            ensure!(
                !source.starts_with("registry+") || source == CRATES_IO,
                "Cargo.lock uses the git registry {source}; only crates.io is supported."
            );
        }
    }
    Ok(sources)
}

/// A GitHub URL gives `owner/name`; any other URL is returned whole.
fn parse_git_source(source: &str) -> Result<(String, String)> {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^([^?#]+)(\?[^#]*)?#([0-9a-f]{40})$").unwrap());
    static GITHUB: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?i:https://github\.com)/([^/]+/.+)$").unwrap());
    let caps = RE
        .captures(source)
        .with_context(|| format!("Cargo.lock has an unrecognised git source: git+{source}"))?;
    let url = caps[1].strip_suffix(".git").unwrap_or(&caps[1]);
    let upstream = GITHUB
        .captures(url)
        .map_or(url, |c| c.get(1).unwrap().as_str());
    Ok((upstream.to_owned(), caps[3].to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Options;
    use crate::config::Config;
    use crate::testing;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn lock_of(source_lines: &[&str]) -> String {
        let package = "\n[[package]]\nname = \"x\"\nversion = \"1.0.0\"\n";
        let packages: String = source_lines
            .iter()
            .map(|l| format!("{package}{l}\n"))
            .collect();
        format!("version = 4\n{packages}")
    }

    fn lock(source_line: &str) -> String {
        lock_of(&[source_line])
    }

    fn parse(source_line: &str) -> Result<Vec<(String, String)>> {
        git_sources(&lock(source_line))
    }

    #[test]
    fn parses_source_lines_and_strips_dot_git() {
        let want = vec![("o/r".to_owned(), SHA.to_owned())];
        for url in ["o/r", "o/r.git", "o/r?branch=main"] {
            let line = format!(r#"source = "git+https://github.com/{url}#{SHA}""#);
            assert_eq!(parse(&line).unwrap(), want, "{url}");
        }
    }

    #[test]
    fn toml_spellings_of_a_source_are_found() {
        let want = vec![("o/r".to_owned(), SHA.to_owned())];
        let url = format!("git+https://github.com/o/r#{SHA}");
        for line in [
            format!("source = '{url}'"),
            format!("source   =   \"{url}\"   # pinned"),
            format!("source = \"git+https://github.com/o/\\u0072#{SHA}\""),
            format!("\"source\" = \"{url}\""),
        ] {
            assert_eq!(parse(&line).unwrap(), want, "{line}");
        }
    }

    #[test]
    fn ignores_other_sources() {
        let registry = r#"source = "registry+https://github.com/rust-lang/crates.io-index""#;
        assert_eq!(parse(registry).unwrap(), []);
        assert_eq!(git_sources("version = 4\n").unwrap(), []);
    }

    #[test]
    fn malformed_lock_or_git_source_is_an_error() {
        assert!(git_sources("[[package").is_err());
        for line in [
            r#"source = "git+https://github.com/o/r#0123""#,
            r#"source = "git+https://github.com/o/r""#,
        ] {
            let err = parse(line).unwrap_err().to_string();
            assert!(err.contains("unrecognised git source"), "{err}");
        }
    }

    #[test]
    fn git_registries_other_than_crates_io_are_refused() {
        let err = parse(r#"source = "registry+https://example.com/index""#)
            .unwrap_err()
            .to_string();
        assert!(err.contains("only crates.io is supported"), "{err}");
    }

    #[test]
    fn unused_patches_count_as_sources() {
        let lock = format!(
            "version = 4\n[[patch.unused]]\nname = \"x\"\nsource = \"git+https://github.com/o/r#{SHA}\"\n"
        );
        assert_eq!(
            git_sources(&lock).unwrap(),
            [("o/r".to_owned(), SHA.to_owned())]
        );
    }

    /// Both spellings of a repo's name and host are redirected, and a repo whose name starts with another's
    /// goes to its own fork.
    #[test]
    fn redirects_ignore_case_and_keep_prefix_sharing_repos_apart() {
        let dir = temp_dir("spelling");
        let source = |repo: &str| format!(r#"source = "git+https://GitHub.com/{repo}#{SHA}""#);
        let locked = [source("Up/Egui"), source("Up/Egui-Extras")];
        repo_with_lock(&dir, &lock_of(&[&locked[0], &locked[1]]));
        let mut sources = Sources::default();
        sources.fork.insert("up/egui".into(), "me/egui".into());
        sources
            .fork
            .insert("up/egui-extras".into(), "me/extras".into());
        let mut env = env();
        assert!(prepare_git_deps(&sources, &dir, &mut env, &mut Log::buffered()).unwrap());
        let rewritten = |url: &str| {
            let mut cmd = Command::new("git");
            env.apply_without_token(&mut cmd);
            cmd.args(["ls-remote", "--get-url", url])
                .envs([
                    ("GIT_CONFIG_GLOBAL", "/dev/null"),
                    ("GIT_CONFIG_NOSYSTEM", "1"),
                ])
                .current_dir("/");
            let out = cmd.output().unwrap().stdout;
            String::from_utf8(out).unwrap().trim().to_owned()
        };
        for (name, fork) in [("Egui", "me/egui"), ("Egui-Extras", "me/extras")] {
            for spelling in [format!("Up/{name}"), format!("up/{}", name.to_lowercase())] {
                for suffix in ["", ".git"] {
                    let url = format!("https://github.com/{spelling}{suffix}");
                    assert_eq!(
                        rewritten(&url),
                        format!("https://github.com/{fork}"),
                        "{url}"
                    );
                }
            }
        }
    }

    #[test]
    fn non_github_urls_are_kept_whole() {
        let line = format!(r#"source = "git+https://gitlab.com/o/r.git?rev=x#{SHA}""#);
        assert_eq!(
            parse(&line).unwrap(),
            [("https://gitlab.com/o/r".to_owned(), SHA.to_owned())]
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

    fn token_of(cmd: &Command) -> Option<&std::ffi::OsStr> {
        let token = cmd.get_envs().find(|(k, _)| *k == "CRAFT_BUILDER_GH_TOKEN");
        token.and_then(|(_, v)| v)
    }

    #[test]
    fn fetch_without_the_token_runs_in_the_repo() {
        let clone = Path::new("/clone");
        let cmd = fetch_command(clone, None, &env());
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            [
                "fetch",
                "--locked",
                "--config",
                "resolver.lockfile-path=\"/clone/Cargo.lock\"",
                "--manifest-path",
                "/clone/Cargo.toml"
            ]
        );
        assert_eq!(cmd.get_current_dir(), Some(clone));
        crate::gitenv::assert_no_token(&cmd);
    }

    #[test]
    fn fetch_with_the_token_runs_in_a_neutral_directory() {
        let (clone, neutral) = (Path::new("/clone"), Path::new("/neutral"));
        let cmd = fetch_command(clone, Some(neutral), &env());
        assert_eq!(cmd.get_current_dir(), Some(neutral));
        assert_eq!(
            cmd.get_args().last(),
            Some("/clone/Cargo.toml".as_ref()),
            "still fetches the repo's lock"
        );
        assert_eq!(token_of(&cmd), Some("tok".as_ref()));
    }

    #[test]
    fn cargo_fetch_runs_no_rustc_wrapper() {
        for neutral in [None, Some(Path::new("/neutral"))] {
            let cmd = fetch_command(Path::new("/clone"), neutral, &env());
            for var in ["RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER"] {
                let value = cmd.get_envs().find(|(k, _)| *k == var);
                assert_eq!(value.and_then(|(_, v)| v), Some("".as_ref()), "{var}");
            }
        }
    }

    #[test]
    fn neutral_fetch_directory_is_private_empty_and_removed() {
        let dir = temp_dir("fetch");
        let root = temp_dir("fetch-root").join("cache");
        // No Cargo.toml: cargo fails, which is fine; only the directory is checked.
        let _ = fetch_dependencies(&dir, &root, &env(), true, &mut Log::buffered());
        let left: Vec<_> = root.read_dir().unwrap().collect();
        assert!(left.is_empty(), "{left:?}");

        let neutral = create_neutral_dir(&root).unwrap();
        assert_eq!(neutral.read_dir().unwrap().count(), 0);
        assert!(!neutral.starts_with(&dir));
        assert!(create_neutral_dir(&root).is_err(), "created fail-if-exists");
    }

    #[test]
    fn token_less_fetch_creates_no_directory() {
        let dir = temp_dir("fetch-plain");
        let root = temp_dir("fetch-plain-root").join("cache");
        let _ = fetch_dependencies(&dir, &root, &env(), false, &mut Log::buffered());
        assert!(!root.exists());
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
            let err = prepare_git_deps(&Sources::default(), &dir, &mut env(), &mut Log::buffered())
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
        repo_with_lock(&dir, &lock_of(&[&github, &github, &gitlab]));
        let err = prepare_git_deps(&Sources::default(), &dir, &mut env(), &mut Log::buffered())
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
            &lock(&format!(r#"source = "git+https://github.com/o/r#{SHA}""#)),
        );
        let mut sources = Sources::default();
        sources.fork.insert("o/r".into(), "me/r".into());
        let mut log = Log::buffered();
        assert!(prepare_git_deps(&sources, &dir, &mut env(), &mut log).unwrap());
        assert_eq!(log.into_buffer(), "");
    }

    #[test]
    fn registry_only_lock_needs_no_token() {
        let dir = temp_dir("registry");
        repo_with_lock(&dir, &lock(&format!(r#"source = "{CRATES_IO}""#)));
        let mut sources = Sources::default();
        sources.fork.insert("o/r".into(), "me/r".into());
        let log = &mut Log::buffered();
        assert!(!prepare_git_deps(&sources, &dir, &mut env(), log).unwrap());
    }

    #[test]
    fn single_quoted_upstream_source_is_still_an_error() {
        let dir = temp_dir("quoted");
        repo_with_lock(
            &dir,
            &lock(&format!("source =  'git+https://github.com/o/r#{SHA}' # c")),
        );
        let err = prepare_git_deps(&Sources::default(), &dir, &mut env(), &mut Log::buffered())
            .unwrap_err()
            .to_string();
        assert!(err.contains("would come from upstream: o/r"), "{err}");
    }

    fn item(repo: &str) -> RepoItem {
        RepoItem {
            repo: repo.into(),
            is_fork: false,
            archived: false,
            permission: "WRITE".into(),
            branch: "main".into(),
            parent: String::new(),
            kind: crate::repo::RepoKind::Library,
        }
    }

    #[test]
    fn clone_with_a_foreign_origin_is_not_a_source() {
        let dest = temp_dir("origin");
        for (name, origin) in [
            ("good", "https://github.com/me/good"),
            ("bad", "https://example.com/x/bad"),
        ] {
            let repo = git2::Repository::init(dest.join(name)).unwrap();
            repo.remote("origin", origin).unwrap();
        }
        let items = [item("me/good"), item("me/bad")];
        let mut log = Log::buffered();
        let sources = find_sources(&items, &dest, &mut log);
        assert_eq!(sources.local.keys().collect::<Vec<_>>(), ["me/good"]);
        let log = log.into_buffer();
        assert!(
            log.contains("WARNING: not using") && log.contains("bad"),
            "{log}"
        );
    }

    #[test]
    fn fork_without_a_clone_is_fetched_from_github() {
        let root = testing::TempDir::new();
        let fork = testing::fork("dep");
        let sources = find_sources(&[fork], &root, &mut Log::buffered());
        assert!(sources.local.is_empty());
        assert_eq!(sources.fork["Up/dep"], "O/dep");
    }

    #[test]
    fn pinned_commit_missing_from_the_clone_is_fetched() {
        let root = testing::TempDir::new();
        let (origin, clone) = (root.join("origin"), root.join("clone"));
        testing::init(&origin);
        testing::commit(&origin, "a", "one");
        testing::clone(&origin, &clone);
        let sha = testing::commit(&origin, "a", "two");
        assert!(!git::has_commit(&clone, &sha));
        let mut sources = Sources::default();
        sources.local.insert("Up/dep".into(), clone.clone());
        let prepare = |name: &str, sha: &str| {
            let dir = root.join(name);
            testing::init(&dir);
            let source = format!(r#"source = "git+https://github.com/Up/dep?rev={sha}#{sha}""#);
            testing::commit(&dir, "Cargo.lock", &lock(&source));
            // A git child given this would fetch from the clone itself, which lacks the commit.
            let mut env = env();
            env.push_config(
                format!("url.file://{}.insteadOf", clone.display()),
                origin.to_string_lossy(),
            );
            prepare_git_deps(&sources, &dir, &mut env, &mut Log::buffered())
        };
        prepare("app", &sha).unwrap();
        assert!(git::has_commit(&clone, &sha));
        assert!(prepare("broken", &"0".repeat(40)).is_err());
    }
}
