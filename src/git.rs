//! Git operations on local clones, through git2.
//!
//! git2 ignores `GIT_CONFIG_*`, so URLs go through [`rewrite_url`] and
//! network operations use [`callbacks`].

use crate::repo::RepoItem;
use anyhow::{Context, Result, bail, ensure};
use git2::build::{CheckoutBuilder, RepoBuilder};
use git2::{
    AutotagOption, Commit, Cred, ErrorCode, FetchOptions, FetchPrune, Oid, RemoteCallbacks,
    Repository, ResetType, StatusOptions,
};
use std::path::{Path, PathBuf};

/// Rewrite `git@github.com:x/y` and `ssh://git@github.com/x/y` to `https://github.com/x/y`.
pub fn rewrite_url(url: &str) -> String {
    for prefix in ["git@github.com:", "ssh://git@github.com/"] {
        if let Some(rest) = url.strip_prefix(prefix) {
            return format!("https://github.com/{rest}");
        }
    }
    url.to_owned()
}

/// libgit2 has no network timeouts by default, so a stalled fetch or clone would hang forever.
/// Call once at startup, while single-threaded and before any other git2 use.
pub fn set_network_timeouts() -> Result<()> {
    // SAFETY: these set libgit2 globals without synchronization. `main` calls this before it
    // starts the tokio runtime, so no other thread exists yet.
    unsafe {
        git2::opts::set_server_connect_timeout_in_milliseconds(30_000)?;
        git2::opts::set_server_timeout_in_milliseconds(120_000)?;
    }
    Ok(())
}

fn sends_token(url: &str) -> bool {
    url.starts_with("https://github.com/")
}

/// Credentials callback answering with `x-access-token` and the token.
pub fn callbacks(token: &str) -> RemoteCallbacks<'_> {
    let mut cb = RemoteCallbacks::new();
    let mut tried = false;
    cb.credentials(move |url, _user, _allowed| {
        if tried || !sends_token(url) {
            return Err(git2::Error::from_str(&format!(
                "authentication failed for {url}"
            )));
        }
        tried = true;
        Cred::userpass_plaintext("x-access-token", token)
    });
    cb
}

/// Whether `url` (https or ssh form) points at GitHub repo `owner/name`, ignoring case and `.git`.
fn is_github_repo(url: &str, repo: &str) -> bool {
    let url = rewrite_url(url);
    url.strip_prefix("https://github.com/")
        .map(|path| path.trim_end_matches('/'))
        .map(|path| path.strip_suffix(".git").unwrap_or(path))
        .is_some_and(|path| path.eq_ignore_ascii_case(repo))
}

/// Fails unless the `origin` remote of the clone in `dir` is GitHub repo `repo`.
pub fn ensure_origin(dir: &Path, repo: &str) -> Result<()> {
    let git_repo = Repository::open(dir)?;
    let origin = git_repo
        .find_remote("origin")
        .context("clone has no origin remote")?;
    let url = origin.url().context("origin has no URL")?;
    ensure!(
        is_github_repo(url, repo),
        "{} has origin {url}, expected https://github.com/{repo}",
        dir.display()
    );
    Ok(())
}

/// Clones `item` over https; forks also get an `upstream` remote, fetched from the parent.
pub fn clone_repo(item: &RepoItem, dest: &Path, token: &str) -> Result<()> {
    let url = format!("https://github.com/{}.git", item.repo);
    let repo = clone_branch(&url, &item.branch, dest, token)?;

    if item.is_fork {
        let branch = &item.branch;
        let refspec = format!("+refs/heads/{branch}:refs/remotes/upstream/{branch}");
        let parent_url = format!("https://github.com/{}.git", item.parent);
        let mut upstream = repo.remote_with_fetch("upstream", &parent_url, &refspec)?;
        let mut fetch = FetchOptions::new();
        fetch.remote_callbacks(callbacks(token));
        upstream
            .fetch::<&str>(&[], Some(&mut fetch), None)
            .with_context(|| format!("failed to fetch {parent_url}"))?;
    }
    Ok(())
}

/// Clones `url` into `dest` with `branch` checked out, whatever the remote's default is.
fn clone_branch(url: &str, branch: &str, dest: &Path, token: &str) -> Result<Repository> {
    let mut fetch = FetchOptions::new();
    fetch.remote_callbacks(callbacks(token));
    RepoBuilder::new()
        .fetch_options(fetch)
        .branch(branch)
        .clone(url, dest)
        .with_context(|| format!("failed to clone {url}"))
}

/// Bring the checked-out `branch` up to date with `origin`: ff-only unless `force`; also fetches tags.
/// Returns the tags left alone because they differ from `origin`'s, which `force` overwrites;
/// `-forked` release tags always follow `origin`.
pub fn update_local(dest: &Path, branch: &str, force: bool, token: &str) -> Result<Vec<String>> {
    ensure!(
        head_branch(dest)?.as_deref() == Some(branch),
        "{} does not have {branch} checked out",
        dest.display()
    );
    let repo = Repository::open(dest)?;
    fetch_remotes(&repo, token)?;
    let kept_tags = fetch_tags(&repo, force, token)?;

    let target = repo
        .revparse_single(&format!("refs/remotes/origin/{branch}"))
        .with_context(|| format!("origin/{branch} not found"))?
        .peel_to_commit()?;

    if force {
        repo.reset(target.as_object(), ResetType::Hard, None)?;
    } else {
        fast_forward_checked_out(&repo, &target)?;
    }
    Ok(kept_tags)
}

fn fetch_remotes(repo: &Repository, token: &str) -> Result<()> {
    for name in ["origin", "upstream"] {
        let remote = match repo.find_remote(name) {
            Ok(remote) => remote,
            Err(err) if err.code() == ErrorCode::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        let Ok(url) = remote.url() else { continue };
        let refspecs: Vec<String> = remote
            .fetch_refspecs()?
            .iter()
            .flatten()
            .flatten()
            .map(str::to_owned)
            .collect();
        let mut opts = FetchOptions::new();
        opts.remote_callbacks(callbacks(token));
        opts.prune(FetchPrune::On);
        repo.remote_anonymous(&rewrite_url(url))?
            .fetch(&refspecs, Some(&mut opts), None)
            .with_context(|| format!("failed to fetch {name}"))?;
    }
    Ok(())
}

/// Fetches the tags of `origin`; returns those kept because they differ and `force` is off.
fn fetch_tags(repo: &Repository, force: bool, token: &str) -> Result<Vec<String>> {
    // libgit2 moves a tag forward even without `+`, so they are fetched aside and compared here.
    const ASIDE: &str = "refs/craft-builder/tags/";
    let origin = repo.find_remote("origin")?;
    let url = origin.url().context("origin has no URL")?;
    let mut opts = FetchOptions::new();
    opts.remote_callbacks(callbacks(token));
    opts.download_tags(AutotagOption::None);
    opts.prune(FetchPrune::On);
    repo.remote_anonymous(&rewrite_url(url))?
        .fetch(&[format!("+refs/tags/*:{ASIDE}*")], Some(&mut opts), None)
        .context("failed to fetch tags from origin")?;

    let mut kept = Vec::new();
    let fetched: Vec<_> = repo
        .references_glob(&format!("{ASIDE}*"))?
        .collect::<Result<_, _>>()?;
    for mut aside in fetched {
        let (Ok(name), Some(target)) = (aside.name(), aside.target()) else {
            continue;
        };
        let name = name.trim_start_matches(ASIDE).to_owned();
        let tag = format!("refs/tags/{name}");
        match repo.refname_to_id(&tag) {
            Ok(local) if local == target => {}
            // A release moves its own tag, so origin's is the right one.
            Ok(_) if !force && !name.ends_with("-forked") => kept.push(name),
            Err(err) if err.code() != ErrorCode::NotFound => return Err(err.into()),
            _ => {
                repo.reference(&tag, target, true, "fetch: update tag")?;
            }
        }
        aside.delete()?;
    }
    Ok(kept)
}

fn fast_forward_checked_out(repo: &Repository, target: &Commit) -> Result<()> {
    let head = repo.head()?.peel_to_commit()?.id();
    if head == target.id() || repo.graph_descendant_of(head, target.id())? {
        return Ok(());
    }
    if !repo.graph_descendant_of(target.id(), head)? {
        bail!("Not possible to fast-forward, aborting.");
    }
    let old_tree = repo.find_commit(head)?.tree()?;
    repo.checkout_tree(target.as_object(), Some(CheckoutBuilder::new().safe()))
        .context("local changes would be overwritten by the fast-forward")?;
    if let Err(err) = repo
        .head()
        .and_then(|mut head| head.set_target(target.id(), "merge: fast-forward"))
    {
        // The safe checkout only touched paths without local changes, so forcing them back is lossless.
        let diff = repo.diff_tree_to_tree(Some(&old_tree), Some(&target.tree()?), None)?;
        // A checkout given no paths restores every file.
        if diff.deltas().len() > 0 {
            let mut restore = CheckoutBuilder::new();
            restore.force().disable_pathspec_match(true);
            for delta in diff.deltas() {
                for file in [delta.old_file(), delta.new_file()] {
                    if let Some(path) = file.path() {
                        restore.path(path);
                    }
                }
            }
            repo.checkout_tree(old_tree.as_object(), Some(&mut restore))
                .context("failed to restore the worktree")?;
        }
        return Err(err).context("failed to move the branch");
    }
    Ok(())
}

pub fn head_branch(dir: &Path) -> Result<Option<String>> {
    let repo = Repository::open(dir)?;
    if repo.head_detached()? {
        return Ok(None);
    }
    Ok(Some(repo.head()?.shorthand()?.to_owned()))
}

pub fn rev_parse(dir: &Path, spec: &str) -> Result<String> {
    let repo = Repository::open(dir)?;
    let commit = repo.revparse_single(spec)?.peel_to_commit()?;
    Ok(commit.id().to_string())
}

pub fn has_commit(dir: &Path, sha: &str) -> bool {
    let Ok(repo) = Repository::open(dir) else {
        return false;
    };
    Oid::from_str(sha).is_ok_and(|oid| repo.find_commit(oid).is_ok())
}

pub fn is_tracked(dir: &Path, path: &str) -> Result<bool> {
    let index = Repository::open(dir)?.index()?;
    Ok(index.get_path(Path::new(path), 0).is_some())
}

/// Modified, staged and (if `untracked`) untracked paths in the working tree of `dir`; ignored files don't count.
pub fn uncommitted_paths(dir: &Path, untracked: bool) -> Result<Vec<String>> {
    let repo = Repository::open(dir)?;
    let mut options = StatusOptions::new();
    options.include_untracked(untracked).include_ignored(false);
    let statuses = repo.statuses(Some(&mut options))?;
    Ok(statuses
        .iter()
        .map(|entry| String::from_utf8_lossy(entry.path_bytes()).into_owned())
        .collect())
}

/// Whether `commit` is in the history of `head`; false if the clone doesn't have it.
pub fn contains(dir: &Path, head: &str, commit: &str) -> Result<bool> {
    let repo = Repository::open(dir)?;
    let (head, commit) = (Oid::from_str(head)?, Oid::from_str(commit)?);
    Ok(repo.find_commit(commit).is_ok() && repo.graph_descendant_of(head, commit)?)
}

/// Absolute git common dir of `dir`, `None` on error.
pub fn git_common_dir(dir: &Path) -> Option<PathBuf> {
    let repo = Repository::open(dir).ok()?;
    repo.commondir().canonicalize().ok()
}

/// Fetches `git_ref` (a name or full commit sha) from `origin` and returns its commit. Not the git CLI: a build can
/// write to the clone's config, and git would run programs named there with the token in their environment.
pub fn fetch_ref(dir: &Path, git_ref: &str, token: &str) -> Result<String> {
    let repo = Repository::open(dir)?;
    let origin = repo.find_remote("origin")?;
    let url = origin.url().context("origin has no URL")?;
    // libgit2 ignores a name the remote doesn't have, which could leave an older result behind.
    if let Err(err) = std::fs::remove_file(repo.path().join("FETCH_HEAD"))
        && err.kind() != std::io::ErrorKind::NotFound
    {
        return Err(err).context("failed to clear FETCH_HEAD");
    }
    let mut opts = FetchOptions::new();
    opts.remote_callbacks(callbacks(token));
    opts.download_tags(AutotagOption::None);
    repo.remote_anonymous(&rewrite_url(url))?
        .fetch(&[git_ref], Some(&mut opts), None)
        .with_context(|| format!("failed to fetch {git_ref} from origin"))?;
    let is_sha = git_ref.len() == 40 && git_ref.bytes().all(|b| b.is_ascii_hexdigit());
    let fetched = if is_sha { git_ref } else { "FETCH_HEAD" };
    rev_parse(dir, fetched).with_context(|| format!("origin has no commit {git_ref}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{commit, git};

    #[test]
    fn rewrites_ssh_urls_to_https() {
        assert_eq!(
            rewrite_url("git@github.com:o/r.git"),
            "https://github.com/o/r.git"
        );
        assert_eq!(
            rewrite_url("ssh://git@github.com/o/r"),
            "https://github.com/o/r"
        );
        assert_eq!(
            rewrite_url("https://github.com/o/r"),
            "https://github.com/o/r"
        );
        assert_eq!(rewrite_url("git@gitlab.com:o/r"), "git@gitlab.com:o/r");
    }

    #[test]
    fn matches_origin_urls_of_the_repo() {
        for url in [
            "https://github.com/Owner/Name.git",
            "https://github.com/owner/name",
            "https://github.com/owner/name/",
            "git@github.com:owner/name.git",
            "ssh://git@github.com/owner/name",
        ] {
            assert!(is_github_repo(url, "owner/name"), "{url}");
        }
        for url in [
            "https://github.com/owner/other.git",
            "https://github.com/other/name.git",
            "https://github.com/owner/name.git.evil",
            "https://gitlab.com/owner/name.git",
            "https://github.com.evil.example/owner/name.git",
            "/some/local/path/owner/name",
        ] {
            assert!(!is_github_repo(url, "owner/name"), "{url}");
        }
    }

    #[test]
    fn ensure_origin_rejects_a_foreign_clone() {
        let (_, clone) = origin_and_clone();
        git(
            &clone,
            &["remote", "set-url", "origin", "git@github.com:o/r.git"],
        );
        ensure_origin(&clone, "O/R").unwrap();
        let err = ensure_origin(&clone, "o/other").unwrap_err();
        assert!(
            err.to_string()
                .contains("expected https://github.com/o/other")
        );
    }

    #[test]
    fn token_goes_only_to_github_https() {
        assert!(sends_token("https://github.com/o/r.git"));
        for url in [
            "http://github.com/o/r",
            "https://github.com.evil.example/o/r",
            "https://evilgithub.com/o/r",
            "https://github.com@evil.example/o/r",
            "https://example.com/github.com/o/r",
            "git@github.com:o/r",
        ] {
            assert!(!sends_token(url), "{url}");
        }
    }

    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_dir() -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "craft-builder-git-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// An `origin` repo with one commit on `main`, and a clone of it.
    fn origin_and_clone() -> (PathBuf, PathBuf) {
        let root = temp_dir();
        let origin = root.join("origin");
        std::fs::create_dir(&origin).unwrap();
        git(&origin, &["init", "-q"]);
        commit(&origin, "a", "one");
        let clone = root.join("clone");
        git(&root, &["clone", "-q", "origin", "clone"]);
        (origin, clone)
    }

    fn update(clone: &Path, branch: &str, force: bool) -> Result<Vec<String>> {
        update_local(clone, branch, force, "tok")
    }

    #[test]
    fn fast_forwards_checked_out_branch() {
        let (origin, clone) = origin_and_clone();
        commit(&origin, "b", "two");
        update(&clone, "main", false).unwrap();
        assert_eq!(
            rev_parse(&clone, "HEAD").unwrap(),
            rev_parse(&origin, "HEAD").unwrap()
        );
        assert!(clone.join("b").exists());
        update(&clone, "main", false).unwrap();
    }

    #[test]
    fn diverged_checked_out_branch_fails_without_force_and_resets_with_it() {
        let (origin, clone) = origin_and_clone();
        commit(&clone, "local", "local");
        commit(&origin, "b", "remote");
        assert!(update(&clone, "main", false).is_err());
        assert!(clone.join("local").exists());
        update(&clone, "main", true).unwrap();
        assert_eq!(
            rev_parse(&clone, "HEAD").unwrap(),
            rev_parse(&origin, "HEAD").unwrap()
        );
        assert!(!clone.join("local").exists());
    }

    #[test]
    fn refuses_a_branch_that_is_not_checked_out() {
        let (origin, clone) = origin_and_clone();
        commit(&origin, "b", "two");
        for args in [
            &["checkout", "-q", "-b", "other"][..],
            &["checkout", "-q", "--detach"],
        ] {
            git(&clone, args);
            let refs = git(&clone, &["show-ref"]);
            for force in [false, true] {
                let err = update(&clone, "main", force).unwrap_err().to_string();
                assert!(err.contains("does not have main checked out"), "{err}");
            }
            assert_eq!(git(&clone, &["show-ref"]), refs);
        }
    }

    #[test]
    fn fetch_prunes_deleted_remote_branches() {
        let (origin, clone) = origin_and_clone();
        git(&origin, &["branch", "gone"]);
        update(&clone, "main", false).unwrap();
        assert!(rev_parse(&clone, "refs/remotes/origin/gone").is_ok());
        git(&origin, &["branch", "-D", "gone"]);
        update(&clone, "main", false).unwrap();
        assert!(rev_parse(&clone, "refs/remotes/origin/gone").is_err());
        assert!(rev_parse(&clone, "refs/remotes/origin/main").is_ok());
    }

    #[test]
    fn dirty_worktree_blocks_fast_forward() {
        let (origin, clone) = origin_and_clone();
        commit(&origin, "a", "changed");
        std::fs::write(clone.join("a"), "dirty").unwrap();
        assert!(update(&clone, "main", false).is_err());
        assert_eq!(std::fs::read_to_string(clone.join("a")).unwrap(), "dirty");
    }

    #[test]
    fn failed_ref_update_leaves_the_worktree_on_the_old_commit() {
        let (origin, clone) = origin_and_clone();
        commit(&origin, "b", "two");
        std::fs::write(clone.join(".git/refs/heads/main.lock"), "").unwrap();
        let before = rev_parse(&clone, "HEAD").unwrap();
        assert!(update(&clone, "main", false).is_err());
        assert_eq!(rev_parse(&clone, "HEAD").unwrap(), before);
        assert!(!clone.join("b").exists());
        assert!(git(&clone, &["status", "--porcelain"]).is_empty());
    }

    /// Edits `a` and updates `main` with its ref locked, so it fails after the checkout; returns `a`.
    fn edit_after_failed_ref_update(clone: &Path) -> String {
        std::fs::write(clone.join("a"), "mine").unwrap();
        std::fs::write(clone.join(".git/refs/heads/main.lock"), "").unwrap();
        assert!(update(clone, "main", false).is_err());
        std::fs::read_to_string(clone.join("a")).unwrap()
    }

    #[test]
    fn failed_ref_update_to_an_empty_commit_keeps_local_changes() {
        let (origin, clone) = origin_and_clone();
        git(&origin, &["commit", "-q", "--allow-empty", "-m", "empty"]);
        assert_eq!(edit_after_failed_ref_update(&clone), "mine");
    }

    #[test]
    fn failed_ref_update_restores_literal_paths_only() {
        let (origin, clone) = origin_and_clone();
        // As a pattern, this name would also match `a`.
        commit(&origin, "[a]", "two");
        assert_eq!(edit_after_failed_ref_update(&clone), "mine");
        assert!(!clone.join("[a]").exists());
    }

    #[test]
    fn only_origin_and_upstream_are_fetched() {
        let (origin, clone) = origin_and_clone();
        let url = origin.to_str().unwrap();
        git(&clone, &["remote", "add", "upstream", url]);
        git(&clone, &["remote", "add", "other", "../missing"]);
        update(&clone, "main", false).unwrap();
        assert_eq!(
            rev_parse(&clone, "upstream/main").unwrap(),
            rev_parse(&origin, "HEAD").unwrap()
        );
    }

    #[test]
    fn differing_local_tag_is_kept_unless_forced() {
        let (origin, clone) = origin_and_clone();
        let tag = |args: &[&str]| {
            git(
                &origin,
                &[&["-c", "tag.gpgSign=false", "tag"], args].concat(),
            )
        };
        tag(&["v1"]);
        tag(&["v1-forked"]);
        update(&clone, "main", false).unwrap();
        let old = rev_parse(&clone, "v1").unwrap();
        // A descendant of the old target, which libgit2 moves to even without `+`.
        let new = commit(&origin, "b", "two");
        tag(&["-f", "v1"]);
        tag(&["-f", "v1-forked"]);
        tag(&["-a", "v2", "-m", "v2"]);
        assert_eq!(update(&clone, "main", false).unwrap(), ["v1"]);
        assert_eq!(rev_parse(&clone, "v1").unwrap(), old);
        assert_eq!(rev_parse(&clone, "v1-forked").unwrap(), new);
        assert_eq!(rev_parse(&clone, "v2").unwrap(), new);
        assert!(update(&clone, "main", true).unwrap().is_empty());
        assert_eq!(rev_parse(&clone, "v1").unwrap(), new);
        assert!(git(&clone, &["for-each-ref", "refs/craft-builder"]).is_empty());
    }

    #[test]
    fn fast_forward_keeps_unrelated_local_changes() {
        let (origin, clone) = origin_and_clone();
        commit(&origin, "b", "two");
        std::fs::write(clone.join("a"), "mine").unwrap();
        update(&clone, "main", false).unwrap();
        assert!(clone.join("b").exists());
        assert_eq!(std::fs::read_to_string(clone.join("a")).unwrap(), "mine");
    }

    #[test]
    fn clone_checks_out_the_given_branch() {
        let (origin, clone) = origin_and_clone();
        git(&origin, &["checkout", "-q", "-b", "mine"]);
        let dest = clone.with_file_name("other");
        clone_branch(origin.to_str().unwrap(), "main", &dest, "tok").unwrap();
        assert_eq!(head_branch(&dest).unwrap().as_deref(), Some("main"));
    }

    #[test]
    fn head_has_commit_tracked_and_common_dir() {
        let (_, clone) = origin_and_clone();
        assert_eq!(head_branch(&clone).unwrap().as_deref(), Some("main"));
        let sha = rev_parse(&clone, "HEAD").unwrap();
        assert!(has_commit(&clone, &sha));
        assert!(!has_commit(&clone, &"0".repeat(40)));
        assert!(!has_commit(&clone, "nonsense"));
        assert!(is_tracked(&clone, "a").unwrap());
        std::fs::write(clone.join("u"), "").unwrap();
        assert!(!is_tracked(&clone, "u").unwrap());

        let wt = clone.parent().unwrap().join("wt");
        git(
            &clone,
            &["worktree", "add", "-q", "--detach", wt.to_str().unwrap()],
        );
        assert_eq!(head_branch(&wt).unwrap(), None);
        assert_eq!(git_common_dir(&wt), git_common_dir(&clone));
        assert_eq!(
            git_common_dir(&wt),
            Some(clone.join(".git").canonicalize().unwrap())
        );
        assert_eq!(git_common_dir(&clone.parent().unwrap().join("nope")), None);
    }
}
