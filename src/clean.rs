//! `--clean` and the cleanup after a release: delete the build caches.

use crate::build::open_regular_file;
use crate::config::{CACHEDIR_SIGNATURE, Config};
use crate::{gitenv, report};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Why the caches are being cleaned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    /// `--clean`.
    Flag,
    /// The cleanup at the end of a release run.
    AfterRelease,
}

/// A cache directory, whether the user chose it, and the paths that must survive its removal.
struct Cache<'a> {
    label: &'a str,
    dir: &'a Path,
    user_set: bool,
    is_link: bool,
    keep: &'a [&'a Path],
}

#[derive(Debug, PartialEq, Eq)]
enum Plan {
    /// Nothing to remove, or deliberately skipped.
    Nothing,
    Refused,
    Remove(PathBuf),
}

/// True if both caches were removed, skipped or absent; false if one was refused or failed.
pub fn run(cfg: &Config, trigger: Trigger) -> bool {
    let Ok(cwd) = std::env::current_dir() else {
        eprintln!("Error: can't determine the current directory.");
        return false;
    };
    let (dest, build, fonts) = (&*cfg.dest_dir, &*cfg.build_dir, &*cfg.craft_fonts_cache);
    let target_dir = &*cfg.cargo_target_dir;
    let target = Cache {
        label: "cargo target dir",
        dir: target_dir,
        user_set: cfg.cargo_target_dir_user_set,
        is_link: cfg.cargo_target_dir_is_link,
        keep: &[dest, build, fonts],
    };
    let sccache = Cache {
        label: "sccache cache",
        dir: &cfg.sccache_dir,
        user_set: cfg.sccache_dir_user_set,
        is_link: cfg.sccache_dir_is_link,
        keep: &[dest, build, fonts, target_dir],
    };
    let target_plan = plan(&target, trigger, &cfg.home, &cwd);
    let sccache_plan = plan(&sccache, trigger, &cfg.home, &cwd);
    if matches!(sccache_plan, Plan::Remove(_)) {
        stop_sccache_server(cfg);
    }
    let target_ok = execute(target.label, target_plan);
    let sccache_ok = execute(sccache.label, sccache_plan);
    target_ok && sccache_ok
}

fn plan(cache: &Cache, trigger: Trigger, home: &Path, cwd: &Path) -> Plan {
    let Cache {
        label,
        dir,
        user_set,
        is_link,
        keep,
    } = *cache;
    if !dir.exists() {
        println!("No {label} at {}; nothing to remove.", dir.display());
        return Plan::Nothing;
    }
    // `is_link` is from startup, before the path was resolved; a build may have put a link there since.
    let is_link = is_link || dir.is_symlink();
    if user_set && trigger == Trigger::AfterRelease {
        eprintln!(
            "WARNING: not removing the {label} at {}: you set it, so it may be shared. Run `craft-builder --clean` or delete it by hand.",
            dir.display()
        );
        return Plan::Nothing;
    }
    if is_link && trigger == Trigger::AfterRelease {
        eprintln!(
            "WARNING: not removing the {label} at {}: it is a symlink. Delete it by hand.",
            dir.display()
        );
        return Plan::Nothing;
    }
    if is_link {
        eprintln!(
            "Error: refusing to remove the {label} at {}: it is a symlink. Delete it by hand.",
            dir.display()
        );
        return Plan::Refused;
    }
    let Ok(resolved) = dir.canonicalize() else {
        eprintln!("Error: can't resolve the {label} at {}.", dir.display());
        return Plan::Refused;
    };
    if is_protected(dir, home, cwd, keep) {
        eprintln!(
            "Error: refusing to remove the {label} at {}.",
            resolved.display()
        );
        return Plan::Refused;
    }
    if user_set && !has_cachedir_tag(&resolved) {
        eprintln!(
            "Error: refusing to remove the {label} at {}: you set it and it has no valid CACHEDIR.TAG. Delete it by hand.",
            resolved.display()
        );
        return Plan::Refused;
    }
    Plan::Remove(resolved)
}

/// Whether `dir/CACHEDIR.TAG` is a regular file that starts with the standard signature.
fn has_cachedir_tag(dir: &Path) -> bool {
    let mut start = Vec::new();
    open_regular_file(&dir.join("CACHEDIR.TAG")).is_ok_and(|tag| {
        tag.take(CACHEDIR_SIGNATURE.len() as u64)
            .read_to_end(&mut start)
            .is_ok()
    }) && start == CACHEDIR_SIGNATURE.as_bytes()
}

fn stop_sccache_server(cfg: &Config) {
    let wrapper = &cfg.rustc_wrapper;
    if Path::new(wrapper)
        .file_name()
        .is_none_or(|n| n != "sccache")
    {
        return;
    }
    let mut cmd = Command::new(wrapper);
    gitenv::apply_sccache(&mut cmd, cfg);
    match report::output_with_timeout(cmd.arg("--stop-server"), report::CONTROL_TIMEOUT) {
        Ok(out) if out.status.success() => {}
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if !is_no_server(&stderr) {
                eprintln!(
                    "WARNING: `{wrapper} --stop-server` failed ({}): {}; it may still use the cache.",
                    out.status,
                    stderr.trim()
                );
            }
        }
        Err(err) => eprintln!("WARNING: can't run `{wrapper} --stop-server`: {err}"),
    }
}

/// Whether sccache's `--stop-server` error says there was no server to stop, which is no problem.
fn is_no_server(stderr: &str) -> bool {
    stderr.contains("couldn't connect to server")
}

/// True unless the plan was refused or the removal failed.
fn execute(label: &str, plan: Plan) -> bool {
    let Plan::Remove(path) = plan else {
        return plan == Plan::Nothing;
    };
    println!("Removing {label}: {}", path.display());
    let removed = if path.is_dir() {
        std::fs::remove_dir_all(&path)
    } else {
        std::fs::remove_file(&path)
    };
    if let Err(err) = removed {
        eprintln!("Error: failed to remove {}: {err}", path.display());
        return false;
    }
    true
}

fn variants(path: &Path) -> Vec<PathBuf> {
    let mut all = vec![path.to_owned()];
    all.extend(path.canonicalize().ok().filter(|c| c != path));
    all
}

/// Whether deleting `path` is unsafe: it is relative, `/`, `home`, `cwd` or an ancestor of
/// either, equal to or inside any `keep` path, or an ancestor of one. Compared both
/// lexically and canonicalized.
pub fn is_protected(path: &Path, home: &Path, cwd: &Path, keep: &[&Path]) -> bool {
    if !path.is_absolute() {
        return true;
    }
    let survivors: Vec<PathBuf> = [home, cwd]
        .into_iter()
        .chain(keep.iter().copied())
        .flat_map(variants)
        .collect();
    let keep_dirs: Vec<PathBuf> = keep.iter().copied().flat_map(variants).collect();
    variants(path).iter().any(|p| {
        p == Path::new("/")
            || survivors.iter().any(|s| s.starts_with(p))
            || keep_dirs.iter().any(|k| p.starts_with(k))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CWD: &str = "/nowhere/cwd";

    #[test]
    fn only_a_missing_server_is_not_a_stop_failure() {
        let no_server = "Stopping sccache server...\nsccache: error: couldn't connect to server\nsccache: caused by: Connection refused (os error 111)\n";
        assert!(is_no_server(no_server));
        assert!(!is_no_server(
            "sccache: error: Failed to stop server: timed out\n"
        ));
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("craft-builder-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn cache<'a>(dir: &'a Path, user_set: bool, keep: &'a [&'a Path]) -> Cache<'a> {
        Cache {
            label: "cache",
            dir,
            user_set,
            is_link: false,
            keep,
        }
    }

    fn plan_in(cache: &Cache, trigger: Trigger, home: &Path) -> Plan {
        plan(cache, trigger, home, Path::new(CWD))
    }

    #[test]
    fn refuses_root_and_home() {
        let home = scratch("home");
        for dir in [Path::new("/"), &home] {
            assert_eq!(
                plan_in(&cache(dir, false, &[]), Trigger::Flag, &home),
                Plan::Refused
            );
        }
        assert!(home.exists());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn missing_is_fine_and_default_dir_is_removed() {
        let home = scratch("home2");
        let dir = home.join("cache");
        let missing = cache(&dir, false, &[]);
        assert_eq!(plan_in(&missing, Trigger::Flag, &home), Plan::Nothing);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        for trigger in [Trigger::Flag, Trigger::AfterRelease] {
            let plan = plan_in(&cache(&dir, false, &[]), trigger, &home);
            assert_eq!(plan, Plan::Remove(dir.canonicalize().unwrap()));
        }
        assert!(execute(
            "cache",
            plan_in(&cache(&dir, false, &[]), Trigger::Flag, &home)
        ));
        assert!(!dir.exists());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn user_set_dir_needs_cachedir_tag_and_is_skipped_after_release() {
        let home = scratch("home3");
        let dir = home.join("cache");
        std::fs::create_dir_all(&dir).unwrap();
        let user = cache(&dir, true, &[]);
        assert_eq!(plan_in(&user, Trigger::Flag, &home), Plan::Refused);
        assert_eq!(plan_in(&user, Trigger::AfterRelease, &home), Plan::Nothing);
        std::fs::write(dir.join("CACHEDIR.TAG"), "").unwrap();
        assert_eq!(plan_in(&user, Trigger::Flag, &home), Plan::Refused);
        std::fs::write(
            dir.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc5",
        )
        .unwrap();
        assert_eq!(plan_in(&user, Trigger::Flag, &home), Plan::Refused);
        std::fs::write(
            dir.join("CACHEDIR.TAG"),
            format!("{CACHEDIR_SIGNATURE}\n# x\n"),
        )
        .unwrap();
        assert_eq!(
            plan_in(&user, Trigger::Flag, &home),
            Plan::Remove(dir.canonicalize().unwrap())
        );
        assert_eq!(plan_in(&user, Trigger::AfterRelease, &home), Plan::Nothing);
        std::fs::rename(dir.join("CACHEDIR.TAG"), home.join("tag")).unwrap();
        std::os::unix::fs::symlink(home.join("tag"), dir.join("CACHEDIR.TAG")).unwrap();
        assert_eq!(plan_in(&user, Trigger::Flag, &home), Plan::Refused);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn cache_root_swapped_for_a_symlink_is_not_followed() {
        let home = scratch("home4");
        let (real, link) = (home.join("real"), home.join("link"));
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        for user_set in [false, true] {
            let plan = plan_in(&cache(&link, user_set, &[]), Trigger::Flag, &home);
            assert_eq!(plan, Plan::Refused, "user_set={user_set}");
            let plan = plan_in(&cache(&link, user_set, &[]), Trigger::AfterRelease, &home);
            assert_eq!(plan, Plan::Nothing, "user_set={user_set}");
        }
        assert!(real.exists());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn protects_home_ancestors_and_kept_paths() {
        let (home, cwd) = (Path::new("/h/u"), Path::new(CWD));
        let keep = [Path::new("/h/u/repos/forks"), Path::new("/b/builds")];
        for p in [
            "/",
            "/h",
            "/h/u",
            "/h/u/repos",
            "/h/u/repos/forks",
            "/b",
            "/b/builds",
        ] {
            assert!(is_protected(Path::new(p), home, cwd, &keep), "{p}");
        }
        for p in ["/h/u/cache", "/b/other", "/h/user"] {
            assert!(!is_protected(Path::new(p), home, cwd, &keep), "{p}");
        }
    }

    #[test]
    fn protects_paths_inside_a_keep_dir() {
        let keep = [Path::new("/h/u/repos/forks"), Path::new("/b/builds")];
        for p in ["/h/u/repos/forks/x", "/b/builds/a/b"] {
            assert!(
                is_protected(Path::new(p), Path::new("/h/u"), Path::new(CWD), &keep),
                "{p}"
            );
        }
    }

    #[test]
    fn protects_relative_paths() {
        let (home, cwd) = (Path::new("/h/u"), Path::new(CWD));
        for p in ["cache", "./cache", "../cache", "", "~/cache"] {
            assert!(is_protected(Path::new(p), home, cwd, &[]), "{p}");
        }
    }

    #[test]
    fn protects_cwd_and_its_ancestors_only() {
        let (home, cwd) = (Path::new("/h/u"), Path::new("/w/proj/sub"));
        for p in ["/w", "/w/proj", "/w/proj/sub"] {
            assert!(is_protected(Path::new(p), home, cwd, &[]), "{p}");
        }
        for p in ["/w/proj/sub/target", "/w/other", "/w/proj/subx"] {
            assert!(!is_protected(Path::new(p), home, cwd, &[]), "{p}");
        }
    }

    #[test]
    fn protects_through_symlinks() {
        let root = scratch("link");
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&home, &link).unwrap();
        let cwd = Path::new(CWD);
        assert!(is_protected(&link, Path::new("/nowhere"), cwd, &[&home]));
        assert_eq!(
            plan_in(&cache(&link, false, &[]), Trigger::Flag, &home),
            Plan::Refused
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
