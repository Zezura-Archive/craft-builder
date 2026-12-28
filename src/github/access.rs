//! Token, org and fork permission checks.

use crate::repo::{RepoItem, RepoKind};
use anyhow::{Result, anyhow, bail};
use octocrab::{FromResponse, Octocrab};
use serde_json::Value;

const REQUIRED_SCOPES: [&str; 3] = ["repo", "workflow", "read:org"];
const REFRESH_HINT: &str = "  gh auth refresh -h github.com -s repo,workflow,read:org";

/// `admin:org` and `write:org` also satisfy `read:org`.
fn missing_scopes(header: &str) -> Vec<&'static str> {
    let granted: Vec<&str> = header.split([',', ' ']).filter(|s| !s.is_empty()).collect();
    REQUIRED_SCOPES
        .into_iter()
        .filter(|&need| {
            !granted.iter().any(|&have| {
                have == need || (need == "read:org" && matches!(have, "admin:org" | "write:org"))
            })
        })
        .collect()
}

fn org_access_error(org: &str, user: &str, membership: &str) -> String {
    let advice = if membership.contains("OAuth App access restrictions") {
        "Approve GitHub CLI for the org (Settings -> Third-party access -> OAuth app policy), or re-authorize gh and grant the org:".to_owned()
    } else {
        format!(
            "Check you're a member of '{org}' (and `fork_owner` in the config is right), then re-authorize gh, granting the org:"
        )
    };
    format!("can't access org '{org}' as {user}:\n  {membership}\n{advice}\n{REFRESH_HINT}")
}

/// The authenticated user and the scopes the token reports.
async fn fetch_user(gh: &Octocrab) -> octocrab::Result<(Value, String)> {
    let response = octocrab::map_github_error(gh._get("/user").await?).await?;
    let scopes = response
        .headers()
        .get("x-oauth-scopes")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim()
        .to_owned();
    Ok((Value::from_response(response).await?, scopes))
}

/// Check the token's scopes and org membership; return the authenticated user's login.
pub async fn check_access(gh: &Octocrab, fork_owner: &str) -> Result<String> {
    let (user, scopes) = fetch_user(gh).await.map_err(|err| {
        anyhow!(
            "failed to look up the authenticated GitHub user: {:#}",
            anyhow::Error::from(err)
        )
    })?;
    let Some(login) = user["login"].as_str().filter(|l| !l.is_empty()) else {
        bail!("GitHub returned no login for the authenticated user.");
    };

    if scopes.is_empty() {
        eprintln!(
            "WARNING: gh's token reports no OAuth scopes (fine-grained or app token?); skipping the scope check."
        );
    } else {
        let missing = missing_scopes(&scopes);
        if !missing.is_empty() {
            bail!(
                "gh's token is missing scope(s): {}. Fix with:\n{REFRESH_HINT}",
                missing.join(" ")
            );
        }
    }

    if !fork_owner.eq_ignore_ascii_case(login) {
        let route = format!("/user/memberships/orgs/{fork_owner}");
        let membership: Value = match gh.get(route, None::<&()>).await {
            Ok(value) => value,
            Err(octocrab::Error::GitHub { source, .. }) => {
                let text = format!(
                    "gh: {} (HTTP {})",
                    source.message,
                    source.status_code.as_u16()
                );
                bail!(org_access_error(fork_owner, login, &text));
            }
            Err(err) => bail!(org_access_error(fork_owner, login, &err.to_string())),
        };
        let state = membership["state"].as_str().unwrap_or_default();
        if state != "active" {
            bail!(
                "your membership of '{fork_owner}' is '{state}', not active. Accept the invitation on GitHub first."
            );
        }
    }
    Ok(login.to_owned())
}

/// Forks in `items` must be writable by `gh_user`, and with `release` so must every app of `fork_owner`.
/// With `release`, also warns about forks not owned by `fork_owner`.
pub fn check_fork_write_access(
    items: &[RepoItem],
    gh_user: &str,
    fork_owner: &str,
    release: bool,
) -> Result<()> {
    let mut lacking = Vec::new();
    for item in items {
        let owned = item.is_owned_by(fork_owner);
        if release && item.is_fork && !owned {
            eprintln!(
                "WARNING: fork {} is not owned by {fork_owner}; it will be synced but not released.",
                item.repo
            );
        }
        let released = release && owned && item.kind == RepoKind::App;
        if (item.is_fork || released) && !item.can_write() {
            lacking.push(format!("\n  - {} ({})", item.repo, item.permission));
        }
    }
    if !lacking.is_empty() {
        bail!(
            "{gh_user} lacks write access to these repos (permission in brackets):{}\nGrant {gh_user} write access to them (or move them into {fork_owner}), or drop them from the config.",
            lacking.concat()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{FakeGitHub, Reply};
    use serde_json::json;

    fn fork(repo: &str, permission: &str) -> RepoItem {
        RepoItem {
            repo: repo.into(),
            is_fork: true,
            archived: false,
            permission: permission.into(),
            branch: "main".into(),
            parent: "Up/x".into(),
            kind: RepoKind::App,
        }
    }

    #[test]
    fn lists_forks_without_write_access() {
        let items = [
            fork("O/a", "WRITE"),
            fork("O/b", "READ"),
            fork("O/c", "NONE"),
        ];
        let err = check_fork_write_access(&items, "me", "O", false)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "me lacks write access to these repos (permission in brackets):\n  - O/b (READ)\n  - O/c (NONE)\nGrant me write access to them (or move them into O), or drop them from the config."
        );
        assert!(check_fork_write_access(&items[..1], "me", "O", true).is_ok());
    }

    #[test]
    fn released_apps_need_write_access_even_if_not_forks() {
        let mut app = fork("O/app", "READ");
        app.is_fork = false;
        let mut library = app.clone();
        library.kind = RepoKind::Library;
        let mut foreign = app.clone();
        foreign.repo = "Else/app".into();
        let check = |item: &RepoItem, release| {
            check_fork_write_access(std::slice::from_ref(item), "me", "O", release)
        };
        assert!(check(&app, true).is_err());
        assert!(check(&app, false).is_ok());
        assert!(check(&library, true).is_ok());
        assert!(check(&foreign, true).is_ok());
    }

    #[test]
    fn all_scopes_present() {
        assert!(missing_scopes("repo, workflow, read:org").is_empty());
        assert!(missing_scopes("repo,workflow,read:org,gist").is_empty());
    }

    #[test]
    fn admin_and_write_org_satisfy_read_org() {
        assert!(missing_scopes("repo, workflow, admin:org").is_empty());
        assert!(missing_scopes("repo workflow write:org").is_empty());
    }

    #[test]
    fn reports_missing_scopes_in_order() {
        assert_eq!(missing_scopes("gist"), ["repo", "workflow", "read:org"]);
        assert_eq!(missing_scopes("repo, read:org"), ["workflow"]);
    }

    #[test]
    fn org_error_depends_on_oauth_restrictions() {
        let plain = org_access_error("O", "me", "gh: Not Found (HTTP 404)");
        assert_eq!(
            plain,
            "can't access org 'O' as me:\n  gh: Not Found (HTTP 404)\nCheck you're a member of 'O' (and `fork_owner` in the config is right), then re-authorize gh, granting the org:\n  gh auth refresh -h github.com -s repo,workflow,read:org"
        );
        let restricted = org_access_error("O", "me", "OAuth App access restrictions");
        assert!(restricted.contains("Approve GitHub CLI for the org"));
    }

    const SCOPES: &str = "repo, workflow, read:org";
    const MEMBERSHIP: &str = "GET /user/memberships/orgs/O";

    fn user() -> Reply<'static> {
        ("GET /user", 200, json!({ "login": "Me" }))
    }

    async fn access(gh: &FakeGitHub, owner: &str) -> Result<String, String> {
        check_access(&gh.client, owner)
            .await
            .map_err(|e| e.to_string())
    }

    #[tokio::test]
    async fn own_account_needs_no_membership() {
        let gh = FakeGitHub::with_scopes(SCOPES, &[user()]);
        assert_eq!(access(&gh, "mE").await, Ok("Me".into()));
        assert_eq!(gh.requests(), ["GET /user"]);
    }

    #[tokio::test]
    async fn org_membership_must_be_active() {
        let member = |state| (MEMBERSHIP, 200, json!({ "state": state }));
        let gh = FakeGitHub::with_scopes(SCOPES, &[user(), member("active")]);
        assert_eq!(access(&gh, "O").await, Ok("Me".into()));
        let gh = FakeGitHub::with_scopes(SCOPES, &[user(), member("pending")]);
        let err = access(&gh, "O").await.unwrap_err();
        assert!(err.contains("'pending', not active"), "{err}");
    }

    #[tokio::test]
    async fn unreadable_membership_is_an_org_access_error() {
        let denied = (MEMBERSHIP, 403, json!({ "message": "restricted" }));
        let gh = FakeGitHub::with_scopes(SCOPES, &[user(), denied]);
        let err = access(&gh, "O").await.unwrap_err();
        let expected = "can't access org 'O' as Me:\n  gh: restricted (HTTP 403)";
        assert!(err.starts_with(expected), "{err}");
    }

    #[tokio::test]
    async fn missing_scope_stops_before_the_membership_check() {
        let gh = FakeGitHub::with_scopes("repo, read:org", &[user()]);
        let err = access(&gh, "O").await.unwrap_err();
        assert!(err.contains("missing scope(s): workflow"), "{err}");
        assert_eq!(gh.requests(), ["GET /user"]);
    }

    #[tokio::test]
    async fn token_without_reported_scopes_skips_the_scope_check() {
        let gh = FakeGitHub::start(&[user()]);
        assert_eq!(access(&gh, "Me").await, Ok("Me".into()));
    }

    #[tokio::test]
    async fn rejected_token_or_missing_login_is_an_error() {
        let bad = ("GET /user", 401, json!({ "message": "Bad credentials" }));
        let err = access(&FakeGitHub::start(&[bad]), "O").await.unwrap_err();
        assert!(err.contains("Bad credentials"), "{err}");
        let nameless = ("GET /user", 200, json!({ "login": null }));
        let err = access(&FakeGitHub::start(&[nameless]), "O")
            .await
            .unwrap_err();
        assert!(err.contains("no login"), "{err}");
    }
}
