//! Fork sync on GitHub (`gh repo sync` equivalent).

use crate::repo::RepoItem;
use anyhow::{Context, Result, bail};
use octocrab::Octocrab;
use regex::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;

#[derive(Debug, PartialEq, Eq)]
enum MergeFailure {
    MissingWorkflowScope,
    UpdateRef,
    Other,
}

fn classify_merge_failure(status: u16, message: &str) -> MergeFailure {
    if !matches!(status, 409 | 422) {
        return MergeFailure::Other;
    }
    static WORKFLOW: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"refusing to allow.*without `?workflows?`? (scope|permission)")
            .expect("valid regex")
    });
    if WORKFLOW.is_match(message) {
        MergeFailure::MissingWorkflowScope
    } else {
        MergeFailure::UpdateRef
    }
}

fn api_error(err: &octocrab::Error) -> Option<(u16, &str)> {
    match err {
        octocrab::Error::GitHub { source, .. } => {
            Some((source.status_code.as_u16(), source.message.as_str()))
        }
        _ => None,
    }
}

pub fn diverged_error(branch: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "can't sync because there are diverging changes; you can use `--force` to overwrite the {branch} branch"
    )
}

/// Explain a failed ref update (message of `gh repo sync`).
fn ref_update_error(message: &str, repo: &str, branch: &str) -> anyhow::Error {
    if message.contains("Update is not a fast forward") {
        diverged_error(branch)
    } else if message.contains("Reference does not exist") {
        anyhow::anyhow!("{branch} branch does not exist on {repo} repository")
    } else {
        anyhow::anyhow!("{message}")
    }
}

/// How the fork's branch compares with its parent's: `identical`, `ahead`, `behind`, or `diverged`
/// when each has commits the other lacks.
pub async fn compare_with_parent(gh: &Octocrab, item: &RepoItem) -> Result<String> {
    let (fork, parent, branch) = (&item.repo, &item.parent, &item.branch);
    let upstream = parent.split_once('/').map_or("", |(owner, _)| owner);
    let route = format!(
        "/repos/{fork}/compare/{upstream}:{branch}...{}:{branch}",
        item.owner()
    );
    match gh.get::<Value, _, ()>(route, None).await {
        Ok(comparison) => comparison["status"]
            .as_str()
            .map(str::to_owned)
            .with_context(|| format!("no status comparing {fork} with {parent}")),
        Err(err) => match api_error(&err) {
            // Unrelated histories, as after the parent rewrote its branch.
            Some((404, message)) if message.starts_with("No common ancestor") => {
                Ok("diverged".into())
            }
            _ => Err(err).with_context(|| format!("failed to compare {fork} with {parent}")),
        },
    }
}

/// Update the fork's default branch from its parent, like `gh repo sync --branch B [--force]`.
/// Precondition: `item.is_fork` and a non-empty `item.branch`.
pub async fn sync_fork(gh: &Octocrab, item: &RepoItem, force: bool) -> Result<()> {
    let (fork, branch) = (&item.repo, &item.branch);
    // Checked first: `merge-upstream` can add a merge commit to a diverged fork instead of refusing.
    if compare_with_parent(gh, item).await? == "diverged" {
        if !force {
            return Err(diverged_error(branch));
        }
        return update_ref(gh, item, force).await;
    }
    let err = match gh
        .repos(item.owner(), item.name())
        .merge_upstream(branch)
        .await
    {
        Ok(_) => return Ok(()),
        Err(err) => err,
    };
    let Some((status, message)) = api_error(&err) else {
        return Err(err.into());
    };
    match classify_merge_failure(status, message) {
        MergeFailure::MissingWorkflowScope => bail!(
            "couldn't sync {fork}: the token lacks the `workflow` scope; run `gh auth refresh -h github.com -s workflow`"
        ),
        MergeFailure::Other => Err(err.into()),
        MergeFailure::UpdateRef => update_ref(gh, item, force).await,
    }
}

/// Points the fork's branch at the head of the parent's.
async fn update_ref(gh: &Octocrab, item: &RepoItem, force: bool) -> Result<()> {
    let (fork, parent, branch) = (&item.repo, &item.parent, &item.branch);
    let head: Value = gh
        .get(
            format!("/repos/{parent}/git/ref/heads/{branch}"),
            None::<&()>,
        )
        .await
        .with_context(|| format!("failed to read {branch} of {parent}"))?;
    let sha = head["object"]["sha"]
        .as_str()
        .with_context(|| format!("no sha for {branch} of {parent}"))?;
    let patched: octocrab::Result<Value> = gh
        .patch(
            format!("/repos/{fork}/git/refs/heads/{branch}"),
            Some(&json!({ "sha": sha, "force": force })),
        )
        .await;
    match patched {
        Ok(_) => Ok(()),
        Err(err) => match api_error(&err) {
            Some((_, message)) => Err(ref_update_error(message, fork, branch)),
            None => Err(err.into()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{self, FakeGitHub};

    #[test]
    fn conflict_and_unprocessable_fall_back_to_ref_update() {
        for status in [409, 422] {
            assert_eq!(
                classify_merge_failure(status, "There are merge conflicts"),
                MergeFailure::UpdateRef
            );
        }
    }

    #[test]
    fn workflow_scope_error_is_detected() {
        for msg in [
            "refusing to allow an OAuth App to create or update workflow `x.yml` without `workflow` scope",
            "refusing to allow a Personal Access Token to create or update workflow `x.yml` without workflow permission",
        ] {
            assert_eq!(
                classify_merge_failure(422, msg),
                MergeFailure::MissingWorkflowScope
            );
        }
    }

    #[test]
    fn other_statuses_are_returned() {
        assert_eq!(
            classify_merge_failure(404, "Not Found"),
            MergeFailure::Other
        );
        assert_eq!(classify_merge_failure(500, ""), MergeFailure::Other);
    }

    #[test]
    fn ref_update_errors_are_mapped() {
        let e = |m| ref_update_error(m, "O/r", "main").to_string();
        assert!(e("Update is not a fast forward").contains("diverging changes"));
        assert_eq!(
            e("Reference does not exist"),
            "main branch does not exist on O/r repository"
        );
        assert_eq!(e("Bad credentials"), "Bad credentials");
    }

    const COMPARE: &str = "GET /repos/O/r/compare/Up:main...O:main";
    const MERGE: &str = "POST /repos/O/r/merge-upstream";
    const PARENT_HEAD: &str = "GET /repos/Up/r/git/ref/heads/main";
    const UPDATE: &str = "PATCH /repos/O/r/git/refs/heads/main";

    fn failure(message: &str) -> serde_json::Value {
        json!({ "message": message })
    }

    async fn sync(gh: &FakeGitHub, force: bool) -> Result<(), String> {
        sync_fork(&gh.client, &testing::fork("r"), force)
            .await
            .map_err(|e| format!("{e:#}"))
    }

    #[tokio::test]
    async fn merging_upstream_is_enough_when_it_works() {
        let gh = FakeGitHub::start(&[(MERGE, 200, json!({ "merge_type": "fast-forward" }))]);
        assert_eq!(sync(&gh, true).await, Ok(()));
        assert_eq!(gh.requests(), [format!(r#"{MERGE} {{"branch":"main"}}"#)]);
    }

    #[tokio::test]
    async fn conflict_moves_the_branch_to_the_parents_head() {
        for force in [false, true] {
            let gh = FakeGitHub::start(&[
                (MERGE, 409, failure("There are merge conflicts")),
                (PARENT_HEAD, 200, json!({ "object": { "sha": "abc" } })),
                (UPDATE, 200, json!({})),
            ]);
            assert_eq!(sync(&gh, force).await, Ok(()));
            let body = json!({ "sha": "abc", "force": force });
            assert_eq!(gh.requests()[2], format!("{UPDATE} {body}"));
        }
    }

    #[tokio::test]
    async fn diverged_fork_is_reported() {
        let gh = FakeGitHub::start(&[
            (MERGE, 422, failure("conflict")),
            (PARENT_HEAD, 200, json!({ "object": { "sha": "abc" } })),
            (UPDATE, 422, failure("Update is not a fast forward")),
        ]);
        let err = sync(&gh, false).await.unwrap_err();
        assert!(err.contains("diverging changes"), "{err}");
    }

    fn compared(status: &str) -> testing::Reply<'static> {
        (COMPARE, 200, json!({ "status": status }))
    }

    #[tokio::test]
    async fn diverged_fork_is_never_merged() {
        let gh = FakeGitHub::start(&[compared("diverged")]);
        let err = sync(&gh, false).await.unwrap_err();
        assert!(err.contains("diverging changes"), "{err}");
        assert_eq!(gh.requests(), [COMPARE]);

        let unrelated = failure("No common ancestor between Up:main and O:main.");
        for comparison in [compared("diverged"), (COMPARE, 404, unrelated)] {
            let gh = FakeGitHub::start(&[
                comparison,
                (PARENT_HEAD, 200, json!({ "object": { "sha": "abc" } })),
                (UPDATE, 200, json!({})),
            ]);
            assert_eq!(sync(&gh, true).await, Ok(()));
            let body = json!({ "sha": "abc", "force": true });
            assert_eq!(gh.requests()[2], format!("{UPDATE} {body}"));
        }
    }

    #[tokio::test]
    async fn fork_that_is_only_ahead_is_left_to_the_merge() {
        let gh = FakeGitHub::start(&[
            compared("ahead"),
            (MERGE, 200, json!({ "merge_type": "none" })),
        ]);
        assert_eq!(sync(&gh, true).await, Ok(()));
        assert_eq!(gh.requests().len(), 2);
    }

    #[tokio::test]
    async fn failed_comparison_changes_nothing() {
        let gh = FakeGitHub::start(&[(COMPARE, 404, failure("Not Found"))]);
        let err = sync(&gh, true).await.unwrap_err();
        assert!(err.contains("failed to compare O/r with Up/r"), "{err}");
        assert_eq!(gh.requests(), [COMPARE]);
    }

    #[tokio::test]
    async fn parent_without_a_sha_leaves_the_fork_alone() {
        let gh = FakeGitHub::start(&[
            (MERGE, 409, failure("conflict")),
            (PARENT_HEAD, 200, json!({})),
        ]);
        let err = sync(&gh, true).await.unwrap_err();
        assert!(err.contains("no sha for main of Up/r"), "{err}");
        assert_eq!(gh.requests().len(), 2);
    }

    #[tokio::test]
    async fn other_failures_never_touch_the_branch() {
        let no_scope = "refusing to allow an OAuth App to create or update workflow \
                        `.github/workflows/x.yml` without `workflow` scope";
        for (status, message, expected) in [
            (422, no_scope, "lacks the `workflow` scope"),
            (404, "Not Found", "Not Found"),
        ] {
            let gh = FakeGitHub::start(&[(MERGE, status, failure(message))]);
            let err = sync(&gh, true).await.unwrap_err();
            assert!(err.contains(expected), "{err}");
            assert_eq!(gh.requests().len(), 1);
        }
    }
}
