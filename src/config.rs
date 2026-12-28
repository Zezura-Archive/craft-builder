//! Config file, environment variables and defaults.

use crate::cli::{Mode, Options};
use crate::repo::validate_segment;
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Deserialize;
use std::collections::HashSet;
use std::ffi::OsString;
use std::io::ErrorKind::NotFound;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Config {
    pub home: PathBuf,
    pub build: bool,
    pub release: bool,
    pub force: bool,
    pub jobs: usize,
    pub keep_cache: bool,
    /// `--only` names as given (case preserved).
    pub only: Vec<String>,
    pub dest_dir: PathBuf,
    /// Default parent of the caches; owned by the user, never written by builds.
    pub cache_root: PathBuf,
    pub build_dir: PathBuf,
    pub cargo_target_dir: PathBuf,
    /// `CARGO_TARGET_DIR` was set, so the dir may be shared with other projects.
    pub cargo_target_dir_user_set: bool,
    /// The path given is a symlink, which `prepare_dirs` resolves; cleanup refuses it.
    pub cargo_target_dir_is_link: bool,
    /// Empty means no wrapper.
    pub rustc_wrapper: String,
    pub craft_fonts_cache: PathBuf,
    pub sccache_dir: PathBuf,
    /// `SCCACHE_DIR` was set, so the dir may be shared with other projects.
    pub sccache_dir_user_set: bool,
    /// As `cargo_target_dir_is_link`.
    pub sccache_dir_is_link: bool,
    pub sccache_cache_size: String,
    pub fork_owner: String,
    pub apps: Vec<String>,
    /// Bare repo names in `fork_owner`; synced before apps, never built.
    pub libraries: Vec<String>,
    pub config_path: Option<PathBuf>,
}

/// `config.toml`: the repos to process and directories that override the defaults.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileConfig {
    pub build_dir: Option<PathBuf>,
    pub clone_dir: Option<PathBuf>,
    pub fork_owner: Option<String>,
    #[serde(default)]
    pub apps: Vec<String>,
    #[serde(default)]
    pub libraries: Vec<String>,
    #[serde(skip)]
    pub path: Option<PathBuf>,
}

impl FileConfig {
    /// Read `--config`, else `$XDG_CONFIG_HOME/craft-builder/config.toml` if it exists.
    pub fn load(
        explicit: Option<&Path>,
        home: &Path,
        get: impl Fn(&str) -> Option<String>,
    ) -> Result<Self> {
        let path = match explicit {
            Some(path) => path.to_owned(),
            None => {
                let base = get("XDG_CONFIG_HOME")
                    .filter(|v| !v.is_empty())
                    .map_or_else(|| home.join(".config"), PathBuf::from);
                let path = base.join("craft-builder/config.toml");
                if path.symlink_metadata().is_err_and(|e| e.kind() == NotFound) {
                    return Ok(Self::default());
                }
                path
            }
        };
        let text = std::fs::read_to_string(&path)
            .map_err(|e| anyhow!("cannot read config file {}: {e}", path.display()))?;
        let file: Self = toml::from_str(&text)
            .map_err(|e| anyhow!("invalid config file {}: {e}", path.display()))?;
        let expand = |key: &str, dir: Option<PathBuf>| {
            let dir = dir.map(|d| expand_tilde(&d, home));
            ensure!(
                dir.as_ref().is_none_or(|d| d.is_absolute()),
                "invalid config file {}: {key} must be an absolute path or start with ~/",
                path.display()
            );
            Ok(dir)
        };
        file.validate_names()
            .map_err(|e| anyhow!("invalid config file {}: {e}", path.display()))?;
        Ok(Self {
            build_dir: expand("build_dir", file.build_dir)?,
            clone_dir: expand("clone_dir", file.clone_dir)?,
            path: Some(path.clone()),
            ..file
        })
    }

    fn validate_names(&self) -> Result<()> {
        if let Some(owner) = &self.fork_owner {
            validate_segment("fork_owner", owner).map_err(anyhow::Error::msg)?;
        }
        let mut seen = HashSet::new();
        for name in self.libraries.iter().chain(&self.apps) {
            validate_segment("repository name", name).map_err(anyhow::Error::msg)?;
            if !seen.insert(name.to_lowercase()) {
                bail!("'{name}' is listed more than once in apps and libraries");
            }
        }
        Ok(())
    }
}

fn expand_tilde(path: &Path, home: &Path) -> PathBuf {
    match path.strip_prefix("~") {
        Ok(rest) => home.join(rest),
        Err(_) => path.to_owned(),
    }
}

/// Ignores a trailing slash, which would make the check follow the link.
fn is_link(path: &Path) -> bool {
    path.components().collect::<PathBuf>().is_symlink()
}

impl Config {
    pub fn from_env(opts: &Options) -> Result<Self> {
        let home = std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| anyhow!("HOME is not set."))?;
        ensure_utf8_env(|k| std::env::var_os(k))?;
        let get = |k: &str| std::env::var(k).ok();
        let file = FileConfig::load(opts.config.as_deref(), &home, get)?;
        let cfg = Self::from_lookup(opts, &file, &home, get);
        ensure!(
            cfg.craft_fonts_cache.is_absolute(),
            "CRAFT_FONTS_CACHE must be an absolute path."
        );
        Ok(cfg)
    }

    /// Precedence: command line, config file, default; settings without a config key come from the environment.
    pub fn from_lookup(
        opts: &Options,
        file: &FileConfig,
        home: &Path,
        get: impl Fn(&str) -> Option<String>,
    ) -> Self {
        let nonempty = |key: &str| get(key).filter(|v| !v.is_empty());
        let path_or = |key: &str, default: PathBuf| nonempty(key).map_or(default, PathBuf::from);
        let cache = home.join(".cache/craft-forks");
        let cargo_target_dir = path_or("CARGO_TARGET_DIR", cache.join("target"));
        let sccache_dir = path_or("SCCACHE_DIR", cache.join("sccache"));

        Self {
            home: home.to_owned(),
            build: matches!(opts.mode, Mode::Build | Mode::Release),
            release: opts.mode == Mode::Release,
            force: opts.force,
            jobs: opts.jobs.unwrap_or(1),
            keep_cache: opts.keep_cache,
            only: opts.only.clone(),
            dest_dir: file
                .clone_dir
                .clone()
                .unwrap_or_else(|| home.join("repos/craft-apps")),
            cache_root: cache.clone(),
            build_dir: file
                .build_dir
                .clone()
                .unwrap_or_else(|| home.join("builds/craft-apps")),
            cargo_target_dir_is_link: is_link(&cargo_target_dir),
            cargo_target_dir,
            cargo_target_dir_user_set: nonempty("CARGO_TARGET_DIR").is_some(),
            rustc_wrapper: get("RUSTC_WRAPPER").unwrap_or_else(|| "sccache".into()),
            craft_fonts_cache: path_or("CRAFT_FONTS_CACHE", cache.join("craft-fonts")),
            sccache_dir_is_link: is_link(&sccache_dir),
            sccache_dir,
            sccache_dir_user_set: nonempty("SCCACHE_DIR").is_some(),
            sccache_cache_size: nonempty("SCCACHE_CACHE_SIZE").unwrap_or_else(|| "30G".into()),
            fork_owner: file
                .fork_owner
                .clone()
                .unwrap_or_else(|| "Zezura-Archive".into()),
            apps: file.apps.clone(),
            libraries: file.libraries.clone(),
            config_path: file.path.clone(),
        }
    }

    pub fn ensure_repos_listed(&self) -> Result<()> {
        if !self.apps.is_empty() || !self.libraries.is_empty() {
            return Ok(());
        }
        let place = match &self.config_path {
            Some(path) => format!("The config file {} lists none", path.display()),
            None => "No config file was found (see --config)".to_owned(),
        };
        bail!(
            "{place}. Add `apps = [\"name\"]` and/or `libraries = [\"name\"]` (repo names in the org)."
        );
    }

    /// Create, canonicalise and check the writable directories.
    pub fn prepare_dirs(&mut self) -> Result<()> {
        self.dest_dir = writable_dir(&self.dest_dir, "destination directory")?;
        if self.build {
            self.build_dir = writable_dir(&self.build_dir, "build directory")?;
            self.cargo_target_dir =
                writable_cache_dir(&self.cargo_target_dir, "cargo target directory")?;
            self.sccache_dir = writable_cache_dir(&self.sccache_dir, "sccache directory")?;
        }
        if std::env::var_os("WSL_DISTRO_NAME").is_some() {
            for (what, dir) in self.windows_drive_dirs() {
                eprintln!(
                    "WARNING: the {what} {} is on a Windows drive; git and cargo are much slower there than on the WSL filesystem.",
                    dir.display()
                );
            }
        }
        Ok(())
    }

    /// The source and cache dirs this run uses that are under `/mnt` (Windows drives on WSL).
    fn windows_drive_dirs(&self) -> Vec<(&'static str, &Path)> {
        let mut dirs = vec![("destination directory", self.dest_dir.as_path())];
        if self.build {
            dirs.push(("cargo target directory", &self.cargo_target_dir));
            dirs.push(("sccache directory", &self.sccache_dir));
        }
        dirs.retain(|(_, dir)| dir.starts_with("/mnt"));
        dirs
    }
}

/// The variables `from_lookup` and `FileConfig::load` read; a non-UTF-8 value is an error, not "unset".
const ENV_KEYS: [&str; 6] = [
    "XDG_CONFIG_HOME",
    "CARGO_TARGET_DIR",
    "RUSTC_WRAPPER",
    "CRAFT_FONTS_CACHE",
    "SCCACHE_DIR",
    "SCCACHE_CACHE_SIZE",
];

fn ensure_utf8_env(get: impl Fn(&str) -> Option<OsString>) -> Result<()> {
    for key in ENV_KEYS {
        if get(key).is_some_and(|v| v.to_str().is_none()) {
            bail!("{key} is not valid UTF-8.");
        }
    }
    Ok(())
}

/// First line of a `CACHEDIR.TAG` (<https://bford.info/cachedir/>), which `--clean` requires in a directory you set.
pub const CACHEDIR_SIGNATURE: &str = "Signature: 8a477f597d28d172789f06886806bc55";

/// Like [`writable_dir`], and marks a directory it creates as a cache with a `CACHEDIR.TAG`.
/// Cargo tags only the per-platform subdirectories, not their parent; a directory that already existed is left alone.
fn writable_cache_dir(dir: &Path, what: &str) -> Result<PathBuf> {
    let existed = dir.exists();
    let resolved = writable_dir(dir, what)?;
    if !existed {
        let tag = resolved.join("CACHEDIR.TAG");
        std::fs::write(
            &tag,
            format!(
                "{CACHEDIR_SIGNATURE}\n# This directory is a cache created by craft-builder.\n"
            ),
        )
        .with_context(|| format!("failed to write {}", tag.display()))?;
    }
    Ok(resolved)
}

fn writable_dir(dir: &Path, what: &str) -> Result<PathBuf> {
    let not_writable = || format!("{what} is not writable: {}", dir.display());
    std::fs::create_dir_all(dir).with_context(not_writable)?;
    let resolved = dir.canonicalize().with_context(not_writable)?;
    let probe = resolved.join(format!(".craft-builder-probe-{}", std::process::id()));
    std::fs::File::create(&probe).with_context(not_writable)?;
    let _ = std::fs::remove_file(probe);
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;
    use std::collections::HashMap;

    fn config(env: &[(&str, &str)]) -> Config {
        config_with(&FileConfig::default(), env)
    }

    fn config_with(file: &FileConfig, env: &[(&str, &str)]) -> Config {
        let env: HashMap<String, String> = env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Config::from_lookup(&Options::default(), file, Path::new("/home/u"), |k| {
            env.get(k).cloned()
        })
    }

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("craft-builder-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn config_file_dirs_must_be_absolute() {
        let err = load_text("relative", "build_dir = \"builds\"\n").unwrap_err();
        assert!(err.to_string().contains("build_dir must be"), "{err}");
        assert!(load_text("other-home", "clone_dir = \"~other/x\"\n").is_err());
    }

    #[test]
    fn broken_default_config_link_is_an_error() {
        let tmp = TempDir::new();
        let dir = tmp.join(".config/craft-builder");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(FileConfig::load(None, &tmp, |_| None).is_ok());
        std::os::unix::fs::symlink("missing", dir.join("config.toml")).unwrap();
        assert!(FileConfig::load(None, &tmp, |_| None).is_err());
    }

    #[test]
    fn linked_cache_is_remembered_after_dirs_are_resolved() {
        let tmp = TempDir::new();
        let real = tmp.join("real");
        std::fs::create_dir(&real).unwrap();
        let link = tmp.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(is_link(&link));
        assert!(is_link(&link.join("")));
        assert!(!is_link(&real));
    }

    #[test]
    fn config_file_sets_dirs_and_expands_tilde() {
        let dir = scratch_dir("cfg");
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            "build_dir = \"~/builds/craft-apps/\"\nclone_dir = \"/r/apps\"\n",
        )
        .unwrap();
        let file = FileConfig::load(Some(&path), Path::new("/home/u"), |_| None).unwrap();
        let c = config_with(&file, &[]);
        assert_eq!(c.build_dir, Path::new("/home/u/builds/craft-apps"));
        assert_eq!(c.dest_dir, Path::new("/r/apps"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn config_file_is_found_under_xdg_config_home() {
        let dir = scratch_dir("xdg");
        std::fs::create_dir_all(dir.join("craft-builder")).unwrap();
        std::fs::write(
            dir.join("craft-builder/config.toml"),
            "clone_dir = \"/r\"\n",
        )
        .unwrap();
        let xdg = dir.to_str().unwrap().to_owned();
        let file = FileConfig::load(None, Path::new("/home/u"), |k| {
            (k == "XDG_CONFIG_HOME").then(|| xdg.clone())
        })
        .unwrap();
        assert_eq!(file.clone_dir.as_deref(), Some(Path::new("/r")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_default_config_is_fine_missing_explicit_is_an_error() {
        let home = Path::new("/nonexistent-home");
        let file = FileConfig::load(None, home, |_| None).unwrap();
        assert!(file.build_dir.is_none() && file.clone_dir.is_none());
        assert!(FileConfig::load(Some(&home.join("c.toml")), home, |_| None).is_err());
    }

    #[test]
    fn config_file_rejects_unknown_keys() {
        let dir = scratch_dir("unknown");
        let path = dir.join("config.toml");
        for key in ["dest_dir", "org"] {
            std::fs::write(&path, format!("{key} = \"/x\"\n")).unwrap();
            assert!(FileConfig::load(Some(&path), Path::new("/h"), |_| None).is_err());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn config_file_sets_dirs_and_env_does_not() {
        let file = FileConfig {
            build_dir: Some("/f/build".into()),
            clone_dir: Some("/f/clone".into()),
            ..FileConfig::default()
        };
        let c = Config::from_lookup(&Options::default(), &file, Path::new("/h"), |k| {
            matches!(k, "BUILD_DIR" | "FORK_OWNER").then(|| "/env".to_owned())
        });
        assert_eq!(c.dest_dir, Path::new("/f/clone"));
        assert_eq!(c.build_dir, Path::new("/f/build"));
        assert_eq!(c.fork_owner, "Zezura-Archive");
    }

    #[test]
    fn defaults() {
        let c = config(&[]);
        assert_eq!(c.fork_owner, "Zezura-Archive");
        assert_eq!(c.dest_dir, Path::new("/home/u/repos/craft-apps"));
        assert_eq!(c.build_dir, Path::new("/home/u/builds/craft-apps"));
        assert_eq!(
            c.cargo_target_dir,
            Path::new("/home/u/.cache/craft-forks/target")
        );
        assert_eq!(
            c.craft_fonts_cache,
            Path::new("/home/u/.cache/craft-forks/craft-fonts")
        );
        assert_eq!(
            c.sccache_dir,
            Path::new("/home/u/.cache/craft-forks/sccache")
        );
        assert!(!c.cargo_target_dir_user_set && !c.sccache_dir_user_set);
        assert_eq!(c.sccache_cache_size, "30G");
        assert_eq!(
            config(&[("SCCACHE_CACHE_SIZE", "50G")]).sccache_cache_size,
            "50G"
        );
        assert!(c.build && c.release);
    }

    fn load_text(name: &str, text: &str) -> Result<FileConfig> {
        let dir = scratch_dir(name);
        let path = dir.join("config.toml");
        std::fs::write(&path, text).unwrap();
        let file = FileConfig::load(Some(&path), Path::new("/h"), |_| None);
        std::fs::remove_dir_all(dir).unwrap();
        file
    }

    #[test]
    fn windows_drive_dirs_are_those_under_mnt() {
        let mut c = config(&[
            ("CARGO_TARGET_DIR", "/mnt/c/target"),
            ("SCCACHE_DIR", "/mnt2/s"),
        ]);
        let names = |c: &Config| -> Vec<&str> {
            c.windows_drive_dirs()
                .into_iter()
                .map(|(what, _)| what)
                .collect()
        };
        assert_eq!(names(&c), ["cargo target directory"]);
        c.build = false;
        assert!(names(&c).is_empty());
    }

    #[test]
    fn config_file_sets_fork_owner_apps_and_libraries() {
        let file = load_text(
            "repos",
            "fork_owner = \"Acme\"\napps = [\"filmcraft\", \"effectcraft\"]\nlibraries = [\"egui\"]\n",
        )
        .unwrap();
        let c = config_with(&file, &[]);
        assert_eq!(c.fork_owner, "Acme");
        assert_eq!(c.apps, ["filmcraft", "effectcraft"]);
        assert_eq!(c.libraries, ["egui"]);
        assert!(c.config_path.is_some());
        assert!(c.ensure_repos_listed().is_ok());
    }

    #[test]
    fn duplicate_or_overlapping_names_are_errors() {
        let err = load_text("dup", "apps = [\"a\", \"a\"]\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("'a' is listed more than once"), "{err}");
        assert!(load_text("overlap", "apps = [\"a\"]\nlibraries = [\"A\"]\n").is_err());
    }

    #[test]
    fn unsafe_names_are_errors() {
        for bad in ["o/a", "..", "a b", ""] {
            assert!(
                load_text("unsafe", &format!("apps = [\"{bad}\"]\n")).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn empty_lists_error_names_the_file_or_its_absence() {
        let none = config(&[]);
        let err = none.ensure_repos_listed().unwrap_err().to_string();
        assert!(err.starts_with("No config file was found"), "{err}");
        let file = FileConfig {
            path: Some("/c/config.toml".into()),
            ..FileConfig::default()
        };
        let err = config_with(&file, &[])
            .ensure_repos_listed()
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("/c/config.toml") && err.contains("apps"),
            "{err}"
        );
    }

    #[test]
    fn rustc_wrapper_empty_stays_empty_unset_is_sccache() {
        assert_eq!(config(&[("RUSTC_WRAPPER", "")]).rustc_wrapper, "");
        assert_eq!(config(&[]).rustc_wrapper, "sccache");
        assert_eq!(
            config(&[("RUSTC_WRAPPER", "ccache")]).rustc_wrapper,
            "ccache"
        );
    }

    #[test]
    fn cache_dirs_from_the_environment_are_user_set() {
        let c = config(&[("SCCACHE_DIR", "/s"), ("CARGO_TARGET_DIR", "/t")]);
        assert_eq!(c.sccache_dir, Path::new("/s"));
        assert_eq!(c.cargo_target_dir, Path::new("/t"));
        assert!(c.sccache_dir_user_set && c.cargo_target_dir_user_set);
        let c = config(&[("SCCACHE_DIR", ""), ("XDG_CACHE_HOME", "/x")]);
        assert_eq!(
            c.sccache_dir,
            Path::new("/home/u/.cache/craft-forks/sccache")
        );
        assert!(!c.sccache_dir_user_set);
    }

    #[test]
    fn non_utf8_env_value_is_an_error() {
        use std::os::unix::ffi::OsStringExt;
        let bad = OsString::from_vec(vec![b'/', 0xff]);
        let err = ensure_utf8_env(|k| (k == "SCCACHE_DIR").then(|| bad.clone()))
            .unwrap_err()
            .to_string();
        assert_eq!(err, "SCCACHE_DIR is not valid UTF-8.");
        assert!(ensure_utf8_env(|k| (k == "HOME").then(|| bad.clone())).is_ok());
        assert!(ensure_utf8_env(|_| Some("/ok".into())).is_ok());
    }

    #[test]
    fn cache_dir_is_tagged_only_when_created() {
        let root = scratch_dir("cachetag");
        let new = writable_cache_dir(&root.join("new/cache"), "cache").unwrap();
        let tag = std::fs::read_to_string(new.join("CACHEDIR.TAG")).unwrap();
        assert!(tag.starts_with(CACHEDIR_SIGNATURE), "{tag}");
        assert!(tag.contains("craft-builder"), "{tag}");
        let existing = writable_cache_dir(&root, "cache").unwrap();
        assert!(!existing.join("CACHEDIR.TAG").exists());
        let plain = writable_dir(&root.join("plain"), "dir").unwrap();
        assert!(!plain.join("CACHEDIR.TAG").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unsafe_fork_owner_is_an_error() {
        assert!(load_text("owner", "fork_owner = \"Acme-Co\"\napps = [\"a\"]\n").is_ok());
        for bad in ["a/b", "..", "a b", "", "x?y"] {
            let text = format!("fork_owner = \"{bad}\"\napps = [\"a\"]\n");
            assert!(load_text("owner", &text).is_err(), "{bad}");
        }
    }
}
