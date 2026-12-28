# Usage

The options are in `craft-builder --help` (or `nix run . -- --help`). `nix run` and the built package put the build tools on `PATH`; outside them, the same tools must already be on it (see `flake.nix`). `--clean` needs none of them.

## Config file

`$XDG_CONFIG_HOME/craft-builder/config.toml`, else `~/.config/craft-builder/config.toml`, or the file given with `--config`. [config.example.toml](../config.example.toml) shows every key.

It must list at least one app or library; every other key is optional. `apps` and `libraries` are bare repo names in `fork_owner`, and a name may appear only once across both. Directories are absolute paths or start with `~/`, your home directory. Unknown keys are an error. Defaults: `fork_owner` is `Zezura-Archive`, `clone_dir` is `~/repos/craft-apps`, `build_dir` is `~/builds/craft-apps`.

## Environment variables

Empty values count as unset, except where noted. A value that isn't valid UTF-8 is an error, except for `HOME`.

| Variable | Default | Description |
| --- | --- | --- |
| `CARGO_TARGET_DIR` | `~/.cache/craft-forks/target` | Cargo target dir shared by all repos. See [Cleanup](#cleanup). |
| `RUSTC_WRAPPER` | `sccache` | Compiler wrapper. Set it empty for none. |
| `SCCACHE_CACHE_SIZE` | `30G` | sccache's cache size limit. |
| `SCCACHE_DIR` | `~/.cache/craft-forks/sccache` | sccache cache, kept apart from sccache's global one. craft-builder's sccache runs as its own server on port 4227, so a server you run on the default port 4226 is never used or stopped. See [Cleanup](#cleanup). |
| `CRAFT_FONTS_CACHE` | `~/.cache/craft-forks/craft-fonts` | craft-fonts checkout used by font-embedding builds; a worktree of the synced `craft-fonts` clone, never that clone itself. Must be an absolute path. |
| `XDG_CONFIG_HOME` | `~/.config` | Where the default [config file](#config-file) is looked for. |
| `HOME` | none | Required. |

On WSL, a warning is printed when `clone_dir`, `CARGO_TARGET_DIR` or `SCCACHE_DIR` is under `/mnt/`: that's a Windows drive, where git and cargo are much slower.

## Phases

Cloning and syncing run across all repos before building starts, libraries first. Each app is then released as soon as it is built, while the next one builds. Only one run can be active at a time.

1. **Clone** missing repos into `clone_dir/<name>`.

2. **Sync**: fast-forward each fork's default branch on GitHub from its upstream, then the local clone from `origin`.

3. **Build** each app for both targets, into `build_dir/<name>/`:
   - `<name>-linux-x86_64`
   - `<name>-windows-x86_64.exe`

   An app needs:
   - A `Cargo.lock` tracked by git, with the repo root as the cargo workspace root and crates.io as the only git-based registry.
   - The fork of each of its git dependencies in `libraries`.
   - `craft-fonts` in `libraries`, if it embeds craft-fonts, at a ref on one of its branches or tags.

   An app without a binary named after its repo gets no files here and no release. If a git dependency comes from a fork on GitHub instead of a local clone, the app's `.cargo/config.toml` isn't used when downloading crates.

   Apps share the build caches, so a hostile app could tamper with what a later one is built from. Only list apps you trust.

4. **Release** each built app owned by `fork_owner` and built for both targets, with tag `v<version>-forked` and a `SHA256SUMS` file. An app whose current commit is already fully released is neither built nor released again. A draft release, or one missing an asset, is repaired on the next run, and the tag is moved to the released commit. New assets are uploaded as `<asset>.new` and replace the old ones only once all are uploaded. New commits without a version bump replace the files of the published release and move its tag. A clone with uncommitted changes or untracked files is built but not released, and reported as failed. If several releases share the tag, the published one (else the newest draft) is used and the other drafts are deleted.

5. **Cleanup** of the default build caches: see [Cleanup](#cleanup).

A fork that has diverged from upstream, an archived fork, a clone that isn't on the default branch, or a local clone with diverged commits is reported as failed, not overwritten (`--force` overrides the divergence cases). An existing clone whose `origin` isn't the configured repo is also a failure. A local tag that differs from `origin`'s is kept, with a warning, unless `--force` is given; `-forked` release tags always follow `origin`. Failures are listed at the end and the exit code is 1.

## Cleanup

After a release run in which nothing failed, unless `--keep-cache` is given, only the default `~/.cache/craft-forks/target` and `~/.cache/craft-forks/sccache` are removed. A directory set with `CARGO_TARGET_DIR` or `SCCACHE_DIR` may be shared with other projects, so it is skipped with a warning, as is one that is a symlink.

`craft-builder --clean` also removes a directory you set, if it holds a `CACHEDIR.TAG` with the [standard signature](https://bford.info/cachedir/). A build writes one into a directory it creates, but not into one that already exists (cargo tags only its `linux` and `windows` subdirectories): add it yourself, or delete the directory by hand. A cache directory that is a symlink is never removed. Pass your `--config` so that its `clone_dir` and `build_dir` are protected; `just clean` does.

Neither removes a path inside or containing `clone_dir`, `build_dir` or `CRAFT_FONTS_CACHE`, nor a relative path, your home directory, the current directory, or their parents.

## Token

The GitHub token is the first non-empty of `GH_TOKEN`, `GITHUB_TOKEN`, or the output of `gh auth token`. No SSH key is needed. When building, `cargo fetch` can use it only for the configured forks, so a git dependency with a submodule in another private repo can't be fetched. craft-builder doesn't pass the token to builds, but they aren't sandboxed: they run as you, so a hostile one can reach your files and credentials, for example with `gh auth token`.

## Rate limits

When GitHub rate-limits a request, craft-builder waits for the reset and retries, announcing the wait. If the reset is more than 5 minutes away it stops the run instead, naming the reset time; run it again after that. The first lookup of the listed repos doesn't wait: if it is rate-limited, the run stops with GitHub's message.

## Access checks

Before syncing (not for `--clean`), the tool checks the following and exits with the fix if one fails:

- The token has the `repo`, `workflow` and `read:org` scopes. Skipped, with a warning, for fine-grained or app tokens.
- You are the `fork_owner` user or an active member of the `fork_owner` org. If the org restricts OAuth app access, approve the app under the org's Settings, Third-party access.
- You have write access to every fork to be synced and every app to be released: all libraries, and the apps selected with `--only`. With `--release`, a warning lists forks not owned by `fork_owner`: they are synced but not released.

Most scope problems are fixed with:

```bash
gh auth refresh -h github.com -s repo,workflow,read:org
```
