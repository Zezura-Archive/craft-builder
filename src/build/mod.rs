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
use anyhow::{Context, Result, anyhow, ensure};
use deps::Sources;
use kind::BuildKind;
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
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

/// Opens a file that a repo or a build controls, refusing a symlink or a special file. The open handle is
/// checked and then the only thing read, so nothing can be swapped in. `O_NONBLOCK` keeps a FIFO from blocking.
pub(crate) fn open_regular_file(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("{} is unreadable or a symlink", path.display()))?;
    ensure!(
        file.metadata()?.is_file(),
        "{} is not a regular file.",
        path.display()
    );
    Ok(file)
}

/// The text of [`open_regular_file`], refusing more than `limit` bytes.
pub(crate) fn read_regular_file(path: &Path, limit: u64) -> Result<String> {
    let mut data = Vec::new();
    open_regular_file(path)?
        .take(limit + 1)
        .read_to_end(&mut data)
        .with_context(|| format!("failed to read {}", path.display()))?;
    ensure!(
        data.len() as u64 <= limit,
        "{} is larger than {limit} bytes.",
        path.display()
    );
    String::from_utf8(data).with_context(|| format!("{} is not UTF-8", path.display()))
}

#[derive(Debug, Default)]
pub struct BuildOutcome {
    /// Failure entries to record, e.g. `owner/name (build: linux-x86_64)`.
    pub failures: Vec<String>,
    /// Fully built binary repo, to be released in phase 4.
    pub releasable: bool,
}

/// Cargo options that keep the lock at the root of `dir`: a repo's cargo config can move it, and then the
/// checks here would read the wrong one. Not an environment variable, which a cargo started by a build
/// script would inherit and use for its own lock.
fn root_lock_args(dir: &Path) -> [String; 2] {
    let lock = toml::Value::from(&*dir.join("Cargo.lock").to_string_lossy());
    ["--config".into(), format!("resolver.lockfile-path={lock}")]
}

/// Builds one synced repo, its git dependencies coming from `sources`.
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

    let from_forks = match deps::prepare_git_deps(sources, &dir, &mut env, log) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{self, TempDir};
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    /// Stands in for the cross compilers and passes everything else to the real cargo.
    /// Fails for the subcommand in `STUB_FAIL`.
    const STUB_CARGO: &str = r#"#!/bin/sh
case "$1" in
zigbuild) out=x86_64-unknown-linux-gnu/release/app ;;
xwin) out=x86_64-pc-windows-msvc/release/app.exe ;;
*) exec "$REAL_CARGO" "$@" ;;
esac
[ "$1" != "$STUB_FAIL" ] || exit 1
[ -z "$CARGO_RESOLVER_LOCKFILE_PATH" ] || exit 1
case "$*" in *"resolver.lockfile-path=\"$PWD/Cargo.lock\""*) ;; *) exit 1 ;; esac
mkdir -p "$CARGO_TARGET_DIR/${out%/*}"
printf '%s fonts=%s' "$1" "$CRAFT_FONTS_REQUIRED" >"$CARGO_TARGET_DIR/$out"
"#;

    /// The app crate `O/app`, cloned but without an origin.
    struct Fixture {
        root: TempDir,
        cfg: Config,
        env: GitEnv,
        dir: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = TempDir::new();
            let mut cfg = testing::config(&root);
            cfg.rustc_wrapper.clear();
            let dir = cfg.dest_dir.join("app");
            testing::init(&dir);
            testing::commit_app(&dir, "app");
            let env = testing::git_env(&cfg);
            Self {
                root,
                cfg,
                env,
                dir,
            }
        }

        fn stub_cargo(&mut self, fail: &str) {
            let bin = self.root.join("bin");
            std::fs::create_dir(&bin).unwrap();
            // Written by a child: a write handle inherited by another test's fork would fail the exec.
            let status = Command::new("sh")
                .args(["-c", r#"printf %s "$2" >"$1" && chmod +x "$1""#, "sh"])
                .arg(bin.join("cargo"))
                .arg(STUB_CARGO)
                .status()
                .unwrap();
            assert!(status.success());
            let path = std::env::var("PATH").unwrap();
            self.env.set("PATH", format!("{}:{path}", bin.display()));
            self.env.set("REAL_CARGO", env!("CARGO"));
            self.env.set("STUB_FAIL", fail);
        }

        fn build(&self) -> (BuildOutcome, String) {
            let mut log = Log::buffered();
            let (sources, item) = (Sources::default(), testing::fork("app"));
            let outcome = build_repo(&self.cfg, &self.env, &sources, &item, &mut log);
            (outcome, log.into_buffer())
        }

        fn assert_fails(&self, what: &str) {
            let (outcome, log) = self.build();
            let expected = [format!("O/app (build: {what})")];
            assert_eq!(outcome.failures, expected, "{log}");
            assert!(!outcome.releasable);
        }

        fn built(&self, asset: &str) -> Option<String> {
            std::fs::read_to_string(self.cfg.build_dir.join("app").join(asset)).ok()
        }
    }

    #[test]
    fn app_is_built_for_both_targets_and_releasable() {
        let mut app = Fixture::new();
        app.stub_cargo("");
        let (outcome, log) = app.build();
        assert!(outcome.failures.is_empty(), "{log}");
        assert!(outcome.releasable);
        let linux = app.built("app-linux-x86_64");
        assert_eq!(linux.as_deref(), Some("zigbuild fonts="));
        let windows = app.built("app-windows-x86_64.exe");
        assert_eq!(windows.as_deref(), Some("xwin fonts="));
    }

    #[test]
    fn one_failed_target_keeps_the_other_but_is_not_releasable() {
        let mut app = Fixture::new();
        app.stub_cargo("xwin");
        app.assert_fails("windows-x86_64");
        assert!(app.built("app-linux-x86_64").is_some());
        assert!(app.built("app-windows-x86_64.exe").is_none());
    }

    #[test]
    fn app_with_embedded_fonts_requires_them() {
        let mut app = Fixture::new();
        app.stub_cargo("");
        let workflow = ".github/workflows/release.yml";
        testing::commit(&app.dir, workflow, "craft-fonts-ref: main");
        app.assert_fails("craft-fonts main");

        let origin = app.root.join("fonts");
        testing::init(&origin);
        testing::commit(&origin, "font", "one");
        testing::clone(&origin, &app.cfg.dest_dir.join("craft-fonts"));
        let (outcome, log) = app.build();
        assert!(outcome.releasable, "{log}");
        let linux = app.built("app-linux-x86_64");
        assert_eq!(linux.as_deref(), Some("zigbuild fonts=1"));

        testing::commit(&app.dir, workflow, "craft-fonts-ref: a#b");
        app.assert_fails("craft-fonts ref");
    }

    #[test]
    fn cargo_config_cannot_move_the_lock() {
        let mut app = Fixture::new();
        app.stub_cargo("");
        let config = "[resolver]\nlockfile-path = \"other/Cargo.lock\"\n";
        testing::commit(&app.dir, ".cargo/config.toml", config);
        let (outcome, log) = app.build();
        assert!(outcome.releasable, "{log}");
        assert!(!app.dir.join("other").exists());
    }

    #[test]
    fn a_workspace_root_elsewhere_is_not_built() {
        let mut app = Fixture::new();
        app.stub_cargo("");
        let manifest = "[package]\nname = \"app\"\nversion = \"0.1.0\"\nworkspace = \"sub\"\n";
        testing::commit(&app.dir, "Cargo.toml", manifest);
        let root = "[workspace]\nmembers = [\"..\"]\n";
        testing::commit(&app.dir, "sub/Cargo.toml", root);
        app.assert_fails("cargo metadata");
    }

    #[test]
    fn repo_files_are_read_without_links_and_up_to_a_limit() {
        let root = TempDir::new();
        std::fs::create_dir_all(&*root).unwrap();
        let (file, link) = (root.join("file"), root.join("link"));
        std::fs::write(&file, "1234").unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert_eq!(read_regular_file(&file, 4).unwrap(), "1234");
        let err = read_regular_file(&file, 3).unwrap_err().to_string();
        assert!(err.contains("larger than 3 bytes"), "{err}");
        let err = read_regular_file(&link, 4).unwrap_err().to_string();
        assert!(err.contains("or a symlink"), "{err}");
        let err = read_regular_file(&root, 4).unwrap_err().to_string();
        assert!(err.contains("not a regular file"), "{err}");
    }

    #[test]
    fn clone_on_another_branch_is_not_built() {
        let app = Fixture::new();
        testing::git(&app.dir, &["checkout", "-q", "-b", "mine"]);
        app.assert_fails("working tree not on main");
    }

    #[test]
    fn broken_manifest_is_not_built() {
        let app = Fixture::new();
        std::fs::write(app.dir.join("Cargo.toml"), "nonsense").unwrap();
        app.assert_fails("cargo metadata");
    }

    #[test]
    fn untracked_lock_is_not_built() {
        let app = Fixture::new();
        testing::git(&app.dir, &["rm", "-q", "--cached", "Cargo.lock"]);
        app.assert_fails("git dependencies");
    }

    #[test]
    fn repo_without_a_manifest_is_no_failure() {
        let app = Fixture::new();
        std::fs::remove_file(app.dir.join("Cargo.toml")).unwrap();
        let (outcome, log) = app.build();
        assert!(outcome.failures.is_empty() && !outcome.releasable, "{log}");
        assert!(log.contains("sync only"), "{log}");
    }

    #[test]
    fn private_dir_is_private_and_never_reused() {
        let root = TempDir::new();
        let parent = root.join("new");
        let dir = create_private_dir(&parent, "d").unwrap();
        let mode = dir.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        let err = create_private_dir(&parent, "d").unwrap_err();
        assert!(err.to_string().contains("remove it if it is stale"));
    }
}
