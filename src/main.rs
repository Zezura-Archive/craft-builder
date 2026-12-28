use anyhow::{Result, ensure};
use craft_builder::build::target::{Asset, Staging};
use craft_builder::build::{self, deps};
use craft_builder::clean::Trigger;
use craft_builder::cli::{Mode, Options};
use craft_builder::config::Config;
use craft_builder::context::Ctx;
use craft_builder::git;
use craft_builder::gitenv::GitEnv;
use craft_builder::github::release::Snapshot;
use craft_builder::github::{self, access, release, repos};
use craft_builder::repo::{self, RepoItem, RepoKind};
use craft_builder::report::{self, Failures, Log};
use craft_builder::sync::Step;
use craft_builder::{clean, lock, preview, token, tools};
use std::process::ExitCode;
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

fn main() -> ExitCode {
    hide_environment();
    if let Err(err) = git::set_network_timeouts() {
        eprintln!("Error: {err:#}");
        return ExitCode::FAILURE;
    }
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("Error: can't start the async runtime: {err}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run()) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("Error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

/// Makes `/proc/<pid>/environ` unreadable to other processes, so a build script can't read a
/// token that came from `GH_TOKEN` or `GITHUB_TOKEN` there. Builds aren't sandboxed, so this closes
/// only the easiest way to the token. Children are unaffected: `execve` resets
/// the flag.
fn hide_environment() {
    // SAFETY: `prctl(PR_SET_DUMPABLE, 0)` takes only integer arguments and touches no memory.
    let failed = unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0;
    if failed {
        eprintln!(
            "WARNING: can't make this process non-dumpable: {}; the token stays readable to builds.",
            std::io::Error::last_os_error()
        );
    }
}

async fn run() -> Result<ExitCode> {
    report::exit_on_signal()?;
    let opts = Options::parse();
    let mut cfg = Config::from_env(&opts)?;
    if opts.mode == Mode::Clean {
        let _lock = cfg
            .cache_root
            .exists()
            .then(|| lock::acquire(&cfg.cache_root))
            .transpose()?;
        return Ok(if clean::run(&cfg, Trigger::Flag) {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }

    cfg.ensure_repos_listed()?;
    tools::require_commands(&cfg)?;
    let token = token::resolve()?;
    let gh = github::client(&token)?;
    let gh_user = access::check_access(&gh, &cfg.fork_owner).await?;
    let _lock = if opts.dry_run {
        None
    } else {
        let lock = lock::acquire(&cfg.cache_root)?;
        lock::remove_leftovers(&cfg.cache_root)?;
        cfg.prepare_dirs()?;
        Some(lock)
    };

    let all_items = repos::read_repos(&gh, &cfg).await?;
    let libraries = of_kind(&all_items, RepoKind::Library);
    let apps = if cfg.only.is_empty() {
        of_kind(&all_items, RepoKind::App)
    } else {
        let selected = repo::select_only(&all_items, &cfg.only)?;
        println!("Selected {} of them with --only.", selected.len());
        selected
    };
    let items: Vec<RepoItem> = libraries.iter().chain(&apps).cloned().collect();
    repo::ensure_unique_names(&items)?;
    println!(
        "{} {} repo(s) into {}",
        if opts.dry_run {
            "Dry run: syncing"
        } else {
            "Syncing"
        },
        items.len(),
        cfg.dest_dir.display()
    );
    if items.is_empty() {
        println!("Nothing to do.");
        return Ok(ExitCode::SUCCESS);
    }
    access::check_fork_write_access(&items, &gh_user, &cfg.fork_owner, cfg.release)?;

    let ctx = Arc::new(Ctx {
        cfg,
        gh,
        token,
        gh_user,
    });
    if opts.dry_run {
        return Ok(preview::run(&ctx, &items).await);
    }
    let mut failures = Failures::new();

    let mut cloned = step_phase(&ctx, Step::Clone, &libraries, &mut failures).await;
    cloned.extend(step_phase(&ctx, Step::Clone, &apps, &mut failures).await);
    let mut synced = step_phase(
        &ctx,
        Step::Sync,
        &of_kind(&cloned, RepoKind::Library),
        &mut failures,
    )
    .await;
    synced.extend(
        step_phase(
            &ctx,
            Step::Sync,
            &of_kind(&cloned, RepoKind::App),
            &mut failures,
        )
        .await,
    );

    let env = GitEnv::new(&ctx.cfg, &ctx.token);
    if ctx.cfg.build {
        build_phase(&ctx, &env, &all_items, items.len(), &synced, &mut failures).await;
        report::sccache_stats(&ctx.cfg);
    }

    if ctx.cfg.release {
        if !failures.is_empty() {
            println!("Keeping the build caches for the next run, because something failed.");
        } else if ctx.cfg.keep_cache {
            println!("Keeping the build caches, as --keep-cache asks.");
        } else if !clean::run(&ctx.cfg, Trigger::AfterRelease) {
            failures.push("cleanup".into());
        }
    }

    Ok(report::summary(&ctx.cfg, items.len(), &failures))
}

fn of_kind(items: &[RepoItem], kind: RepoKind) -> Vec<RepoItem> {
    items.iter().filter(|i| i.kind == kind).cloned().collect()
}

/// Run `step` on every repo (`-j` at a time); returns the successes in list order.
async fn step_phase(
    ctx: &Arc<Ctx>,
    step: Step,
    items: &[RepoItem],
    failures: &mut Failures,
) -> Vec<RepoItem> {
    let mut results: Vec<Result<(), String>> = Vec::with_capacity(items.len());
    if ctx.cfg.jobs == 1 {
        for item in items {
            let mut log = Log::live();
            log.header(&item.repo);
            results.push(step.run(ctx, item, &mut log).await);
        }
    } else {
        println!(
            "Running {} up to {} repos at a time; each repo's output appears when it finishes.",
            step.name(),
            ctx.cfg.jobs
        );
        let permits = Arc::new(Semaphore::new(ctx.cfg.jobs));
        let mut tasks = JoinSet::new();
        for (i, item) in items.iter().cloned().enumerate() {
            let (ctx, permits) = (Arc::clone(ctx), Arc::clone(&permits));
            tasks.spawn(async move {
                let _permit = permits
                    .acquire_owned()
                    .await
                    .expect("semaphore is never closed");
                let mut log = Log::buffered();
                log.header(&item.repo);
                let result = step.run(&ctx, &item, &mut log).await;
                report::print_block(&log.into_buffer());
                (i, result)
            });
        }
        let mut slots: Vec<Option<Result<(), String>>> = vec![None; items.len()];
        while let Some(joined) = tasks.join_next().await {
            if let Ok((i, result)) = joined {
                slots[i] = Some(result);
            }
        }
        results.extend(slots.into_iter().zip(items).map(|(slot, item)| {
            slot.unwrap_or_else(|| Err(format!("{} ({}: aborted)", item.repo, step.name())))
        }));
    }

    let mut synced = Vec::new();
    for (item, result) in items.iter().zip(results) {
        match result {
            Ok(()) => synced.push(item.clone()),
            Err(failure) => failures.push(failure),
        }
    }
    synced
}

/// Find where git dependencies come from, then build each synced app serially.
/// With release enabled, each built app owned by `fork_owner` is released in the
/// background (one release at a time) while the next app builds; an app whose commit is already
/// released isn't built. A release's output is printed in one piece as soon as it ends, even during
/// a build, so an interrupted run still shows it.
async fn build_phase(
    ctx: &Arc<Ctx>,
    env: &GitEnv,
    all_items: &[RepoItem],
    selected: usize,
    synced: &[RepoItem],
    failures: &mut Failures,
) {
    let mut log = Log::live();
    if !synced.is_empty() {
        log.out("");
        log.out(format!(
            "Synced {} of {selected} repo(s); building...",
            synced.len()
        ));
    }
    let sources = deps::find_sources(all_items, &ctx.cfg.dest_dir, &mut log);

    let staging = match ctx
        .cfg
        .release
        .then(|| Staging::create(&ctx.cfg.cache_root))
        .transpose()
    {
        Ok(staging) => staging,
        Err(err) => {
            log.err(format!("Error: {err:#}"));
            log.err(
                "WARNING: can't create the staging directory for the built assets; not releasing.",
            );
            failures.push("release (staging directory)".into());
            None
        }
    };
    let one_at_a_time = Arc::new(Semaphore::new(1));
    let mut releases = JoinSet::new();
    let mut released: Vec<Option<bool>> = vec![None; synced.len()];
    for (i, item) in synced.iter().enumerate() {
        if item.kind != RepoKind::App {
            continue;
        }
        log.header(format_args!("build {}", item.repo));
        let releasing = staging.is_some() && item.is_owned_by(&ctx.cfg.fork_owner);
        let before = releasing.then(|| snapshot(ctx, env, item));
        if let Some(Ok(source)) = &before {
            match release::is_released(&ctx.gh, item, source).await {
                Ok(true) => {
                    log.out(format!(
                        "Not building {}: {} is already released from {}.",
                        item.repo,
                        source.tag(),
                        source.sha
                    ));
                    continue;
                }
                Ok(false) => {}
                Err(err) => {
                    log.err(format!("Error: {err:#}"));
                    log.err(format!(
                        "WARNING: can't tell if {} is already released; building it.",
                        item.repo
                    ));
                }
            }
        }
        let outcome = tokio::task::block_in_place(|| {
            build::build_repo(&ctx.cfg, env, &sources, item, &mut log)
        });
        failures.extend(outcome.failures);
        let Some(staging) = staging.as_ref().filter(|_| outcome.releasable) else {
            continue;
        };
        if let Some(before) = before {
            released[i] = Some(false);
            // Stage now: the next build shares the target dir and could replace these files.
            let staged = before
                .and_then(|source| unchanged(source, snapshot(ctx, env, item)?))
                .and_then(|source| Ok((source, staging.stage(&ctx.cfg.build_dir, item.name())?)));
            match staged {
                Ok((source, assets)) => {
                    releases.spawn(release_task(
                        (i, item.clone()),
                        source,
                        assets,
                        Arc::clone(ctx),
                        Arc::clone(&one_at_a_time),
                    ));
                }
                Err(err) => {
                    log.err(format!("Error: {err:#}"));
                    log.err(format!("WARNING: not releasing {}.", item.repo));
                }
            }
        } else {
            log.out("");
            log.out(format!(
                "Not releasing {}: owned by {}, not {}.",
                item.repo,
                item.owner(),
                ctx.cfg.fork_owner
            ));
        }
    }

    failures.extend(failed_releases(releases, released, synced).await);
}

/// Waits for the `releases`; returns a failure for each item of `synced` whose release was due
/// (`Some` in `released`) but didn't succeed.
async fn failed_releases(
    mut releases: JoinSet<(usize, bool)>,
    mut released: Vec<Option<bool>>,
    synced: &[RepoItem],
) -> Failures {
    while let Some(joined) = releases.join_next().await {
        // A panicked task stays failed.
        if let Ok((i, ok)) = joined {
            released[i] = Some(ok);
        }
    }
    synced
        .iter()
        .zip(released)
        .filter(|(_, state)| *state == Some(false))
        .map(|(item, _)| format!("{} (release)", item.repo))
        .collect()
}

fn snapshot(ctx: &Ctx, env: &GitEnv, item: &RepoItem) -> Result<Snapshot> {
    let dir = item.dest(&ctx.cfg.dest_dir);
    tokio::task::block_in_place(|| release::snapshot(&dir, env, item))
}

/// The source to release a build as: the one it started from, if the clone still holds it.
fn unchanged(before: Snapshot, after: Snapshot) -> Result<Snapshot> {
    ensure!(
        before == after,
        "the clone moved from {} to {} during the build.",
        before.sha,
        after.sha
    );
    Ok(before)
}

/// Releases one app; returns its index in the synced list and whether that worked.
async fn release_task(
    (i, item): (usize, RepoItem),
    source: Snapshot,
    assets: Vec<Asset>,
    ctx: Arc<Ctx>,
    one_at_a_time: Arc<Semaphore>,
) -> (usize, bool) {
    let _permit = one_at_a_time
        .acquire_owned()
        .await
        .expect("semaphore is never closed");
    let mut log = Log::buffered();
    log.header(format_args!("release {}", item.repo));
    let ok = match release::release_repo(&ctx, &item, &source, &assets, &mut log).await {
        Ok(()) => true,
        Err(err) => {
            log.err(format!("Error: {err:#}"));
            log.err(format!("WARNING: failed to release {}", item.repo));
            false
        }
    };
    report::print_block(&log.into_buffer());
    (i, ok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// Cloning an item without a default branch fails; one with a clone already is a success.
    fn item(name: &str, branch: &str) -> RepoItem {
        RepoItem {
            repo: format!("O/{name}"),
            is_fork: false,
            archived: false,
            permission: "ADMIN".into(),
            branch: branch.into(),
            parent: String::new(),
            kind: RepoKind::App,
        }
    }

    async fn clone_all(dest: &Path, jobs: usize, items: &[RepoItem]) -> (Vec<RepoItem>, Failures) {
        let opts = Options::default();
        let mut cfg = Config::from_lookup(&opts, &Default::default(), dest, |_| None);
        cfg.dest_dir = dest.to_owned();
        cfg.jobs = jobs;
        let ctx = Arc::new(Ctx {
            cfg,
            gh: github::client("tok").unwrap(),
            token: "tok".into(),
            gh_user: "me".into(),
        });
        let mut failures = Failures::new();
        let done = step_phase(&ctx, Step::Clone, items, &mut failures).await;
        (done, failures)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn phase_keeps_list_order_and_records_failures() {
        let dest = std::env::temp_dir().join(format!("craft-builder-main-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dest);
        for name in ["a", "c"] {
            let clone = git2::Repository::init(dest.join(name)).unwrap();
            let url = format!("https://github.com/O/{name}");
            clone.remote("origin", &url).unwrap();
        }
        let items = [item("a", "x"), item("b", ""), item("c", "x"), item("d", "")];
        let serial = clone_all(&dest, 1, &items).await;
        let parallel = clone_all(&dest, 3, &items).await;
        std::fs::remove_dir_all(&dest).unwrap();
        for (done, failures) in [serial, parallel] {
            assert_eq!(done, [items[0].clone(), items[2].clone()]);
            let expected = ["O/b (no default branch)", "O/d (no default branch)"];
            assert_eq!(failures, expected);
        }
    }

    #[tokio::test]
    async fn every_release_that_did_not_succeed_is_a_failure() {
        let synced = ["ok", "failed", "panicked", "unstaged", "not-due"].map(|n| item(n, "main"));
        let mut releases = JoinSet::new();
        releases.spawn(async { (0, true) });
        releases.spawn(async { (1, false) });
        releases.spawn(async { panic!("expected by this test") });
        let due = vec![Some(false), Some(false), Some(false), Some(false), None];
        assert_eq!(
            failed_releases(releases, due, &synced).await,
            ["failed", "panicked", "unstaged"].map(|n| format!("O/{n} (release)"))
        );
    }
}
