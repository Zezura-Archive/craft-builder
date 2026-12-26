//! Cloning from "GitHub", with git's `insteadOf` pointing it at local repos.
//! In its own test binary, since libgit2's config search path is global to the process.

use craft_builder::cli::Options;
use craft_builder::config::Config;
use craft_builder::context::Ctx;
use craft_builder::repo::{RepoItem, RepoKind};
use craft_builder::report::Log;
use craft_builder::{git, github, sync};
use std::path::Path;

fn create_repo(dir: &Path, content: &str) -> String {
    let mut opts = git2::RepositoryInitOptions::new();
    let repo = git2::Repository::init_opts(dir, opts.initial_head("main")).unwrap();
    std::fs::write(dir.join("file"), content).unwrap();
    let mut index = repo.index().unwrap();
    index.add_path(Path::new("file")).unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let author = git2::Signature::now("t", "t@t").unwrap();
    let commit = repo.commit(Some("HEAD"), &author, &author, content, &tree, &[]);
    commit.unwrap().to_string()
}

fn fork(name: &str) -> RepoItem {
    RepoItem {
        repo: format!("O/{name}"),
        is_fork: true,
        archived: false,
        permission: "ADMIN".into(),
        branch: "main".into(),
        parent: format!("Up/{name}"),
        kind: RepoKind::App,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn clones_a_fork_with_its_upstream_and_cleans_up_failures() {
    let root = std::env::temp_dir().join(format!("craft-builder-clone-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let github = root.join("github");
    let ours = create_repo(&github.join("O/app.git"), "ours");
    let theirs = create_repo(&github.join("Up/app.git"), "theirs");
    // This fork's parent is gone, so its clone fails half-way.
    create_repo(&github.join("O/orphan.git"), "ours");
    let gitconfig = format!(
        "[url \"file://{}/\"]\n\tinsteadOf = https://github.com/\n",
        github.display()
    );
    std::fs::write(root.join(".gitconfig"), gitconfig).unwrap();
    // SAFETY: the only test in this binary, and no other thread uses libgit2 yet.
    unsafe { git2::opts::set_search_path(git2::ConfigLevel::Global, &root) }.unwrap();

    let cfg = Config::from_lookup(&Options::default(), &Default::default(), &root, |_| None);
    let ctx = Ctx {
        cfg,
        gh: github::client("tok").unwrap(),
        token: "tok".into(),
        gh_user: "me".into(),
    };
    let dest = &ctx.cfg.dest_dir;
    std::fs::create_dir_all(dest).unwrap();
    let cloned = sync::clone_repo(&ctx, &fork("app"), &mut Log::buffered());
    let app = dest.join("app");
    let head = git::rev_parse(&app, "HEAD");
    let upstream = git::rev_parse(&app, "upstream/main");
    let stored = std::fs::read_to_string(app.join(".git/config")).unwrap();
    let failed = sync::clone_repo(&ctx, &fork("orphan"), &mut Log::buffered());
    let left = std::fs::read_dir(dest).unwrap().count();
    std::fs::remove_dir_all(&root).unwrap();

    assert_eq!(cloned, Ok(()));
    assert_eq!((head.unwrap(), upstream.unwrap()), (ours, theirs));
    assert!(stored.contains("https://github.com/O/app"), "{stored}");
    assert!(!stored.contains("tok"), "the token was saved: {stored}");
    assert_eq!(failed, Err("O/orphan (clone)".into()));
    assert_eq!(left, 1, "a failed clone must leave nothing behind");
}
