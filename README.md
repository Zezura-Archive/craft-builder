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

## Run

```bash
nix run . -- --help
```

Or run `./result/bin/craft-builder` after `nix build`. Both put the build tools on `PATH`.

## Usage

Start from [config.example.toml](config.example.toml). Run `nix run . -- --help` for the options, or `just --list` for the recipes: `release`, `build-forks` and `sync` read the repo's `config.toml` and pass extra options through.

It needs a [GitHub token](docs/usage.md#token). The config file, environment variables, phases and access requirements are in [docs/usage.md](docs/usage.md).
