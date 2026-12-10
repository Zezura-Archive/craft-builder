# craft-builder

Automates a fork-based release workflow for the repos listed in your config file.

- Syncs your forks from their upstream repos.
- Cross-builds Linux and Windows binaries.
- Releases them on GitHub.

craft-builder itself runs only on Linux (`x86_64-linux`).

## Build

```bash
nix build
```

Or `just build`. `just compile` and `just test` run cargo and need the dev shell (`nix develop`, or direnv).

## Install

Run it without installing:

```bash
nix run . -- --help
```

or install the built package from `./result/bin/craft-builder`. Both wrap the binary with the build tools on `PATH`.

## Usage

Start from [config.example.toml](config.example.toml). Run `nix run . -- --help` for the options, or `just --list` for the recipes: they read the repo's `config.toml` and pass extra options through.

It needs a GitHub token (`GH_TOKEN`, `GITHUB_TOKEN`, or `gh auth login`). The config file, environment variables, phases and access requirements are in [docs/usage.md](docs/usage.md).
