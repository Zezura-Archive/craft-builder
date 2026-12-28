//! Release a built app.

use crate::build::kind::read_metadata;
use crate::build::target::{Asset, asset_names, read_staged};
use crate::context::Ctx;
use crate::git::{rev_parse, uncommitted_paths};
use crate::gitenv::GitEnv;
use crate::github::Clients;
use crate::repo::RepoItem;
use crate::report::Log;
use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use octocrab::Octocrab;
use octocrab::models::AssetId;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::Path;

const RELEASES_PER_PAGE: usize = 100;
const MAX_RELEASES: usize = 1000;

/// Asset with the checksums of the others, in the format `sha256sum --check` reads.
const CHECKSUMS: &str = "SHA256SUMS";

fn release_notes(name: &str, version: &str, branch: &str, sha: &str) -> String {
    format!(
        "Automated build of `{name}` {version} from {branch}@{sha}.\n\n\
         - `{name}-linux-x86_64`: x86_64-unknown-linux-gnu, glibc 2.35\n\
         - `{name}-windows-x86_64.exe`: x86_64-pc-windows-msvc\n\
         - `{CHECKSUMS}`: checksums, for `sha256sum --check --ignore-missing {CHECKSUMS}`"
    )
}

#[derive(Debug, PartialEq, Eq)]
enum Target {
    Commit(String),
    Tag(String),
}

fn target_of(response: &Value) -> Result<Target> {
    let object = &response["object"];
    let sha = object["sha"].as_str().context("ref response has no sha")?;
    Ok(match object["type"].as_str() {
        Some("tag") => Target::Tag(sha.to_owned()),
        _ => Target::Commit(sha.to_owned()),
    })
}

fn is_not_found(err: &octocrab::Error) -> bool {
    matches!(err, octocrab::Error::GitHub { source, .. } if source.status_code.as_u16() == 404)
}

/// Every release of `repo` tagged `tag`, draft or published, newest first.
async fn find_releases(gh: &Octocrab, repo: &str, tag: &str) -> Result<Vec<Value>> {
    let mut found = Vec::new();
    for page in 1..=MAX_RELEASES / RELEASES_PER_PAGE {
        let batch: Vec<Value> = gh
            .get(
                format!("/repos/{repo}/releases"),
                Some(&[("per_page", RELEASES_PER_PAGE), ("page", page)]),
            )
            .await?;
        let last = batch.len() < RELEASES_PER_PAGE;
        found.extend(batch.into_iter().filter(|r| r["tag_name"] == tag));
        if last {
            return Ok(found);
        }
    }
    ensure!(
        !found.is_empty(),
        "{tag} is not among the newest {MAX_RELEASES} releases of {repo}; can't tell if it exists."
    );
    Ok(found)
}

/// The release to use out of those sharing a tag (newest first): the published one, else the newest draft.
/// Also the ids of the other drafts, left by a create request that succeeded but was seen to fail.
fn pick_release(mut releases: Vec<Value>) -> (Option<Value>, Vec<u64>) {
    let keep = releases
        .iter()
        .position(|r| r["draft"] == false)
        .or_else(|| (!releases.is_empty()).then_some(0));
    let kept = keep.map(|i| releases.remove(i));
    let extra_drafts = releases
        .iter()
        .filter(|r| r["draft"] == true)
        .filter_map(|r| r["id"].as_u64())
        .collect();
    (kept, extra_drafts)
}

/// Commit sha the remote tag points at (annotated tags peeled), `None` if absent.
async fn remote_tag_commit(gh: &Octocrab, repo: &str, tag: &str) -> Result<Option<String>> {
    let mut response: Value = match gh
        .get(format!("/repos/{repo}/git/ref/tags/{tag}"), None::<&()>)
        .await
    {
        Ok(response) => response,
        Err(err) if is_not_found(&err) => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    loop {
        match target_of(&response)? {
            Target::Commit(sha) => return Ok(Some(sha)),
            Target::Tag(sha) => {
                response = gh
                    .get(format!("/repos/{repo}/git/tags/{sha}"), None::<&()>)
                    .await?;
            }
        }
    }
}

async fn delete(gh: &Octocrab, route: String) -> Result<()> {
    let response = gh._delete(route, None::<&()>).await?;
    octocrab::map_github_error(response).await?;
    Ok(())
}

fn release_assets(release: &Value) -> &[Value] {
    release["assets"].as_array().map_or(&[][..], Vec::as_slice)
}

fn expected_assets(name: &str) -> [String; 3] {
    let [linux, windows] = asset_names(name);
    [linux, windows, CHECKSUMS.into()]
}

/// What `release_repo` has to do for a tag, given what GitHub already holds.
#[derive(Debug, PartialEq)]
enum Action {
    Create,
    /// Repair or refresh this existing release in place.
    Update(Value),
    Skip,
}

/// Name an asset is uploaded under until it replaces the live one.
fn pending_name(name: &str) -> String {
    format!("{name}.new")
}

/// A release is done only when it is published, carries every expected asset fully uploaded and no
/// pending one, and its tag points at the commit being released.
fn plan(release: Option<Value>, expected: &[String], tag_sha: Option<&str>, sha: &str) -> Action {
    let Some(release) = release else {
        return Action::Create;
    };
    let assets = release_assets(&release);
    let done = |name: &String| {
        assets
            .iter()
            .any(|a| a["name"] == name.as_str() && a["state"] == "uploaded")
            && !assets.iter().any(|a| a["name"] == pending_name(name))
    };
    if release["draft"] == false && tag_sha == Some(sha) && expected.iter().all(done) {
        Action::Skip
    } else {
        Action::Update(release)
    }
}

/// Replaces the assets of release `id` (`existing` lists its current ones). The live ones are touched
/// only once every new one is uploaded under its [`pending_name`].
async fn upload_assets(
    gh: &Clients,
    item: &RepoItem,
    id: u64,
    existing: &[Value],
    assets: &[Asset],
) -> Result<()> {
    let mut uploaded = Vec::new();
    let mut checksums = String::new();
    for (name, file) in assets {
        // Read one at a time, so only one is in memory.
        let data = tokio::task::block_in_place(|| read_staged(file))
            .with_context(|| format!("can't read the staged {name}"))?;
        checksums += &format!("{:x}  {name}\n", Sha256::digest(&data));
        let asset_id = upload_pending(gh, item, id, existing, name, data).await?;
        uploaded.push((name.as_str(), asset_id));
    }
    let asset_id = upload_pending(gh, item, id, existing, CHECKSUMS, checksums.into()).await?;
    uploaded.push((CHECKSUMS, asset_id));

    for (name, asset_id) in uploaded {
        delete_assets(gh, &item.repo, existing, name).await?;
        let _: Value = gh
            .patch(
                format!("/repos/{}/releases/assets/{asset_id}", item.repo),
                Some(&json!({ "name": name })),
            )
            .await
            .with_context(|| format!("failed to rename the uploaded {name}"))?;
    }
    Ok(())
}

/// Uploads `data` to release `id` under the [`pending_name`] of `name`, replacing a leftover one.
async fn upload_pending(
    gh: &Clients,
    item: &RepoItem,
    id: u64,
    existing: &[Value],
    name: &str,
    data: Bytes,
) -> Result<AssetId> {
    let pending = pending_name(name);
    delete_assets(gh, &item.repo, existing, &pending).await?;
    let asset = gh
        .uploads
        .repos(item.owner(), item.name())
        .releases()
        .upload_asset(id, &pending, data)
        .send()
        .await
        .with_context(|| format!("failed to upload {name}"))?;
    Ok(asset.id)
}

/// Deletes those of the `existing` assets that are named `name`.
async fn delete_assets(gh: &Octocrab, repo: &str, existing: &[Value], name: &str) -> Result<()> {
    for asset in existing.iter().filter(|a| a["name"] == name) {
        let id = asset["id"].as_u64().context("asset has no id")?;
        delete(gh, format!("/repos/{repo}/releases/assets/{id}"))
            .await
            .with_context(|| format!("failed to delete the old asset {name}"))?;
    }
    Ok(())
}

/// Points `tag` at `sha`, creating it or force-moving it.
async fn point_tag_at(
    gh: &Octocrab,
    repo: &str,
    tag: &str,
    tag_sha: Option<&str>,
    sha: &str,
) -> Result<()> {
    let git_ref = format!("refs/tags/{tag}");
    match tag_sha {
        None => {
            let _: Value = gh
                .post(
                    format!("/repos/{repo}/git/refs"),
                    Some(&json!({ "ref": git_ref, "sha": sha })),
                )
                .await
                .context("failed to create the tag")?;
        }
        Some(old) if old != sha => {
            let _: Value = gh
                .patch(
                    format!("/repos/{repo}/git/{git_ref}"),
                    Some(&json!({ "sha": sha, "force": true })),
                )
                .await
                .context("failed to move the tag")?;
        }
        Some(_) => {}
    }
    Ok(())
}

/// What a clone holds: the app's version and commit.
#[derive(Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub version: String,
    pub sha: String,
}

impl Snapshot {
    pub fn tag(&self) -> String {
        format!("v{}-forked", self.version)
    }
}

/// The snapshot to release; HEAD must equal `origin/<branch>`, with nothing uncommitted.
pub fn snapshot(dir: &Path, env: &GitEnv, item: &RepoItem) -> Result<Snapshot> {
    let (name, branch) = (item.name(), &item.branch);
    let metadata = read_metadata(dir, env)?;
    let Some(package) = metadata.packages.iter().find(|p| p.name.as_str() == name) else {
        bail!(
            "no package '{name}' in the cargo metadata of {}.",
            dir.display()
        );
    };
    let sha = rev_parse(dir, "HEAD")?;
    if sha != rev_parse(dir, &format!("origin/{branch}"))? {
        bail!(
            "{} HEAD differs from origin/{branch}; not releasing an unpushed build.",
            dir.display()
        );
    }
    ensure_committed(dir, true)?;
    Ok(Snapshot {
        version: package.version.to_string(),
        sha,
    })
}

/// Fails if `dir` has untracked files or, with `tracked`, changes to tracked ones.
pub fn ensure_committed(dir: &Path, tracked: bool) -> Result<()> {
    let mut changed = uncommitted_paths(dir, true)?;
    if !tracked {
        let edited = uncommitted_paths(dir, false)?;
        changed.retain(|path| !edited.contains(path));
    }
    if !changed.is_empty() {
        bail!(
            "{} has {} uncommitted change(s), such as {:?}; not releasing a build of them.",
            dir.display(),
            changed.len(),
            &changed[..changed.len().min(5)]
        );
    }
    Ok(())
}

/// Whether a release run would find nothing to do for `source`.
pub async fn is_released(gh: &Octocrab, item: &RepoItem, source: &Snapshot) -> Result<bool> {
    let tag = source.tag();
    let (release, duplicate_drafts) = pick_release(find_releases(gh, &item.repo, &tag).await?);
    if release.is_none() || !duplicate_drafts.is_empty() {
        return Ok(false);
    }
    let tag_sha = remote_tag_commit(gh, &item.repo, &tag).await?;
    let expected = expected_assets(item.name());
    Ok(plan(release, &expected, tag_sha.as_deref(), &source.sha) == Action::Skip)
}

/// Publish `v<version>-forked` of an app built from `source`, with its two assets and their
/// checksums. A release that is missing, a draft, or lacks an asset is repaired in place, and an
/// existing tag is force-moved to the built commit.
pub async fn release_repo(
    ctx: &Ctx,
    item: &RepoItem,
    source: &Snapshot,
    assets: &[Asset],
    log: &mut Log,
) -> Result<()> {
    let (repo, name, branch) = (&item.repo, item.name(), &item.branch);
    let gh = &ctx.gh;

    let Snapshot { version, sha } = source;
    let tag = source.tag();
    let (release, duplicate_drafts) = pick_release(find_releases(gh, repo, &tag).await?);
    for id in duplicate_drafts {
        log.out(format_args!(
            "Deleting duplicate draft release {id} of {tag}..."
        ));
        delete(gh, format!("/repos/{repo}/releases/{id}"))
            .await
            .with_context(|| format!("failed to delete the duplicate draft release {id}"))?;
    }
    let tag_sha = remote_tag_commit(gh, repo, &tag).await?;
    let notes = release_notes(name, version, branch, sha);
    let title = format!("{name} {tag}");

    let release = match plan(release, &expected_assets(name), tag_sha.as_deref(), sha) {
        Action::Skip => {
            log.out(format_args!("Already released: {repo} {tag} ({sha})"));
            return Ok(());
        }
        Action::Update(release) => {
            log.out(format_args!("Updating release {tag} on {repo} to {sha}..."));
            release
        }
        Action::Create => {
            log.out(format_args!("Creating release {tag} on {repo} at {sha}..."));
            gh.post(
                format!("/repos/{repo}/releases"),
                Some(&json!({ "tag_name": tag, "name": title, "draft": true })),
            )
            .await
            .context("failed to create the release")?
        }
    };

    // The tag moves last, so a failure part-way leaves a release `plan` repairs on the next run.
    let id = release["id"].as_u64().context("release has no id")?;
    upload_assets(gh, item, id, release_assets(&release), assets).await?;
    let _: Value = gh
        .patch(
            format!("/repos/{repo}/releases/{id}"),
            Some(&json!({ "name": title, "body": notes })),
        )
        .await
        .context("failed to edit the release")?;
    point_tag_at(gh, repo, &tag, tag_sha.as_deref(), sha).await?;
    if release["draft"] == true {
        let _: Value = gh
            .patch(
                format!("/repos/{repo}/releases/{id}"),
                Some(&json!({ "draft": false })),
            )
            .await
            .context("failed to publish the release")?;
    }
    log.out(format_args!(
        "Released: https://github.com/{repo}/releases/tag/{tag}"
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::target::Staging;
    use crate::config::Config;
    use crate::testing::{self, FakeGitHub, Reply, TempDir};

    #[test]
    fn notes_text_is_verbatim() {
        assert_eq!(
            release_notes("app", "1.2.3", "main", "abc"),
            "Automated build of `app` 1.2.3 from main@abc.\n\n\
             - `app-linux-x86_64`: x86_64-unknown-linux-gnu, glibc 2.35\n\
             - `app-windows-x86_64.exe`: x86_64-pc-windows-msvc\n\
             - `SHA256SUMS`: checksums, for `sha256sum --check --ignore-missing SHA256SUMS`"
        );
    }

    fn release(draft: bool, assets: &[(&str, &str)]) -> Value {
        let assets: Vec<Value> = assets
            .iter()
            .map(|(name, state)| json!({ "name": name, "state": state, "id": 1 }))
            .collect();
        json!({ "id": 7, "draft": draft, "assets": assets })
    }

    fn tagged(id: u64, draft: bool) -> Value {
        json!({ "id": id, "draft": draft, "tag_name": "v1-forked" })
    }

    fn picked(releases: &[Value]) -> (Option<u64>, Vec<u64>) {
        let (kept, extra) = pick_release(releases.to_vec());
        (kept.map(|r| r["id"].as_u64().unwrap()), extra)
    }

    #[test]
    fn no_release_picks_nothing() {
        assert_eq!(picked(&[]), (None, vec![]));
    }

    #[test]
    fn a_single_release_is_kept_whether_draft_or_published() {
        assert_eq!(picked(&[tagged(1, true)]), (Some(1), vec![]));
        assert_eq!(picked(&[tagged(1, false)]), (Some(1), vec![]));
    }

    #[test]
    fn the_newest_draft_is_kept_and_older_ones_deleted() {
        let drafts = [tagged(3, true), tagged(2, true), tagged(1, true)];
        assert_eq!(picked(&drafts), (Some(3), vec![2, 1]));
    }

    #[test]
    fn the_published_release_wins_over_newer_drafts() {
        let all = [tagged(4, true), tagged(3, false), tagged(2, true)];
        assert_eq!(picked(&all), (Some(3), vec![4, 2]));
    }

    fn plan_for(release: Option<&Value>, tag_sha: Option<&str>) -> Action {
        plan(release.cloned(), &expected_assets("app"), tag_sha, "new")
    }

    const UPLOADED: [(&str, &str); 3] = [
        ("app-linux-x86_64", "uploaded"),
        ("app-windows-x86_64.exe", "uploaded"),
        ("SHA256SUMS", "uploaded"),
    ];

    #[test]
    fn complete_release_is_skipped() {
        let done = release(false, &UPLOADED);
        assert_eq!(plan_for(Some(&done), Some("new")), Action::Skip);
    }

    #[test]
    fn missing_release_is_created() {
        assert_eq!(plan_for(None, None), Action::Create);
        assert_eq!(plan_for(None, Some("new")), Action::Create);
    }

    #[test]
    fn incomplete_release_is_updated() {
        let draft = release(true, &UPLOADED);
        let missing_asset = release(false, &UPLOADED[..2]);
        let mut half = UPLOADED;
        half[1].1 = "starter";
        let half_uploaded = release(false, &half);
        let done = release(false, &UPLOADED);
        let [linux, windows, checksums] = UPLOADED;
        let pending = ("app-windows-x86_64.exe.new", "uploaded");
        let half_replaced = release(false, &[linux, windows, checksums, pending]);
        for incomplete in [draft, missing_asset, half_uploaded, half_replaced] {
            assert_eq!(
                plan_for(Some(&incomplete), Some("new")),
                Action::Update(incomplete)
            );
        }
        assert_eq!(
            plan_for(Some(&done), Some("old")),
            Action::Update(done.clone())
        );
        assert_eq!(plan_for(Some(&done), None), Action::Update(done));
    }

    #[test]
    fn tag_target_distinguishes_commits_from_annotated_tags() {
        let commit = json!({ "object": { "type": "commit", "sha": "c1" } });
        let tag = json!({ "object": { "type": "tag", "sha": "t1" } });
        assert_eq!(target_of(&commit).unwrap(), Target::Commit("c1".into()));
        assert_eq!(target_of(&tag).unwrap(), Target::Tag("t1".into()));
        assert!(target_of(&json!({})).is_err());
    }

    const RELEASES: &str = "GET /repos/O/app/releases?per_page=100&page=1";
    const CREATE: &str = "POST /repos/O/app/releases";
    const RELEASE: &str = "GET /repos/O/app/releases/7";
    const EDIT: &str = "PATCH /repos/O/app/releases/7";
    const TAG: &str = "GET /repos/O/app/git/ref/tags/v1.2.3-forked";
    const CREATE_TAG: &str = "POST /repos/O/app/git/refs";
    const MOVE_TAG: &str = "PATCH /repos/O/app/git/refs/tags/v1.2.3-forked";
    const UPLOAD_LINUX: &str = "POST /upload?name=app-linux-x86_64.new";
    const UPLOAD_WINDOWS: &str = "POST /upload?name=app-windows-x86_64.exe.new";
    const UPLOAD_CHECKSUMS: &str = "POST /upload?name=SHA256SUMS.new";
    const RENAME_LINUX: &str = "PATCH /repos/O/app/releases/assets/21";
    const RENAME_WINDOWS: &str = "PATCH /repos/O/app/releases/assets/22";
    const RENAME_CHECKSUMS: &str = "PATCH /repos/O/app/releases/assets/23";
    const UPLOADS: [&str; 6] = [
        RELEASE,
        UPLOAD_LINUX,
        RELEASE,
        UPLOAD_WINDOWS,
        RELEASE,
        UPLOAD_CHECKSUMS,
    ];

    fn commit_ref(sha: &str) -> Value {
        json!({ "object": { "type": "commit", "sha": sha } })
    }

    fn failure(message: &str) -> Value {
        json!({ "message": message })
    }

    /// The full release object octocrab reads before each upload.
    fn release_model() -> Value {
        json!({
            "url": "{base}/r", "html_url": "{base}/r", "assets_url": "{base}/r",
            "upload_url": "{base}/upload{?name,label}", "id": 7, "node_id": "n",
            "tag_name": "v1.2.3-forked", "target_commitish": "main",
            "draft": true, "prerelease": false, "assets": [],
        })
    }

    fn uploaded_asset(id: u64) -> Value {
        json!({
            "url": "{base}/a", "browser_download_url": "{base}/a", "id": id, "node_id": "n",
            "name": "a", "state": "uploaded", "content_type": "application/octet-stream",
            "size": 1, "download_count": 0,
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
        })
    }

    fn uploads() -> [Reply<'static>; 9] {
        [
            (RELEASE, 200, release_model()),
            (UPLOAD_LINUX, 201, uploaded_asset(21)),
            (RELEASE, 200, release_model()),
            (UPLOAD_WINDOWS, 201, uploaded_asset(22)),
            (RELEASE, 200, release_model()),
            (UPLOAD_CHECKSUMS, 201, uploaded_asset(23)),
            (RENAME_LINUX, 200, json!({})),
            (RENAME_WINDOWS, 200, json!({})),
            (RENAME_CHECKSUMS, 200, json!({})),
        ]
    }

    /// A pushed clone of an app crate, and its two built assets.
    struct App {
        root: TempDir,
        cfg: Config,
        sha: String,
    }

    impl App {
        fn new() -> Self {
            let root = TempDir::new();
            let cfg = testing::config(&root);
            let origin = root.join("origin");
            testing::init(&origin);
            testing::commit_app(&origin, "app");
            testing::clone(&origin, &cfg.dest_dir.join("app"));
            let sha = testing::git(&origin, &["rev-parse", "HEAD"]);
            let built = cfg.build_dir.join("app");
            std::fs::create_dir_all(&built).unwrap();
            for name in asset_names("app") {
                std::fs::write(built.join(&name), format!("data of {name}")).unwrap();
            }
            Self { root, cfg, sha }
        }

        fn snapshot(&self) -> Result<Snapshot> {
            let dir = self.cfg.dest_dir.join("app");
            snapshot(&dir, &testing::git_env(&self.cfg), &testing::fork("app"))
        }

        async fn release(&self, gh: &FakeGitHub) -> (Result<(), String>, String) {
            let staging = Staging::create(&self.root.join("cache")).unwrap();
            let assets = staging.stage(&self.cfg.build_dir, "app").unwrap();
            let (ctx, source) = (gh.ctx(self.cfg.clone()), self.snapshot().unwrap());
            let item = testing::fork("app");
            let mut log = Log::buffered();
            let result = release_repo(&ctx, &item, &source, &assets, &mut log).await;
            (
                result.map(drop).map_err(|e| format!("{e:#}")),
                log.into_buffer(),
            )
        }
    }

    /// The requests without their bodies.
    fn routes(gh: &FakeGitHub) -> Vec<String> {
        gh.requests()
            .iter()
            .map(|r| r.splitn(3, ' ').take(2).collect::<Vec<_>>().join(" "))
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn new_release_is_published_only_after_its_assets_and_tag() {
        let app = App::new();
        let mut replies = vec![
            (RELEASES, 200, json!([])),
            (TAG, 404, failure("Not Found")),
            (CREATE, 201, json!({ "id": 7, "draft": true, "assets": [] })),
            (EDIT, 200, json!({})),
            (CREATE_TAG, 201, json!({})),
            (EDIT, 200, json!({})),
        ];
        replies.extend(uploads());
        let gh = FakeGitHub::start(&replies);

        let (result, log) = app.release(&gh).await;

        assert_eq!(result, Ok(()));
        assert!(log.contains("Released: https://github.com/O/app/releases/tag/v1.2.3-forked"));
        let before = [RELEASES, TAG, CREATE];
        let renames = [RENAME_LINUX, RENAME_WINDOWS, RENAME_CHECKSUMS];
        let after = [EDIT, CREATE_TAG, EDIT];
        let expected = [&before[..], &UPLOADS, &renames, &after].concat();
        assert_eq!(routes(&gh), expected);
        let requests = gh.requests();
        assert!(requests[2].contains(r#""draft":true"#), "{}", requests[2]);
        assert!(requests[4].ends_with(" data of app-linux-x86_64"));
        assert!(requests[6].ends_with(" data of app-windows-x86_64.exe"));
        let tag = json!({ "ref": "refs/tags/v1.2.3-forked", "sha": app.sha });
        assert_eq!(
            requests[9],
            format!(r#"{RENAME_LINUX} {{"name":"app-linux-x86_64"}}"#)
        );
        // Computed with `sha256sum`.
        let checksums = "\
            f8ab89c01b1b8947b45d972574159842e69b29da2c8df6f1886785a247abba43  app-linux-x86_64\n\
            f0e7796a6cd9f8f855f25b41654e98d7370f37cb2b3c42bf713c626287ed0d1f  app-windows-x86_64.exe";
        assert_eq!(requests[8], format!("{UPLOAD_CHECKSUMS} {checksums}"));
        assert_eq!(requests[13], format!("{CREATE_TAG} {tag}"));
        assert_eq!(requests[14], format!(r#"{EDIT} {{"draft":false}}"#));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn outdated_release_is_repaired_in_place() {
        let app = App::new();
        let published = json!({
            "id": 7, "draft": false, "tag_name": "v1.2.3-forked",
            "assets": [
                { "id": 11, "name": "app-linux-x86_64", "state": "uploaded" },
                { "id": 12, "name": "app-linux-x86_64.new", "state": "starter" },
            ],
        });
        let duplicate = json!({ "id": 8, "draft": true, "tag_name": "v1.2.3-forked" });
        let delete_draft = "DELETE /repos/O/app/releases/8";
        let delete_asset = "DELETE /repos/O/app/releases/assets/11";
        let delete_pending = "DELETE /repos/O/app/releases/assets/12";
        let mut replies = vec![
            (RELEASES, 200, json!([duplicate, published])),
            (delete_draft, 204, json!({})),
            (TAG, 200, commit_ref("old")),
            (delete_asset, 204, json!({})),
            (delete_pending, 204, json!({})),
            (EDIT, 200, json!({})),
            (MOVE_TAG, 200, json!({})),
        ];
        replies.extend(uploads());
        let gh = FakeGitHub::start(&replies);

        let (result, _) = app.release(&gh).await;

        assert_eq!(result, Ok(()));
        let before = [RELEASES, delete_draft, TAG, delete_pending];
        let swaps = [delete_asset, RENAME_LINUX, RENAME_WINDOWS, RENAME_CHECKSUMS];
        let after = [EDIT, MOVE_TAG];
        let expected = [&before[..], &UPLOADS, &swaps, &after].concat();
        assert_eq!(routes(&gh), expected);
        let moved = json!({ "sha": app.sha, "force": true });
        assert_eq!(gh.requests()[15], format!("{MOVE_TAG} {moved}"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failed_upload_leaves_the_tag_and_draft_untouched() {
        let app = App::new();
        let gh = FakeGitHub::start(&[
            (RELEASES, 200, json!([])),
            (TAG, 200, commit_ref("old")),
            (CREATE, 201, json!({ "id": 7, "draft": true, "assets": [] })),
            (RELEASE, 200, release_model()),
            (UPLOAD_LINUX, 500, failure("boom")),
        ]);
        let err = app.release(&gh).await.0.unwrap_err();
        assert!(err.contains("failed to upload app-linux-x86_64"), "{err}");
        assert_eq!(routes(&gh).last().unwrap(), UPLOAD_LINUX);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failed_upload_keeps_the_live_assets() {
        let app = App::new();
        let published = json!({
            "id": 7, "draft": false, "tag_name": "v1.2.3-forked",
            "assets": [
                { "id": 11, "name": "app-linux-x86_64", "state": "uploaded" },
                { "id": 12, "name": "app-windows-x86_64.exe", "state": "uploaded" },
            ],
        });
        let gh = FakeGitHub::start(&[
            (RELEASES, 200, json!([published])),
            (TAG, 200, commit_ref("old")),
            (RELEASE, 200, release_model()),
            (UPLOAD_LINUX, 201, uploaded_asset(21)),
            (RELEASE, 200, release_model()),
            (UPLOAD_WINDOWS, 500, failure("boom")),
        ]);
        let err = app.release(&gh).await.0.unwrap_err();
        assert!(err.contains("failed to upload app-windows"), "{err}");
        let upload = [RELEASE, UPLOAD_LINUX, RELEASE, UPLOAD_WINDOWS];
        assert_eq!(routes(&gh), [&[RELEASES, TAG][..], &upload].concat());
    }

    #[test]
    fn modified_clone_is_not_released() {
        for file in ["src/main.rs", "untracked"] {
            let app = App::new();
            let dir = app.cfg.dest_dir.join("app");
            std::fs::write(dir.join(file), "fn main() { todo!() }").unwrap();
            let err = app.snapshot().unwrap_err().to_string();
            assert!(err.contains("1 uncommitted change(s)"), "{err}");
            assert!(err.contains(file), "{err}");
        }
    }

    #[test]
    fn unpushed_commit_is_not_released() {
        let app = App::new();
        testing::commit(&app.cfg.dest_dir.join("app"), "local", "local");
        let err = app.snapshot().unwrap_err().to_string();
        assert!(err.contains("not releasing an unpushed build"), "{err}");
    }

    #[test]
    fn released_package_must_be_named_like_the_repo() {
        let app = App::new();
        let mut item = testing::fork("app");
        item.repo = "O/other".into();
        let dir = app.cfg.dest_dir.join("app");
        let Err(err) = snapshot(&dir, &testing::git_env(&app.cfg), &item) else {
            panic!("package 'other' found");
        };
        assert!(err.to_string().starts_with("no package 'other'"), "{err}");
    }

    #[tokio::test]
    async fn only_a_complete_release_of_the_same_commit_counts_as_released() {
        let mut complete = release(false, &UPLOADED);
        complete["tag_name"] = "v1.2.3-forked".into();
        let draft = json!({ "id": 8, "draft": true, "tag_name": "v1.2.3-forked" });
        let source = Snapshot {
            version: "1.2.3".into(),
            sha: "new".into(),
        };
        for (releases, tag_sha, expected) in [
            (json!([complete]), "new", true),
            (json!([complete]), "old", false),
            (json!([draft, complete]), "new", false),
            (json!([]), "new", false),
        ] {
            let gh = FakeGitHub::start(&[
                (RELEASES, 200, releases.clone()),
                (TAG, 200, commit_ref(tag_sha)),
            ]);
            let released = is_released(&gh.client, &testing::fork("app"), &source).await;
            assert_eq!(released.unwrap(), expected, "{releases} {tag_sha}");
        }
    }

    fn full_page() -> Value {
        vec![json!({ "id": 1, "tag_name": "other" }); 100].into()
    }

    #[tokio::test]
    async fn release_is_found_on_a_later_page() {
        let page = json!([{ "id": 5, "tag_name": "v1" }, { "id": 6, "tag_name": "other" }]);
        let gh = FakeGitHub::start(&[
            (RELEASES, 200, full_page()),
            ("GET /repos/O/app/releases?per_page=100&page=2", 200, page),
        ]);
        let found = find_releases(&gh.client, "O/app", "v1").await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0]["id"], 5);
    }

    #[tokio::test]
    async fn giving_up_the_search_is_an_error_not_a_missing_release() {
        let pages: Vec<String> = (1..=10)
            .map(|n| format!("GET /repos/O/app/releases?per_page=100&page={n}"))
            .collect();
        let replies: Vec<Reply> = pages
            .iter()
            .map(|route| (route.as_str(), 200, full_page()))
            .collect();
        let gh = FakeGitHub::start(&replies);
        let err = find_releases(&gh.client, "O/app", "v1").await.unwrap_err();
        assert!(err.to_string().contains("newest 1000 releases"), "{err}");
    }

    #[tokio::test]
    async fn annotated_tag_is_peeled_to_its_commit() {
        let annotated = json!({ "object": { "type": "tag", "sha": "t1" } });
        let gh = FakeGitHub::start(&[
            (TAG, 200, annotated),
            ("GET /repos/O/app/git/tags/t1", 200, commit_ref("c1")),
        ]);
        let sha = remote_tag_commit(&gh.client, "O/app", "v1.2.3-forked").await;
        assert_eq!(sha.unwrap().as_deref(), Some("c1"));
    }

    #[tokio::test]
    async fn only_a_404_means_the_tag_is_absent() {
        let lookup = async |status| {
            let gh = FakeGitHub::start(&[(TAG, status, failure("x"))]);
            remote_tag_commit(&gh.client, "O/app", "v1.2.3-forked").await
        };
        assert_eq!(lookup(404).await.unwrap(), None);
        assert!(lookup(500).await.is_err());
    }

    #[tokio::test]
    async fn correct_tag_is_not_touched() {
        let gh = FakeGitHub::start(&[]);
        let result = point_tag_at(&gh.client, "O/app", "v1", Some("c1"), "c1").await;
        result.unwrap();
        assert!(gh.requests().is_empty());
    }
}
