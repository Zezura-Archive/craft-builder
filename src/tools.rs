//! Required external commands.

use crate::config::Config;
use anyhow::{Result, bail};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// Also accepts a path containing `/`.
fn find_in_path(name: &str) -> Option<PathBuf> {
    let is_exec = |p: &Path| {
        p.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if name.contains('/') {
        return is_exec(Path::new(name)).then(|| PathBuf::from(name));
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|p| is_exec(p))
}

/// Fail on the first missing command: `git`, plus the build toolchain when building.
pub fn require_commands(cfg: &Config) -> Result<()> {
    let mut needed = vec!["git"];
    if cfg.build {
        needed.extend(["cargo", "cargo-zigbuild", "zig", "cargo-xwin"]);
        if !cfg.rustc_wrapper.is_empty() {
            needed.push(&cfg.rustc_wrapper);
        }
    }
    for cmd in needed {
        if find_in_path(cmd).is_none() {
            bail!(
                "required command '{cmd}' not found in PATH (use the Nix package or devShell of craft-builder)."
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, Permissions};

    #[test]
    fn a_path_must_be_an_executable_file() {
        let dir = std::env::temp_dir().join(format!("craft-builder-tools-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("tool");
        fs::write(&file, "").unwrap();
        let find = |p: &Path| find_in_path(p.to_str().unwrap());

        fs::set_permissions(&file, Permissions::from_mode(0o644)).unwrap();
        assert_eq!(find(&file), None);
        fs::set_permissions(&file, Permissions::from_mode(0o755)).unwrap();
        assert_eq!(find(&file), Some(file.clone()));
        assert_eq!(find(&dir), None);
        assert_eq!(find(&dir.join("missing")), None);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_bare_name_is_looked_up_in_path() {
        assert!(find_in_path("git").is_some_and(|p| p.ends_with("git") && p.is_absolute()));
        assert_eq!(find_in_path("craft-builder-no-such-command"), None);
    }

    #[test]
    fn build_tools_are_required_only_when_building() {
        let mut cfg = Config::from_lookup(
            &Default::default(),
            &Default::default(),
            Path::new("/home/u"),
            |_| None,
        );
        cfg.rustc_wrapper = "/nonexistent/wrapper".to_owned();
        cfg.build = true;
        assert!(require_commands(&cfg).is_err());
        cfg.build = false;
        require_commands(&cfg).unwrap();
    }
}
