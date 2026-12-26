//! The craft-fonts checkout some repos embed.

use crate::clean;
use crate::config::Config;
use crate::git;
use crate::gitenv::GitEnv;
use crate::report::Log;
use anyhow::{Context, Result, bail, ensure};
use regex::Regex;
use std::path::Path;
use std::process::Command;
use std::sync::LazyLock;

const CRAFT_FONTS_REPO: &str = "storytold/craft-fonts";

/// Written into a cache dir this tool creates, so only such a dir is ever deleted.
const CACHE_MARKER: &str = ".craft-builder-cache";

/// The craft-fonts ref `dir` releases with, from `.github/workflows/release.yml`; `None` if there is none.
pub fn craft_fonts_ref(dir: &Path) -> Result<Option<String>> {
    let workflow = dir.join(".github/workflows/release.yml");
    if !workflow.exists() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&workflow)
        .with_context(|| format!("failed to read {}", workflow.display()))?;
    resolve_ref(&text, &workflow)
}

/// Finds and cleans the craft-fonts ref in workflow `text`; `workflow` is only for error messages.
fn resolve_ref(text: &str, workflow: &Path) -> Result<Option<String>> {
    const VALUE: &str = r"\s*(.*\S)";
    static INPUT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(&format!(r"^\s*craft-fonts-ref:{VALUE}")).unwrap());
    static REPO: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"repository:\s*storytold/craft-fonts(?:[\s#]|$)").unwrap());
    static REF: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(&format!(r"^\s*ref:{VALUE}")).unwrap());
    static STEP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*-\s").unwrap());
    static ENV_REF: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\$\{\{\s*env\.([A-Za-z_][A-Za-z0-9_]*)\s*\}\}$").unwrap());

    let lines: Vec<&str> = text.lines().collect();
    let mut found = None;
    let mut in_fonts_step = false;
    for line in &lines {
        if let Some(c) = INPUT.captures(line) {
            found = Some(c[1].to_owned());
            break;
        }
        if STEP.is_match(line) {
            in_fonts_step = false;
        }
        if REPO.is_match(line) {
            in_fonts_step = true;
        } else if in_fonts_step && let Some(c) = REF.captures(line) {
            found = Some(c[1].to_owned());
            break;
        }
    }
    let Some(raw) = found else { return Ok(None) };

    let mut git_ref = clean_ref(&raw).to_owned();
    if let Some(c) = ENV_REF.captures(&git_ref) {
        let var = &c[1];
        let var_re = Regex::new(&format!(r#"^\s*{var}:\s*["']?([^\s"'#]+)"#)).unwrap();
        let resolved = lines
            .iter()
            .find_map(|line| var_re.captures(line).map(|c| c[1].to_owned()));
        let Some(resolved) = resolved else {
            bail!(
                "{} uses craft-fonts ref {git_ref}, but defines no {var}.",
                workflow.display()
            );
        };
        git_ref = resolved;
    }

    static SAFE_REF: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[0-9A-Za-z][0-9A-Za-z._/-]{0,199}$").unwrap());
    if !SAFE_REF.is_match(&git_ref) {
        bail!(
            "can't resolve craft-fonts ref '{git_ref}' in {}.",
            workflow.display()
        );
    }
    Ok(Some(git_ref))
}

fn clean_ref(raw: &str) -> &str {
    let mut r = raw;
    if let Some(i) = first_comment(r) {
        r = &r[..i];
    }
    for quote in ['"', '\''] {
        r = r.strip_prefix(quote).unwrap_or(r);
        r = r.strip_suffix(quote).unwrap_or(r);
    }
    r
}

fn first_comment(s: &str) -> Option<usize> {
    s.char_indices()
        .find(|&(i, c)| c.is_whitespace() && s[i + c.len_utf8()..].starts_with('#'))
        .map(|(i, _)| i)
}

/// Points `cfg.craft_fonts_cache` at `git_ref` of storytold/craft-fonts. Errors unless `dest_dir/craft-fonts` is a synced fork clone, so nothing comes from upstream.
/// The caller sets `CRAFT_FONTS_DIR` and `CRAFT_FONTS_REQUIRED`.
pub fn prepare_craft_fonts(cfg: &Config, env: &GitEnv, git_ref: &str, log: &mut Log) -> Result<()> {
    let dir = &cfg.craft_fonts_cache;
    let synced = cfg.dest_dir.join("craft-fonts");

    ensure!(
        synced.join(".git").is_dir(),
        "craft-fonts would come from upstream {CRAFT_FONTS_REPO}; add its fork to `libraries` in the config."
    );
    ensure!(
        dir.canonicalize().ok() != synced.canonicalize().ok(),
        "CRAFT_FONTS_CACHE is the synced craft-fonts clone {}, which the checkout would overwrite; set it to another directory.",
        synced.display()
    );
    let want_git =
        git::git_common_dir(&synced).context("failed to find the git dir of craft-fonts")?;
    let have_git = dir
        .join(".git")
        .exists()
        .then(|| git::git_common_dir(dir))
        .flatten();

    if have_git != Some(want_git) {
        recreate(cfg, dir, &synced, env, log)?;
    }

    let mut git_ref = git_ref.to_owned();
    let is_local_sha = git_ref.len() == 40
        && git_ref
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && git::has_commit(dir, &git_ref);
    if !is_local_sha {
        run_git(
            dir,
            &["fetch", "--quiet", "--", "origin", &git_ref],
            env,
            log,
        )?;
        git_ref = git_output(dir, &["rev-parse", "FETCH_HEAD"], env)?;
    }

    run_git(
        dir,
        &[
            "-c",
            "advice.detachedHead=false",
            "checkout",
            "--quiet",
            "--force",
            "--detach",
            &git_ref,
        ],
        env,
        log,
    )?;
    log.out(format!("Using {CRAFT_FONTS_REPO}@{git_ref}"));
    Ok(())
}

fn recreate(cfg: &Config, dir: &Path, synced: &Path, env: &GitEnv, log: &mut Log) -> Result<()> {
    let keep = [&*cfg.dest_dir, &cfg.build_dir, &cfg.cargo_target_dir];
    let cwd = std::env::current_dir().context("can't determine the current directory")?;
    ensure!(
        !clean::is_protected(dir, &cfg.home, &cwd, &keep),
        "refusing to remove craft-fonts cache at {}.",
        dir.display()
    );
    if dir.symlink_metadata().is_ok() {
        ensure_removable(dir, synced)?;
        std::fs::remove_dir_all(dir)?;
    }
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    log.out(format!(
        "Adding a worktree of {} at {}...",
        synced.display(),
        dir.display()
    ));
    run_git(synced, &["worktree", "prune"], env, log)?;
    run_git(
        synced,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            &dir.to_string_lossy(),
        ],
        env,
        log,
    )?;
    std::fs::write(dir.join(CACHE_MARKER), "")
        .with_context(|| format!("failed to mark {} as a craft-builder cache", dir.display()))
}

/// Only an empty dir, one carrying [`CACHE_MARKER`], or a worktree of `synced` (as older versions made, without a marker) may be deleted.
fn ensure_removable(dir: &Path, synced: &Path) -> Result<()> {
    let is_empty = dir
        .read_dir()
        .is_ok_and(|mut entries| entries.next().is_none());
    ensure!(
        is_empty || dir.join(CACHE_MARKER).is_file() || is_worktree_of(dir, synced),
        "{} already exists and craft-builder did not create it; remove it and run again.",
        dir.display()
    );
    Ok(())
}

/// Whether `dir/.git` is a file pointing into `synced`'s `.git/worktrees/`.
fn is_worktree_of(dir: &Path, synced: &Path) -> bool {
    let Some(worktrees) = git::git_common_dir(synced).map(|git_dir| git_dir.join("worktrees"))
    else {
        return false;
    };
    let Ok(link) = std::fs::read_to_string(dir.join(".git")) else {
        return false;
    };
    link.strip_prefix("gitdir:").is_some_and(|target| {
        let target = Path::new(target.trim());
        target
            .canonicalize()
            .unwrap_or_else(|_| target.to_owned())
            .starts_with(worktrees)
    })
}

fn run_git(dir: &Path, args: &[&str], env: &GitEnv, log: &mut Log) -> Result<()> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir).args(args);
    run(cmd, env, log)
}

fn run(mut cmd: Command, env: &GitEnv, log: &mut Log) -> Result<()> {
    env.apply(&mut cmd);
    let status = log.run(&mut cmd).context("failed to run git")?;
    ensure!(status.success(), "git failed ({status})");
    Ok(())
}

fn git_output(dir: &Path, args: &[&str], env: &GitEnv) -> Result<String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir).args(args);
    env.apply(&mut cmd);
    let out = cmd.output().context("failed to run git")?;
    ensure!(
        out.status.success(),
        "git {} failed ({})",
        args[0],
        out.status
    );
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{self, TempDir};
    use std::path::PathBuf;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn resolve(text: &str) -> Result<Option<String>> {
        resolve_ref(text, &PathBuf::from("wf.yml"))
    }

    fn ok(text: &str) -> Option<String> {
        resolve(text).unwrap()
    }

    #[test]
    fn input_form() {
        assert_eq!(ok("  craft-fonts-ref: abc  \n"), Some("abc".into()));
        assert_eq!(ok("craft-fonts-ref:\nx: y"), None);
    }

    #[test]
    fn ref_inside_craft_fonts_step() {
        let wf = format!(
            "steps:\n  - uses: actions/checkout@v4\n    with:\n      ref: other\n  - uses: actions/checkout@v4\n    with:\n      repository: storytold/craft-fonts\n      ref: {SHA}\n"
        );
        assert_eq!(ok(&wf), Some(SHA.into()));
    }

    #[test]
    fn ref_before_repository_is_not_found() {
        let wf =
            "  - uses: x\n    with:\n      ref: abc\n      repository: storytold/craft-fonts\n";
        assert_eq!(ok(wf), None);
    }

    #[test]
    fn repository_on_the_step_line() {
        let wf = "  - repository: storytold/craft-fonts # fonts\n    ref: abc\n";
        assert_eq!(ok(wf), Some("abc".into()));
        assert_eq!(
            ok("  - repository: storytold/craft-fonts-x\n    ref: abc\n"),
            None
        );
    }

    #[test]
    fn next_step_ends_the_fonts_step() {
        let wf = "  - repository: storytold/craft-fonts\n  - name: n\n    ref: abc\n";
        assert_eq!(ok(wf), None);
    }

    #[test]
    fn strips_comments_and_quotes() {
        assert_eq!(ok("craft-fonts-ref: abc # pinned"), Some("abc".into()));
        assert_eq!(ok("craft-fonts-ref: \"abc\""), Some("abc".into()));
        assert_eq!(ok("craft-fonts-ref: 'abc' # c"), Some("abc".into()));
        assert!(resolve("craft-fonts-ref: a#b").is_err());
        assert!(resolve("craft-fonts-ref: \"a b\" # c").is_err());
    }

    #[test]
    fn resolves_env_reference() {
        let wf = format!(
            "env:\n  FONTS_SHA: \"{SHA}\" # pin\njobs:\n  ref: x\ncraft-fonts-ref: ${{{{ env.FONTS_SHA }}}}\n"
        );
        assert_eq!(ok(&wf), Some(SHA.into()));
    }

    #[test]
    fn missing_env_variable_errors() {
        let err = resolve("craft-fonts-ref: ${{ env.NOPE }}").unwrap_err();
        assert_eq!(
            err.to_string(),
            "wf.yml uses craft-fonts ref ${{ env.NOPE }}, but defines no NOPE."
        );
    }

    #[test]
    fn unresolvable_refs_error() {
        for value in [
            "${{ inputs.ref }}",
            "a b",
            "--upload-pack=x",
            "-x",
            "a;b",
            "a:b",
            "a$b",
            "a..b\u{e9}",
        ] {
            let err = resolve(&format!("craft-fonts-ref: {value}")).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("can't resolve craft-fonts ref '{value}' in wf.yml.")
            );
        }
    }

    #[test]
    fn safe_refs_pass_and_long_ones_fail() {
        for value in ["main", "v1.2.3", "feat/x_y-z", SHA, "0abc"] {
            assert_eq!(ok(&format!("craft-fonts-ref: {value}")), Some(value.into()));
        }
        assert!(resolve(&format!("craft-fonts-ref: a{}", "b".repeat(200))).is_err());
        assert!(resolve(&format!("craft-fonts-ref: a{}", "b".repeat(199))).is_ok());
    }

    #[test]
    fn recreate_refuses_protected_cache() {
        let cfg = crate::config::Config::from_lookup(
            &crate::cli::Options::default(),
            &Default::default(),
            Path::new("/home/u"),
            |_| None,
        );
        let mut cfg_home = cfg.clone();
        cfg_home.craft_fonts_cache = cfg.home.clone();
        let env = GitEnv::with_inherited_count(&cfg, "tok", 0);
        for cache in [cfg.home.clone(), cfg.dest_dir.clone(), "/".into()] {
            cfg_home.craft_fonts_cache = cache.clone();
            let err = recreate(
                &cfg_home,
                &cache,
                Path::new("/s"),
                &env,
                &mut Log::buffered(),
            )
            .unwrap_err();
            assert_eq!(
                err.to_string(),
                format!(
                    "refusing to remove craft-fonts cache at {}.",
                    cache.display()
                )
            );
        }
    }

    #[test]
    fn only_empty_or_marked_cache_dirs_are_removable() {
        let root = std::env::temp_dir().join(format!("craft-builder-fonts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (empty, marked, foreign) = (root.join("e"), root.join("m"), root.join("f"));
        for dir in [&empty, &marked, &foreign] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(marked.join(CACHE_MARKER), "").unwrap();
        std::fs::write(marked.join("font.ttf"), "x").unwrap();
        std::fs::write(foreign.join("notes.txt"), "x").unwrap();
        let file = root.join("file");
        std::fs::write(&file, "x").unwrap();
        let synced = root.join("synced");
        let results = [&empty, &marked, &foreign, &file].map(|d| ensure_removable(d, &synced));
        std::fs::remove_dir_all(&root).unwrap();
        assert!(results[0].is_ok() && results[1].is_ok());
        for err in &results[2..] {
            let err = err.as_ref().unwrap_err().to_string();
            assert!(err.contains("craft-builder did not create it"), "{err}");
        }
    }

    #[test]
    fn unmarked_worktree_of_the_synced_clone_is_removable() {
        let root = std::env::temp_dir().join(format!("craft-builder-wt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (synced, other) = (root.join("synced"), root.join("other"));
        git2::Repository::init(&synced).unwrap();
        git2::Repository::init(&other).unwrap();
        let cache = root.join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("font.ttf"), "x").unwrap();
        let pointing_at = |repo: &Path| {
            let target = repo.join(".git/worktrees/cache");
            std::fs::write(
                cache.join(".git"),
                format!("gitdir: {}\n", target.display()),
            )
            .unwrap();
            ensure_removable(&cache, &synced).is_ok()
        };
        let results = (pointing_at(&synced), pointing_at(&other));
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(results, (true, false));
    }

    #[test]
    fn cache_that_is_the_synced_clone_is_refused() {
        let root = std::env::temp_dir().join(format!("craft-builder-same-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut cfg = crate::config::Config::from_lookup(
            &crate::cli::Options::default(),
            &Default::default(),
            Path::new("/home/u"),
            |_| None,
        );
        cfg.dest_dir = root.clone();
        cfg.craft_fonts_cache = root.join("craft-fonts");
        git2::Repository::init(&cfg.craft_fonts_cache).unwrap();
        let env = GitEnv::with_inherited_count(&cfg, "tok", 0);
        let err = prepare_craft_fonts(&cfg, &env, "main", &mut Log::buffered()).unwrap_err();
        std::fs::remove_dir_all(&root).unwrap();
        assert!(
            err.to_string().contains("CRAFT_FONTS_CACHE is the synced"),
            "{err}"
        );
    }

    #[test]
    fn missing_synced_clone_is_an_error() {
        let mut cfg = crate::config::Config::from_lookup(
            &crate::cli::Options::default(),
            &Default::default(),
            Path::new("/home/u"),
            |_| None,
        );
        cfg.dest_dir = "/nonexistent-clone-dir".into();
        let env = GitEnv::with_inherited_count(&cfg, "tok", 0);
        let err = prepare_craft_fonts(&cfg, &env, "main", &mut Log::buffered()).unwrap_err();
        assert_eq!(
            err.to_string(),
            "craft-fonts would come from upstream storytold/craft-fonts; add its fork to `libraries` in the config."
        );
    }

    #[test]
    fn cache_follows_shas_and_branches_of_the_synced_clone() {
        let root = TempDir::new();
        let cfg = testing::config(&root);
        let origin = root.join("origin");
        testing::init(&origin);
        let first = testing::commit(&origin, "font", "one");
        testing::clone(&origin, &cfg.dest_dir.join("craft-fonts"));
        let env = testing::git_env(&cfg);
        let cache = &cfg.craft_fonts_cache;
        let prepare = |git_ref: &str| {
            prepare_craft_fonts(&cfg, &env, git_ref, &mut Log::buffered()).unwrap();
            crate::git::rev_parse(cache, "HEAD").unwrap()
        };

        assert_eq!(prepare(&first), first);
        assert!(cache.join(".craft-builder-cache").is_file());

        // The branch comes from origin, even though the synced clone hasn't fetched it.
        let second = testing::commit(&origin, "font", "two");
        std::fs::write(cache.join("font"), "edited").unwrap();
        assert_eq!(prepare("main"), second);
        assert_eq!(std::fs::read_to_string(cache.join("font")).unwrap(), "two");
    }
}
