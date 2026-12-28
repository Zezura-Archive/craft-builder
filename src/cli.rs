//! Command line parsing and validation.

use clap::{CommandFactory, Parser, error::ErrorKind};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Sync,
    Build,
    Release,
    Clean,
}

/// Validated command line.
#[derive(Clone, Debug)]
pub struct Options {
    pub mode: Mode,
    pub force: bool,
    /// Split on `,`, whitespace stripped, empties dropped.
    pub only: Vec<String>,
    /// `None` when `-j` was not given.
    pub jobs: Option<usize>,
    /// `--config` file; `None` means the default location.
    pub config: Option<PathBuf>,
    pub keep_cache: bool,
    pub dry_run: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            mode: Mode::Release,
            force: false,
            only: Vec::new(),
            jobs: None,
            config: None,
            keep_cache: false,
            dry_run: false,
        }
    }
}

/// Sync every craft repo into `clone_dir`, build it for Linux and Windows, and release it.
///
/// Give at most one of --sync, --build, --release and --clean.
#[derive(Parser, Debug)]
#[command(name = "craft-builder", version)]
struct Raw {
    /// Clone and sync only.
    #[arg(long, overrides_with = "sync", conflicts_with_all = ["build", "release", "clean"])]
    sync: bool,
    /// Clone, sync, build; no release, no cleanup.
    #[arg(long, overrides_with = "build", conflicts_with_all = ["sync", "release", "clean"])]
    build: bool,
    /// Clone, sync, build, release, then remove the default build caches (default). Apps whose
    /// current commit is already released aren't built.
    #[arg(long, overrides_with = "release", conflicts_with_all = ["sync", "build", "clean"])]
    release: bool,
    /// Delete CARGO_TARGET_DIR and SCCACHE_DIR, nothing else; takes only --config. A directory you set
    /// yourself is removed only if it holds a valid CACHEDIR.TAG; a symlink is never removed.
    #[arg(long, overrides_with = "clean", conflicts_with_all = ["sync", "build", "release"])]
    clean: bool,
    /// Hard-reset instead of fast-forward only, on GitHub and locally; discards the commits of a diverged fork that upstream lacks, and local commits and changes in existing clones.
    #[arg(short, long)]
    force: bool,
    /// Only process these apps; repeatable and comma-separated. Matches name, owner/name, or a fork's
    /// upstream owner/name; unmatched names are an error. Libraries are always synced; unselected apps
    /// are skipped, but their clones and forks still serve as git dependencies.
    #[arg(long, value_name = "REPO[,REPO...]", allow_hyphen_values = true)]
    only: Vec<String>,
    /// Clone and sync up to N repos in parallel (1 to 64, default 1); builds and releases stay serial.
    #[arg(short, long, value_name = "N", allow_hyphen_values = true)]
    jobs: Option<String>,
    /// Config file; must exist. Default: $XDG_CONFIG_HOME/craft-builder/config.toml, else
    /// ~/.config/craft-builder/config.toml.
    #[arg(short, long, value_name = "FILE")]
    config: Option<PathBuf>,
    /// Keep the build caches after a release run, so the next one builds faster.
    #[arg(long, conflicts_with_all = ["sync", "build", "clean"])]
    keep_cache: bool,
    /// Show what a run would do to each repo, then exit; changes nothing locally or on GitHub.
    #[arg(short = 'n', long, conflicts_with = "clean")]
    dry_run: bool,
}

impl Options {
    /// Parse `std::env::args`, exit 0 for help, 1 for errors.
    pub fn parse() -> Self {
        match Self::try_parse_from(std::env::args_os()) {
            Ok(opts) => opts,
            Err(err) => {
                let code = i32::from(err.use_stderr());
                let _ = err.print();
                std::process::exit(code);
            }
        }
    }

    pub fn try_parse_from<I, T>(args: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        let raw = Raw::try_parse_from(args)?;
        let fail = |msg: String| Raw::command().error(ErrorKind::ValueValidation, msg);

        let mode = if raw.sync {
            Mode::Sync
        } else if raw.build {
            Mode::Build
        } else if raw.clean {
            Mode::Clean
        } else {
            Mode::Release
        };

        let jobs = raw
            .jobs
            .as_deref()
            .map(|n| {
                parse_jobs(n).ok_or_else(|| {
                    fail(format!(
                        "--jobs needs an integer from 1 to {MAX_JOBS}, got '{n}'."
                    ))
                })
            })
            .transpose()?;

        let only_given = !raw.only.is_empty();
        let only = split_only(&raw.only);
        if only_given && only.is_empty() {
            return Err(fail("--only needs at least one repo name.".into()));
        }

        if mode == Mode::Clean && (raw.force || only_given || jobs.is_some()) {
            return Err(fail("--clean takes no options except --config.".into()));
        }

        Ok(Self {
            mode,
            force: raw.force,
            only,
            jobs,
            config: raw.config,
            keep_cache: raw.keep_cache,
            dry_run: raw.dry_run,
        })
    }
}

/// Above `tokio::sync::Semaphore::MAX_PERMITS` the semaphore panics; more than this is no use anyway.
const MAX_JOBS: usize = 64;

/// Integer from 1 to [`MAX_JOBS`] without leading zeros.
fn parse_jobs(s: &str) -> Option<usize> {
    let valid =
        s.starts_with(|c: char| ('1'..='9').contains(&c)) && s.bytes().all(|b| b.is_ascii_digit());
    if valid {
        s.parse().ok().filter(|&n| n <= MAX_JOBS)
    } else {
        None
    }
}

fn split_only(values: &[String]) -> Vec<String> {
    values
        .iter()
        .flat_map(|v| v.split(','))
        .map(|piece| {
            piece
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect::<String>()
        })
        .filter(|piece| !piece.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Options, clap::Error> {
        Options::try_parse_from(std::iter::once("craft-builder").chain(args.iter().copied()))
    }

    fn msg(args: &[&str]) -> String {
        parse(args).unwrap_err().to_string()
    }

    #[test]
    fn default_mode_is_release() {
        let o = parse(&[]).unwrap();
        assert_eq!(o.mode, Mode::Release);
        assert_eq!(o.jobs, None);
    }

    #[test]
    fn keep_cache_needs_a_release_run() {
        assert!(parse(&["--keep-cache"]).unwrap().keep_cache);
        assert!(parse(&["--build", "--keep-cache"]).is_err());
    }

    #[test]
    fn dry_run_fits_every_mode_but_clean() {
        assert!(parse(&["--sync", "--dry-run"]).unwrap().dry_run);
        assert!(parse(&["--clean", "--dry-run"]).is_err());
    }

    #[test]
    fn same_mode_twice_is_fine() {
        assert_eq!(parse(&["--build", "--build"]).unwrap().mode, Mode::Build);
    }

    #[test]
    fn different_modes_conflict() {
        assert!(parse(&["--sync", "--build"]).is_err());
        assert!(parse(&["--release", "--clean"]).is_err());
    }

    #[test]
    fn jobs_must_be_positive_integer() {
        assert_eq!(parse(&["-j", "4"]).unwrap().jobs, Some(4));
        assert_eq!(parse(&["--jobs=8"]).unwrap().jobs, Some(8));
        assert_eq!(parse(&["-j", "64"]).unwrap().jobs, Some(64));
        for bad in [
            "0",
            "-1",
            "abc",
            "01",
            "",
            "1.5",
            "65",
            "99999999999999999999999",
        ] {
            assert!(
                msg(&["--jobs", bad]).contains("--jobs needs an integer from 1 to 64"),
                "{bad}"
            );
        }
    }

    #[test]
    fn only_splits_and_strips_whitespace() {
        let o = parse(&["--only", "a/b, c d ,,e", "--only=f"]).unwrap();
        assert_eq!(o.only, ["a/b", "cd", "e", "f"]);
    }

    #[test]
    fn only_without_names_is_an_error() {
        assert!(msg(&["--only", " , ,"]).contains("--only needs at least one repo name."));
    }

    #[test]
    fn clean_takes_only_config() {
        assert_eq!(parse(&["--clean"]).unwrap().mode, Mode::Clean);
        let o = parse(&["--clean", "-c", "x.toml"]).unwrap();
        assert_eq!((o.mode, o.config), (Mode::Clean, Some("x.toml".into())));
        for args in [
            &["--clean", "-f"][..],
            &["--clean", "--only", "x"],
            &["--clean", "-j", "1"],
            &["--clean", "-j", "2"],
        ] {
            assert!(msg(args).contains("--clean takes no options except --config."));
        }
    }

    #[test]
    fn config_short_and_long() {
        assert!(parse(&[]).unwrap().config.is_none());
        assert_eq!(
            parse(&["-c", "a.toml"]).unwrap().config,
            Some("a.toml".into())
        );
        assert_eq!(
            parse(&["--config=b.toml"]).unwrap().config,
            Some("b.toml".into())
        );
    }

    #[test]
    fn positional_arguments_are_rejected() {
        assert!(parse(&["dest"]).is_err());
        assert!(parse(&[""]).is_err());
        assert!(parse(&["--clean", "dest"]).is_err());
    }
}
