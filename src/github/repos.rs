//! The configured apps and libraries, looked up via GraphQL.

use crate::config::Config;
use crate::repo::{RepoItem, RepoKind, validate};
use anyhow::{Result, anyhow, bail};
use octocrab::Octocrab;
use serde::Deserialize;
use serde_json::json;

const REPO_QUERY: &str = "
query($owner: String!, $name: String!) {
  repository(owner: $owner, name: $name) {
    nameWithOwner
    isFork
    isArchived
    viewerPermission
    defaultBranchRef { name }
    parent { nameWithOwner defaultBranchRef { name } }
  }
}";

/// Read here rather than by `Octocrab::graphql`, which drops the `type` of an error.
#[derive(Deserialize)]
struct Reply {
    data: Option<RepoData>,
    #[serde(default)]
    errors: Vec<QueryError>,
}

#[derive(Deserialize)]
struct QueryError {
    #[serde(rename = "type")]
    kind: Option<String>,
    message: String,
}

#[derive(Deserialize)]
struct RepoData {
    repository: Option<RepoNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RepoNode {
    name_with_owner: String,
    #[serde(default)]
    is_fork: bool,
    #[serde(default)]
    is_archived: bool,
    viewer_permission: Option<String>,
    default_branch_ref: Option<BranchRef>,
    parent: Option<Parent>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Parent {
    name_with_owner: String,
    default_branch_ref: Option<BranchRef>,
}

#[derive(Deserialize)]
struct BranchRef {
    name: String,
}

fn branch_name(branch: Option<BranchRef>) -> String {
    branch.map(|b| b.name).unwrap_or_default()
}

/// Classify a node; an unsafe name is an error.
fn classify(node: RepoNode, kind: RepoKind) -> Result<RepoItem> {
    let (is_fork, branch, parent) = match node.parent {
        Some(parent) => {
            let branch = if node.is_fork {
                parent.default_branch_ref
            } else {
                node.default_branch_ref
            };
            (node.is_fork, branch, parent.name_with_owner)
        }
        None => (false, node.default_branch_ref, String::new()),
    };
    let item = RepoItem {
        repo: node.name_with_owner,
        is_fork,
        archived: node.is_archived,
        permission: node.viewer_permission.unwrap_or_else(|| "NONE".into()),
        branch: branch_name(branch),
        parent,
        kind,
    };
    validate(&item).map_err(|reason| anyhow!("{}: {reason}", item.repo))?;
    Ok(item)
}

async fn read_repo(gh: &Octocrab, org: &str, name: &str, kind: RepoKind) -> Result<RepoItem> {
    let query = json!({
        "query": REPO_QUERY,
        "variables": { "owner": org, "name": name },
    });
    let reply: Reply = gh
        .post("/graphql", Some(&query))
        .await
        .map_err(|err| anyhow!("cannot read repo {org}/{name}: {err}"))?;
    let repository = reply.data.and_then(|data| data.repository);
    if let Some(QueryError { kind, message }) = reply.errors.first() {
        match kind.as_deref() {
            // A missing repo is this error beside a null `repository`.
            Some("NOT_FOUND") if repository.is_none() => {}
            Some("RATE_LIMITED") => bail!(
                "cannot read repo {org}/{name}: GitHub's rate limit was hit; run again later ({message})"
            ),
            _ => bail!("cannot read repo {org}/{name}: {message}"),
        }
    }
    match repository {
        Some(node) => classify(node, kind),
        None => bail!("repo {org}/{name} not found or not readable with this token."),
    }
}

/// The configured libraries, then apps, as repos of `cfg.fork_owner`.
pub async fn read_repos(gh: &Octocrab, cfg: &Config) -> Result<Vec<RepoItem>> {
    let libraries = cfg.libraries.iter().map(|n| (n, RepoKind::Library));
    let apps = cfg.apps.iter().map(|n| (n, RepoKind::App));
    let mut items = Vec::new();
    println!("Looking up repos in {}...", cfg.fork_owner);
    for (name, kind) in libraries.chain(apps) {
        items.push(read_repo(gh, &cfg.fork_owner, name, kind).await?);
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::FakeGitHub;
    use serde_json::{Value, json};

    fn parse(nodes: Value) -> Vec<RepoItem> {
        let nodes: Vec<RepoNode> = serde_json::from_value(nodes).unwrap();
        nodes
            .into_iter()
            .map(|n| classify(n, RepoKind::App).unwrap())
            .collect()
    }

    fn node(repo: &str, parent: &str, branch: &str) -> Value {
        json!({
            "nameWithOwner": repo, "isFork": true, "isArchived": false,
            "viewerPermission": "ADMIN", "defaultBranchRef": null,
            "parent": { "nameWithOwner": parent, "defaultBranchRef": { "name": branch } },
        })
    }

    #[test]
    fn fork_takes_branch_and_parent_from_parent() {
        let items = parse(json!([{
            "nameWithOwner": "Me/app", "isFork": true, "isArchived": false,
            "viewerPermission": "ADMIN",
            "defaultBranchRef": { "name": "mine" },
            "parent": { "nameWithOwner": "Up/app", "defaultBranchRef": { "name": "trunk" } },
        }]));
        assert_eq!(
            items,
            [RepoItem {
                repo: "Me/app".into(),
                is_fork: true,
                archived: false,
                permission: "ADMIN".into(),
                branch: "trunk".into(),
                parent: "Up/app".into(),
                kind: RepoKind::App,
            }]
        );
    }

    #[test]
    fn kind_is_carried_through() {
        let node: RepoNode = serde_json::from_value(node("Me/lib", "Up/lib", "main")).unwrap();
        assert_eq!(
            classify(node, RepoKind::Library).unwrap().kind,
            RepoKind::Library
        );
    }

    #[test]
    fn non_fork_uses_own_branch_and_null_permission_is_none() {
        let items = parse(json!([{
            "nameWithOwner": "Me/lib", "isFork": false, "isArchived": true,
            "viewerPermission": null,
            "defaultBranchRef": { "name": "main" }, "parent": null,
        }]));
        assert_eq!(items[0].branch, "main");
        assert_eq!(items[0].permission, "NONE");
        assert!(!items[0].is_fork && items[0].archived);
        assert_eq!(items[0].parent, "");
    }

    #[test]
    fn fork_without_parent_is_not_a_fork() {
        let items = parse(json!([{
            "nameWithOwner": "Me/x", "isFork": true, "isArchived": false,
            "viewerPermission": "READ", "defaultBranchRef": { "name": "main" }, "parent": null,
        }]));
        assert!(!items[0].is_fork);
        assert_eq!(items[0].branch, "main");
    }

    #[test]
    fn null_default_branch_is_empty() {
        let items = parse(json!([{
            "nameWithOwner": "Me/x", "isFork": true, "isArchived": false,
            "viewerPermission": "WRITE", "defaultBranchRef": null,
            "parent": { "nameWithOwner": "Up/x", "defaultBranchRef": null },
        }, {
            "nameWithOwner": "Me/y", "isFork": false, "isArchived": false,
            "viewerPermission": "WRITE", "defaultBranchRef": null, "parent": null,
        }]));
        assert_eq!(items[0].branch, "");
        assert_eq!(items[0].parent, "Up/x");
        assert_eq!(items[1].branch, "");
    }

    #[test]
    fn unsafe_names_are_errors() {
        let ok: RepoNode = serde_json::from_value(node("Me/ok", "Up/ok", "feat/x")).unwrap();
        assert!(classify(ok, RepoKind::App).is_ok());
        for (repo, parent, branch) in [
            ("Me/..", "Up/ok", "main"),
            ("../x", "Up/ok", "main"),
            ("Me/a b", "Up/ok", "main"),
            ("Me/a", "Up/../x", "main"),
            ("Me/a", "Up", "main"),
            ("Me/b", "Up/b", "a#b"),
            ("Me/b", "Up/b", "a?b"),
            ("Me/b", "Up/b", "a%2Fb"),
            ("Me/b", "Up/b", "a b"),
        ] {
            let n: RepoNode = serde_json::from_value(node(repo, parent, branch)).unwrap();
            assert!(
                classify(n, RepoKind::App).is_err(),
                "{repo} {parent} {branch}"
            );
        }
    }

    const GRAPHQL: &str = "POST /graphql";

    fn listed() -> Config {
        let mut cfg = crate::testing::config(std::path::Path::new("/nowhere"));
        cfg.fork_owner = "Me".into();
        cfg.apps = vec!["app".into()];
        cfg.libraries = vec!["lib".into()];
        cfg
    }

    fn found(name: &str) -> Value {
        let repository = node(&format!("Me/{name}"), &format!("Up/{name}"), "main");
        json!({ "data": { "repository": repository } })
    }

    #[tokio::test]
    async fn reads_libraries_before_apps() {
        let gh = FakeGitHub::start(&[(GRAPHQL, 200, found("lib")), (GRAPHQL, 200, found("app"))]);
        let items = read_repos(&gh.client, &listed()).await.unwrap();
        let read: Vec<_> = items.iter().map(|i| (i.name(), i.kind)).collect();
        assert_eq!(read, [("lib", RepoKind::Library), ("app", RepoKind::App)]);
        for (request, name) in gh.requests().iter().zip(["lib", "app"]) {
            let body: Value = serde_json::from_str(&request[GRAPHQL.len()..]).unwrap();
            assert_eq!(body["variables"], json!({ "owner": "Me", "name": name }));
        }
    }

    #[tokio::test]
    async fn missing_or_unreadable_repo_is_an_error() {
        let failed = |data: Value, kind: &str, message: &str| {
            let error = json!({ "type": kind, "path": ["repository"], "message": message });
            json!({ "data": data, "errors": [error] })
        };
        let unresolved = "Could not resolve to a Repository with the name 'Me/lib'.";
        let missing = failed(json!({ "repository": null }), "NOT_FOUND", unresolved);
        let limited = failed(Value::Null, "RATE_LIMITED", "API rate limit exceeded");
        let denied = failed(Value::Null, "FORBIDDEN", "no access");
        let not_found = "repo Me/lib not found or not readable with this token.";
        let rate_limit = "cannot read repo Me/lib: GitHub's rate limit was hit";
        for (reply, expected) in [
            (missing, not_found),
            (limited, rate_limit),
            (denied, "cannot read repo Me/lib: no access"),
        ] {
            let gh = FakeGitHub::start(&[(GRAPHQL, 200, reply)]);
            let err = read_repos(&gh.client, &listed()).await.unwrap_err();
            assert!(err.to_string().starts_with(expected), "{err}");
        }
    }
}
