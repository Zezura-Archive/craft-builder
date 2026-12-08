# Usage

Run `craft-builder --help` (or `nix run . -- --help`) for the options. `nix run` and the built package put the build tools on `PATH`; outside them, the same tools must already be on it (see `flake.nix`). `--clean` needs none of them.

```bash
nix run . -- --build --only filmcraft,effectcraft     # two repos, no release
```

Unselected apps (`--only`) aren't synced, built or released, but their existing clones and forks still serve the selected repos' git dependencies.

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

Empty values count as unset, except where noted.

| Variable | Default | Description |
| --- | --- | --- |
| `CARGO_TARGET_DIR` | `~/.cache/craft-forks/target` | Cargo target dir shared by all repos. |
| `RUSTC_WRAPPER` | `sccache` | Compiler wrapper. Set it empty for none. |
| `SCCACHE_CACHE_SIZE` | `30G` | sccache's cache size limit. |
| `SCCACHE_DIR` | `$XDG_CACHE_HOME/sccache`, else `~/.cache/sccache` | sccache cache. Also removed by `--clean`. |
| `CRAFT_FONTS_CACHE` | `~/.cache/craft-forks/craft-fonts` | craft-fonts checkout used by font-embedding builds. |
| `XDG_CONFIG_HOME` | `~/.config` | Where the default [config file](#config-file) is looked for. |
| `HOME` | none | Required. |

On WSL, a warning is printed when `clone_dir`, `CARGO_TARGET_DIR` or `SCCACHE_DIR` is under `/mnt/`: that's a Windows drive, where git and cargo are much slower.

## Phases

Each phase runs across all repos before the next starts. Libraries are cloned and synced first.

1. **Clone** missing repos into `clone_dir/<name>`.
2. **Sync**: fast-forward each fork's default branch on GitHub from its upstream, then the local clone from `origin`.
3. **Build** each app for both targets, into `build_dir/<name>/`:
   - `<name>-linux-x86_64`
   - `<name>-windows-x86_64.exe`

   A git dependency without a fork in `libraries` fails the build; add it there. Apps that embed craft-fonts also need `craft-fonts` in `libraries`.
4. **Release** each built app owned by `fork_owner` and built for both targets, with tag `v<version>-forked`. An existing release for that tag is updated in place.
5. **Cleanup**, with `--release` or the default: same as `--clean`.

A fork that has diverged from upstream, an archived fork, a clone that isn't on the default branch, or a local clone with diverged commits is reported as failed, not overwritten (`--force` overrides the divergence cases). Failures are listed at the end and the exit code is 1.

`--clean` removes `CARGO_TARGET_DIR` and `SCCACHE_DIR`. `clone_dir`, `build_dir` and `CRAFT_FONTS_CACHE` are kept.

## Token

The GitHub token is the first non-empty of `GH_TOKEN`, `GITHUB_TOKEN`, or the output of `gh auth token`. No SSH key is needed.

## Access checks

Before syncing (not for `--clean`), the tool checks the following and exits with the fix if one fails:

- The token has the `repo`, `workflow` and `read:org` scopes. Skipped, with a warning, for fine-grained or app tokens.
- You are the `fork_owner` user or an active member of the `fork_owner` org. If the org restricts OAuth app access, approve the app under the org's Settings, Third-party access.
- You have write access to every fork in the config. Forks not owned by `fork_owner` are flagged as sync-only.

Most scope problems are fixed with:

```bash
gh auth refresh -h github.com -s repo,workflow,read:org
```
