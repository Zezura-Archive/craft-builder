# craft-builder

Syncs the apps and libraries listed in your config file (repos in a GitHub org), cross-builds them for Linux and Windows, and releases the binaries.

craft-builder itself runs only on Linux (`x86_64-linux`).

## Build

```bash
nix build
```

Or `just build`.

## Install

Run it without installing:

```bash
nix run . -- --help
```

or install the built package from `./result/bin/craft-builder`. Both wrap the binary with the build tools on `PATH`.

## Usage

```bash
nix run . -- [options]
```

Or use the justfile (`just` is in the dev shell; `just --list` shows the recipes): `just sync`, `just build-forks`, `just release` and `just clean`. The first three read [config.toml](config.toml) at the repo root. Extra options pass through, for example `just build-forks --only filmcraft`.

It needs a GitHub token (`GH_TOKEN`, `GITHUB_TOKEN`, or `gh auth login`). Options, the config file, environment variables, phases and access requirements are in [docs/usage.md](docs/usage.md).

## Development

With [direnv](https://direnv.net/) and nix-direnv, run `direnv allow` once to load the dev shell on `cd`. Otherwise wrap commands in `nix develop -c`:

```bash
nix develop -c cargo build
```

```bash
nix develop -c cargo test
```

The justfile wraps these as `just compile`, `just test` and `just fmt`.
