# Usage

The options are in `craft-builder --help` (or `nix run . -- --help`). `nix run` and the built package put the build tools on `PATH`; outside them, the same tools must already be on it (see `flake.nix`). `--clean` needs none of them.

## Config file

`$XDG_CONFIG_HOME/craft-builder/config.toml`, else `~/.config/craft-builder/config.toml`, or the file given with `--config`. [config.example.toml](../config.example.toml) is a starting point. It must list at least one app or library; every other key is optional:

```toml
fork_owner = "Zezura-Archive"        # org that owns the forks; only its repos are released
apps = ["filmcraft", "effectcraft"]  # built and released
libraries = ["craft-libs", "egui"]   # cloned and synced first; never built or released
build_dir = "~/builds/craft-apps/"   # where binaries go, in <name>/
clone_dir = "~/repos/craft-apps/"    # where repos are cloned; created if missing
```

`apps` and `libraries` are bare repo names in `fork_owner`, and a name may appear only once across both. Libraries are forks that apps depend on through git dependencies. A leading `~` means your home directory. Unknown keys are an error. Defaults: `fork_owner` is `Zezura-Archive`, `clone_dir` is `~/repos/craft-apps`, `build_dir` is `~/builds/craft-apps`.

## Environment variables

Empty values count as unset, except where noted. A value that isn't valid UTF-8 is an error.

| Variable | Default | Description |
| --- | --- | --- |
| `CARGO_TARGET_DIR` | `~/.cache/craft-forks/target` | Cargo target dir shared by all repos. See [Cleanup](#cleanup). |
| `RUSTC_WRAPPER` | `sccache` | Compiler wrapper. Set it empty for none. |
| `SCCACHE_CACHE_SIZE` | `30G` | sccache's cache size limit. |
| `SCCACHE_DIR` | `~/.cache/craft-forks/sccache` | sccache cache, kept apart from sccache's global one. craft-builder's sccache runs as its own server on port 4227, so a server you run on the default port 4226 is never used or stopped. See [Cleanup](#cleanup). |
| `CRAFT_FONTS_CACHE` | `~/.cache/craft-forks/craft-fonts` | craft-fonts checkout used by font-embedding builds; a worktree of the synced `craft-fonts` clone, never that clone itself. |
| `XDG_CONFIG_HOME` | `~/.config` | Where the default [config file](#config-file) is looked for. |
| `HOME` | none | Required. |

On WSL, a warning is printed when `clone_dir`, `CARGO_TARGET_DIR` or `SCCACHE_DIR` is under `/mnt/`: that's a Windows drive, where git and cargo are much slower.

The sccache cache moved to `~/.cache/craft-forks/sccache`. The old one (`~/.cache/sccache`, or `$SCCACHE_DIR` if it was set) is no longer used unless you still set `SCCACHE_DIR`, and is left alone since other projects may share it. The first build after upgrading starts with an empty cache.

## Phases

Each phase runs across all repos before the next starts. Libraries are cloned and synced first.

1. **Clone** missing repos into `clone_dir/<name>`.

2. **Sync**: fast-forward each fork's default branch on GitHub from its upstream, then the local clone from `origin`.

3. **Build** each app for both targets, into `build_dir/<name>/`:
   - `<name>-linux-x86_64`
   - `<name>-windows-x86_64.exe`

   An app must have a `Cargo.lock` tracked by git. The crates are downloaded first (`cargo fetch --locked`) from the repo, like the build, so its `.cargo/config.toml` applies. If a git dependency comes from a fork, the fetch gets the GitHub token and runs from an empty directory instead, so that config and `rust-toolchain.toml` aren't used. Then cargo builds with `--offline --locked` and no token in its environment. A git dependency is found by parsing `Cargo.lock`; a clone whose `origin` isn't the configured repo is never used as a dependency source. A git dependency without a fork in `libraries` fails the build; add it there. Apps that embed craft-fonts also need `craft-fonts` in `libraries`.

4. **Release** each built app owned by `fork_owner` and built for both targets, with tag `v<version>-forked`. A draft release, or one missing an asset, is repaired on the next run, and the tag is moved to the released commit. If several releases share the tag, the published one (else the newest draft) is used and the other drafts are deleted.

5. **Cleanup**, with `--release` or the default: see [Cleanup](#cleanup).

A fork that has diverged from upstream, an archived fork, a clone that isn't on the default branch, or a local clone with diverged commits is reported as failed, not overwritten (`--force` overrides the divergence cases). An existing clone whose `origin` isn't the configured repo is also a failure. Failures are listed at the end and the exit code is 1.

## Cleanup

The cleanup after a release run removes only the default `~/.cache/craft-forks/target` and `~/.cache/craft-forks/sccache`. A directory set with `CARGO_TARGET_DIR` or `SCCACHE_DIR` may be shared with other projects, so it is skipped with a warning.

`craft-builder --clean` removes both directories, and a set one only if it holds a `CACHEDIR.TAG` with the [standard signature](https://bford.info/cachedir/). A build writes one into a cargo target or sccache directory it creates, but not into one that already exists; cargo tags only the `linux` and `windows` subdirectories of the target dir, so add a `CACHEDIR.TAG` to an existing directory you want `--clean` to remove, or delete it by hand. A cache directory that is a symlink is never removed. It accepts `--config`, so the config's `clone_dir` and `build_dir` are protected: `just clean` passes it.

Neither removes a path inside or containing `clone_dir`, `build_dir` or `CRAFT_FONTS_CACHE`, nor a relative path, your home directory, the current directory, or their parents.

## Token

The GitHub token is the first non-empty of `GH_TOKEN`, `GITHUB_TOKEN`, or the output of `gh auth token`. No SSH key is needed. Git, and `cargo fetch` when a git dependency comes from a fork, get it through a credential helper; builds never see it. If the token comes from `GH_TOKEN` or `GITHUB_TOKEN`, craft-builder also makes its own process non-dumpable so a build can't read it from `/proc`.

## Rate limits

When GitHub rate-limits a request, craft-builder waits for the reset and retries, announcing the wait. If the reset is more than 5 minutes away it stops the run instead, naming the reset time; run it again after that.

## Access checks

Before syncing (not for `--clean`), the tool checks the following and exits with the fix if one fails:

- The token has the `repo`, `workflow` and `read:org` scopes. Skipped, with a warning, for fine-grained or app tokens.
- You are the `fork_owner` user or an active member of the `fork_owner` org. If the org restricts OAuth app access, approve the app under the org's Settings, Third-party access.
- You have write access to every fork in the config. With `--release`, a warning lists forks not owned by `fork_owner`: they are synced but not released.

Most scope problems are fixed with:

```bash
gh auth refresh -h github.com -s repo,workflow,read:org
```
