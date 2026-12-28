//! The craft-fonts checkout some repos embed.

use super::read_regular_file;
use crate::clean;
use crate::config::Config;
use crate::git;
use crate::gitenv::GitEnv;
use crate::report::Log;
use anyhow::{Context, Result, bail, ensure};
use git2::{Direction, FetchOptions, Oid, Repository, StatusOptions};
use regex::Regex;
use std::fs::File;
use std::path::Path;
use std::process::Command;
use std::sync::LazyLock;

const CRAFT_FONTS_REPO: &str = "storytold/craft-fonts";

/// Written into a cache dir this tool creates, so only such a dir is ever deleted.
const CACHE_MARKER: &str = ".craft-builder-cache";

const MAX_WORKFLOW_SIZE: u64 = 1 << 20;

/// The craft-fonts ref `dir` releases with, from `.github/workflows/release.yml`; `None` if there is none.
pub fn craft_fonts_ref(dir: &Path) -> Result<Option<String>> {
    let workflow = dir.join(".github/workflows/release.yml");
    if !workflow.exists() && !workflow.is_symlink() {
        return Ok(None);
    }
    // The read only refuses a link at the end of the path.
    for parent in workflow.ancestors().skip(1).take(2) {
        ensure!(!parent.is_symlink(), "{} is a symlink.", parent.display());
    }
    resolve_ref(&read_regular_file(&workflow, MAX_WORKFLOW_SIZE)?, &workflow)
}

/// Finds and cleans the craft-fonts ref in workflow `text`; `workflow` is only for error messages.
/// Errors if the workflow uses craft-fonts and no ref can be told.
fn resolve_ref(text: &str, workflow: &Path) -> Result<Option<String>> {
    static INPUT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\s*craft-fonts-ref:\s*(.*\S)?").unwrap());
    static REPO: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?:^[\s-]*|[{,]\s*)repository:\s*["']?(?i:storytold/craft-fonts)["']?\s*(?:[#,}]|$)"#,
        )
        .unwrap()
    });
    static ENV_REF: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\$\{\{\s*env\.([A-Za-z_][A-Za-z0-9_]*)\s*\}\}$").unwrap());

    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !matches!(line.trim_start().chars().next(), None | Some('#')))
        .collect();
    let mut uses_fonts = false;
    let found = lines.iter().enumerate().find_map(|(i, line)| {
        if let Some(c) = INPUT.captures(line) {
            uses_fonts = true;
            c.get(1).map(|value| value.as_str())
        } else if REPO.is_match(line) {
            uses_fonts = true;
            sibling_ref(&lines, i)
        } else {
            None
        }
    });
    let Some(raw) = found else {
        ensure!(
            !uses_fonts,
            "{} uses {CRAFT_FONTS_REPO}, but the ref to check out can't be told from it.",
            workflow.display()
        );
        return Ok(None);
    };

    let mut git_ref = clean_ref(raw).to_owned();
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

/// The `ref:` in the same YAML block mapping as the key on `lines[at]`, before or after it.
fn sibling_ref<'a>(lines: &[&'a str], at: usize) -> Option<&'a str> {
    static REF: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[\s-]*ref:\s*(.*\S)").unwrap());
    let indent = |line: &str| line.len() - line.trim_start().len();
    // Where the key starts, past the `- ` of a list item.
    let column = |line: &str| line.len() - line.trim_start_matches([' ', '-']).len();
    let key = column(lines[at]);
    // A line indented less than the keys ends the mapping, unless it's the list item holding the first one.
    let start = lines[..=at]
        .iter()
        .rposition(|line| indent(line) < key)
        .map_or(0, |i| i + usize::from(column(lines[i]) != key));
    let rest = lines[start + 1..]
        .iter()
        .take_while(|line| indent(line) >= key);
    std::iter::once(&lines[start])
        .chain(rest)
        .filter(|line| column(line) == key)
        .find_map(|line| Some(REF.captures(line)?.get(1)?.as_str()))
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
    ensure!(
        !git_ref.starts_with("refs/pull/") && !git_ref.starts_with("pull/"),
        "craft-fonts ref '{git_ref}' is a pull request's; only branches, tags and their commits are used."
    );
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
    // The checkout overwrites files, so only in a worktree that is ours or has nothing to lose.
    let marked = is_marked(dir);
    ensure!(
        is_worktree_of(dir, &synced) && (marked || is_pristine(dir)?),
        "{} has changes or files and craft-builder did not create it; remove it and run again.",
        dir.display()
    );

    let mut git_ref = git_ref.to_owned();
    let is_local_sha = git_ref.len() == 40
        && git_ref
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && git::has_commit(dir, &git_ref);
    if !is_local_sha {
        git_ref = git::fetch_ref(dir, &git_ref, env.token())?;
    }

    // GitHub serves the commits of anyone's pull request by id.
    ensure!(
        on_branch_or_tag(dir, &git_ref, env.token())?,
        "craft-fonts commit {git_ref} is on no branch or tag; not using it."
    );

    // `--work-tree` overrides a `core.worktree` planted in the config, which would point elsewhere.
    run_git(
        dir,
        &[
            "--work-tree=.",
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
    // A build may have left files. An unmarked directory had none.
    if marked {
        let keep = format!("--exclude=/{CACHE_MARKER}");
        run_git(
            dir,
            &["--work-tree=.", "clean", "--quiet", "-ffdx", &keep],
            env,
            log,
        )?;
    }
    log.out(format!("Using {CRAFT_FONTS_REPO}@{git_ref}"));
    Ok(())
}

/// Whether a branch or tag of the `origin` of the clone at `dir` contains commit `sha`. The clone's own refs
/// don't count: they include upstream's branches and whatever a build added.
fn on_branch_or_tag(dir: &Path, sha: &str, token: &str) -> Result<bool> {
    let repo = Repository::open(dir)?;
    let commit = Oid::from_str(sha)?;
    let contains =
        |tip: Oid| tip == commit || repo.graph_descendant_of(tip, commit).unwrap_or(false);
    // Downloads what origin lists now, moving no ref.
    let origin = repo.find_remote("origin")?;
    let url = origin.url().context("origin has no URL")?;
    let mut remote = repo.remote_anonymous(&git::rewrite_url(url))?;
    let mut connection =
        remote.connect_auth(Direction::Fetch, Some(git::callbacks(token)), None)?;
    let (names, tips): (Vec<String>, Vec<Oid>) = connection
        .list()?
        .iter()
        .filter(|head| {
            head.name().starts_with("refs/heads/") || head.name().starts_with("refs/tags/")
        })
        .map(|head| (head.name().to_owned(), head.oid()))
        .unzip();
    let wanted: Vec<&String> = names.iter().filter(|name| !name.ends_with("^{}")).collect();
    let mut options = FetchOptions::new();
    options.remote_callbacks(git::callbacks(token));
    connection
        .remote()
        .download(&wanted, Some(&mut options))
        .context("failed to fetch the branches and tags of origin")?;
    Ok(tips.into_iter().any(|tip| {
        repo.find_object(tip, None)
            .and_then(|object| object.peel_to_commit())
            .is_ok_and(|tip| contains(tip.id()))
    }))
}

fn is_marked(dir: &Path) -> bool {
    dir.join(CACHE_MARKER)
        .symlink_metadata()
        .is_ok_and(|meta| meta.is_file())
}

/// No modified, untracked or ignored files in `dir`, so a checkout there loses nothing.
fn is_pristine(dir: &Path) -> Result<bool> {
    let repo = Repository::open(dir)?;
    repo.set_workdir(dir, false)?;
    let mut options = StatusOptions::new();
    options.include_untracked(true).include_ignored(true);
    Ok(repo.statuses(Some(&mut options))?.is_empty())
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
    File::create_new(dir.join(CACHE_MARKER))
        .with_context(|| format!("failed to mark {} as a craft-builder cache", dir.display()))?;
    Ok(())
}

/// Only an empty dir, one carrying [`CACHE_MARKER`], or a worktree of `synced` (as older versions made, without a marker) may be deleted.
fn ensure_removable(dir: &Path, synced: &Path) -> Result<()> {
    let is_empty = dir
        .read_dir()
        .is_ok_and(|mut entries| entries.next().is_none());
    ensure!(
        is_empty || is_marked(dir) || is_worktree_of(dir, synced),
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
    let Ok(link) = read_regular_file(&dir.join(".git"), 4 << 10) else {
        return false;
    };
    link.strip_prefix("gitdir:").is_some_and(|target| {
        // git may write it relative to `dir`.
        let target = dir.join(target.trim());
        target
            .canonicalize()
            .unwrap_or(target)
            .starts_with(worktrees)
    })
}

fn run_git(dir: &Path, args: &[&str], env: &GitEnv, log: &mut Log) -> Result<()> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir).args(args);
    env.apply_without_token(&mut cmd);
    let status = log.run(&mut cmd).context("failed to run git")?;
    ensure!(status.success(), "git failed ({status})");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{self, TempDir};
    use std::os::unix::fs::PermissionsExt;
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
        assert!(resolve("craft-fonts-ref:\nx: y").is_err());
    }

    #[test]
    fn ref_inside_craft_fonts_step() {
        let wf = format!(
            "steps:\n  - uses: actions/checkout@v4\n    with:\n      ref: other\n  - uses: actions/checkout@v4\n    with:\n      repository: storytold/craft-fonts\n      ref: {SHA}\n"
        );
        assert_eq!(ok(&wf), Some(SHA.into()));
    }

    #[test]
    fn ref_may_come_before_repository_and_values_may_be_quoted() {
        for wf in [
            "  - uses: x\n    with:\n      ref: abc\n      repository: storytold/craft-fonts\n",
            "  - uses: x\n    with:\n      ref: 'abc'\n\n      # why\n      repository: \"storytold/craft-fonts\"\n",
            "  - ref: abc\n    repository: 'Storytold/Craft-Fonts'\n",
        ] {
            assert_eq!(ok(wf), Some("abc".into()), "{wf}");
        }
    }

    #[test]
    fn commented_out_lines_are_ignored() {
        assert_eq!(ok("# craft-fonts-ref: abc\n"), None);
        assert_eq!(
            ok("  # repository: storytold/craft-fonts\n  ref: abc\n"),
            None
        );
        assert_eq!(
            ok("  # - repository: storytold/craft-fonts\n  #   ref: abc\n"),
            None
        );
        let wf = "  repository: storytold/craft-fonts\n  # ref: old\n  ref: abc\n";
        assert_eq!(ok(wf), Some("abc".into()));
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
    fn craft_fonts_without_a_ref_of_its_own_is_an_error() {
        for wf in [
            "  - repository: storytold/craft-fonts\n  - name: n\n    ref: abc\n",
            "  - ref: abc\n  - with:\n      repository: storytold/craft-fonts\n",
            "    with:\n      repository: storytold/craft-fonts\n    env:\n      ref: abc\n",
            "    with: {repository: storytold/craft-fonts, ref: abc}\n",
        ] {
            let err = resolve(wf).unwrap_err().to_string();
            assert!(err.contains("can't be told"), "{wf}: {err}");
        }
    }

    #[test]
    fn linked_workflow_is_not_read() {
        let dir = TempDir::new();
        let workflows = dir.join(".github/workflows");
        std::fs::create_dir_all(&workflows).unwrap();
        assert_eq!(craft_fonts_ref(&dir).unwrap(), None);
        std::os::unix::fs::symlink(dir.join("gone"), workflows.join("release.yml")).unwrap();
        assert!(craft_fonts_ref(&dir).is_err());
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

    #[test]
    fn new_sha_is_fetched_and_a_missing_ref_fails() {
        let root = TempDir::new();
        let cfg = testing::config(&root);
        let origin = root.join("origin");
        testing::init(&origin);
        testing::commit(&origin, "font", "one");
        testing::clone(&origin, &cfg.dest_dir.join("craft-fonts"));
        let env = testing::git_env(&cfg);
        let prepare = |git_ref| prepare_craft_fonts(&cfg, &env, git_ref, &mut Log::buffered());
        prepare("main").unwrap();
        let sha = testing::commit(&origin, "font", "two");
        prepare(&sha).unwrap();
        let font = cfg.craft_fonts_cache.join("font");
        assert_eq!(std::fs::read_to_string(font).unwrap(), "two");
        let err = prepare("gone").unwrap_err().to_string();
        assert!(err.contains("origin has no commit gone"), "{err}");
    }

    #[test]
    fn pull_request_refs_and_commits_on_no_branch_or_tag_are_refused() {
        let root = TempDir::new();
        let cfg = testing::config(&root);
        let origin = root.join("origin");
        testing::init(&origin);
        testing::commit(&origin, "font", "one");
        testing::clone(&origin, &cfg.dest_dir.join("craft-fonts"));
        let env = testing::git_env(&cfg);
        let prepare =
            |git_ref: &str| prepare_craft_fonts(&cfg, &env, git_ref, &mut Log::buffered());
        for git_ref in ["refs/pull/1/head", "pull/1/head"] {
            let err = prepare(git_ref).unwrap_err().to_string();
            assert!(err.contains("pull request"), "{err}");
        }

        // Like a fork's pull request: served by id, on no branch or tag.
        testing::git(&origin, &["checkout", "--quiet", "--detach"]);
        let loose = testing::commit(&origin, "font", "theirs");
        testing::git(&origin, &["update-ref", "refs/pull/1/head", &loose]);
        testing::git(&origin, &["checkout", "--quiet", "main"]);
        let err = prepare(&loose).unwrap_err().to_string();
        assert!(err.contains("on no branch or tag"), "{err}");

        // Upstream's branches in the clone aren't the fork's.
        let synced = cfg.dest_dir.join("craft-fonts");
        testing::git(
            &synced,
            &["update-ref", "refs/remotes/upstream/main", &loose],
        );
        let err = prepare(&loose).unwrap_err().to_string();
        assert!(err.contains("on no branch or tag"), "{err}");

        testing::git(&origin, &["update-ref", "refs/tags/kept", &loose]);
        prepare(&loose).unwrap();
    }

    #[test]
    fn leftover_files_are_removed_only_from_our_cache() {
        let root = TempDir::new();
        let cfg = testing::config(&root);
        let origin = root.join("origin");
        testing::init(&origin);
        testing::commit(&origin, "font", "one");
        let synced = cfg.dest_dir.join("craft-fonts");
        testing::clone(&origin, &synced);
        let env = testing::git_env(&cfg);
        let prepare = || prepare_craft_fonts(&cfg, &env, "main", &mut Log::buffered());
        let cache = &cfg.craft_fonts_cache;
        prepare().unwrap();

        let outside = root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep"), "x").unwrap();
        std::fs::write(cache.join("planted"), "x").unwrap();
        std::os::unix::fs::symlink(&outside, cache.join("link")).unwrap();
        testing::git(
            &synced,
            &["config", "core.worktree", outside.to_str().unwrap()],
        );
        prepare().unwrap();
        assert!(!cache.join("planted").exists() && !cache.join("link").is_symlink());
        assert!(cache.join(CACHE_MARKER).is_file() && outside.join("keep").is_file());
        assert!(!outside.join("font").exists());
        testing::git(&synced, &["config", "--unset", "core.worktree"]);

        // A worktree the user made keeps its changes.
        std::fs::remove_file(cache.join(CACHE_MARKER)).unwrap();
        std::fs::write(cache.join("font"), "mine").unwrap();
        let err = prepare().unwrap_err().to_string();
        assert!(err.contains("craft-builder did not create it"), "{err}");
        assert_eq!(std::fs::read_to_string(cache.join("font")).unwrap(), "mine");
    }

    #[test]
    fn programs_planted_in_the_synced_clone_do_not_run() {
        let root = TempDir::new();
        let cfg = testing::config(&root);
        let origin = root.join("origin");
        testing::init(&origin);
        testing::commit(&origin, "font", "one");
        let synced = cfg.dest_dir.join("craft-fonts");
        testing::clone(&origin, &synced);

        let (hooks, ran) = (synced.join(".git/hooks"), root.join("ran"));
        std::fs::create_dir_all(&hooks).unwrap();
        let program = hooks.join("post-checkout");
        std::fs::write(&program, format!("#!/bin/sh\ntouch '{}'\n", ran.display())).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::copy(&program, hooks.join("reference-transaction")).unwrap();
        testing::git(
            &synced,
            &["config", "core.fsmonitor", program.to_str().unwrap()],
        );
        testing::git(
            &synced,
            &[
                "config",
                "remote.origin.uploadpack",
                program.to_str().unwrap(),
            ],
        );

        let env = testing::git_env(&cfg);
        for _ in 0..2 {
            prepare_craft_fonts(&cfg, &env, "main", &mut Log::buffered()).unwrap();
        }
        assert!(!ran.exists());
    }
}
