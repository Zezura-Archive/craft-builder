//! What a repo builds: binary, library, Windows-only library or nothing.

use crate::gitenv::GitEnv;
use anyhow::{Context, Result, bail};
use cargo_metadata::{Metadata, Package, PackageId, TargetKind};
use std::collections::HashSet;
use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuildKind {
    /// A package named like the repo has a `bin` target of that name.
    Bin,
    /// Library targets, built with `--lib`.
    Lib,
    /// Every library package declares only `windows` docs.rs targets.
    WindowsLib,
    /// No binary or library targets.
    None,
}

/// What to build in a repo.
#[derive(Clone, Copy, Debug)]
pub struct RepoBuild {
    pub kind: BuildKind,
    /// Library builds pass `--workspace`.
    pub workspace: bool,
}

pub fn repo_build(dir: &Path, name: &str, env: &GitEnv) -> Result<RepoBuild> {
    if !dir.join("Cargo.toml").exists() {
        return Ok(RepoBuild {
            kind: BuildKind::None,
            workspace: false,
        });
    }
    let meta = read_metadata(dir, env)?;
    Ok(RepoBuild {
        kind: classify(&meta, name),
        workspace: !narrows_default_members(&meta),
    })
}

/// Reads `cargo metadata` for all workspace members; also used by release.
pub fn read_metadata(dir: &Path, env: &GitEnv) -> Result<Metadata> {
    let out = metadata_command(dir, env)
        .output()
        .context("failed to run cargo metadata")?;
    if !out.status.success() {
        bail!(
            "cargo metadata failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim_end()
        );
    }
    serde_json::from_slice(&out.stdout).context("failed to parse cargo metadata output")
}

fn metadata_command(dir: &Path, env: &GitEnv) -> Command {
    let mut cmd = Command::new("cargo");
    cmd.args(["metadata", "--no-deps", "--format-version", "1", "--locked"])
        .current_dir(dir)
        .stdin(Stdio::null());
    env.apply_cargo(&mut cmd);
    cmd
}

/// `Bin` if the package named `name` has a `bin` target of that name; else `None` without library packages,
/// `WindowsLib` if every library package declares only `windows` docs.rs targets, else `Lib`.
pub fn classify(meta: &Metadata, name: &str) -> BuildKind {
    let is_bin = meta
        .packages
        .iter()
        .filter(|p| p.name == name)
        .flat_map(|p| &p.targets)
        .any(|t| t.name == name && t.kind.contains(&TargetKind::Bin));
    if is_bin {
        return BuildKind::Bin;
    }
    let mut libs = meta
        .packages
        .iter()
        .filter(|p| has_lib_target(p))
        .peekable();
    if libs.peek().is_none() {
        BuildKind::None
    } else if libs.all(windows_only_docs_targets) {
        BuildKind::WindowsLib
    } else {
        BuildKind::Lib
    }
}

/// Whether the workspace declares `default-members` that differ from cargo's implicit default
/// (the root package, or every member of a virtual workspace).
fn narrows_default_members(meta: &Metadata) -> bool {
    if !meta.workspace_default_members.is_available() {
        return false;
    }
    let implied: HashSet<&PackageId> = match meta.root_package() {
        Some(root) => HashSet::from([&root.id]),
        None => meta.workspace_members.iter().collect(),
    };
    meta.workspace_default_members
        .iter()
        .collect::<HashSet<_>>()
        != implied
}

fn has_lib_target(pkg: &Package) -> bool {
    pkg.targets.iter().flat_map(|t| &t.kind).any(|k| {
        matches!(
            k,
            TargetKind::Lib | TargetKind::RLib | TargetKind::ProcMacro
        )
    })
}

fn windows_only_docs_targets(pkg: &Package) -> bool {
    pkg.metadata
        .pointer("/docs/rs/targets")
        .and_then(|t| t.as_array())
        .is_some_and(|t| {
            !t.is_empty()
                && t.iter()
                    .all(|e| e.as_str().is_some_and(|s| s.contains("windows")))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn target(name: &str, kind: &str) -> Value {
        json!({"name": name, "kind": [kind], "crate_types": [kind], "src_path": "/x/src/lib.rs",
               "edition": "2021", "doctest": true, "test": true, "doc": true})
    }

    fn package(name: &str, targets: Vec<Value>, docs_targets: Option<Value>) -> Value {
        let metadata =
            docs_targets.map_or(Value::Null, |t| json!({"docs": {"rs": {"targets": t}}}));
        json!({"name": name, "version": "0.1.0", "id": format!("path+file:///x/{name}#0.1.0"),
               "source": null, "dependencies": [], "targets": targets, "features": {},
               "manifest_path": "/x/Cargo.toml", "metadata": metadata, "authors": [],
               "categories": [], "keywords": [], "edition": "2021", "publish": null})
    }

    fn meta(packages: Vec<Value>) -> Metadata {
        serde_json::from_value(
            json!({"packages": packages, "workspace_members": [], "workspace_default_members": [],
                   "resolve": null, "target_directory": "/x/target", "version": 1,
                   "workspace_root": "/x", "metadata": null}),
        )
        .unwrap()
    }

    fn workspace_meta(root: bool, members: &[&str], default_members: &[&str]) -> Metadata {
        let id = |n: &&str| format!("path+file:///x/{n}#0.1.0");
        let packages: Vec<Value> = members
            .iter()
            .map(|n| {
                let mut p = package(n, vec![target(n, "lib")], None);
                if root && *n == members[0] {
                    p["manifest_path"] = json!("/x/Cargo.toml");
                } else {
                    p["manifest_path"] = json!(format!("/x/{n}/Cargo.toml"));
                }
                p
            })
            .collect();
        serde_json::from_value(json!({
            "packages": packages,
            "workspace_members": members.iter().map(id).collect::<Vec<_>>(),
            "workspace_default_members": default_members.iter().map(id).collect::<Vec<_>>(),
            "resolve": null, "target_directory": "/x/target", "version": 1,
            "workspace_root": "/x", "metadata": null
        }))
        .unwrap()
    }

    #[test]
    fn implicit_default_members_do_not_narrow() {
        let virtual_ws = workspace_meta(false, &["a", "b"], &["a", "b"]);
        assert!(!narrows_default_members(&virtual_ws));
        let root_ws = workspace_meta(true, &["a", "b"], &["a"]);
        assert!(!narrows_default_members(&root_ws));
        let single = workspace_meta(true, &["a"], &["a"]);
        assert!(!narrows_default_members(&single));
    }

    #[test]
    fn explicit_default_members_narrow() {
        let virtual_ws = workspace_meta(false, &["a", "b"], &["a"]);
        assert!(narrows_default_members(&virtual_ws));
        let root_ws = workspace_meta(true, &["a", "b", "c"], &["a", "b"]);
        assert!(narrows_default_members(&root_ws));
    }

    #[test]
    fn bin() {
        let m = meta(vec![package("app", vec![target("app", "bin")], None)]);
        assert_eq!(classify(&m, "app"), BuildKind::Bin);
    }

    #[test]
    fn bin_with_other_name_is_not_bin() {
        let m = meta(vec![package("app", vec![target("tool", "bin")], None)]);
        assert_eq!(classify(&m, "app"), BuildKind::None);
    }

    #[test]
    fn lib_without_docs_targets() {
        let m = meta(vec![package("app", vec![target("app", "lib")], None)]);
        assert_eq!(classify(&m, "app"), BuildKind::Lib);
    }

    #[test]
    fn windows_only_docs_targets() {
        let docs = json!(["x86_64-pc-windows-msvc", "i686-pc-windows-msvc"]);
        let m = meta(vec![package("w", vec![target("w", "rlib")], Some(docs))]);
        assert_eq!(classify(&m, "w"), BuildKind::WindowsLib);
    }

    #[test]
    fn mixed_docs_targets_is_lib() {
        let win = json!(["x86_64-pc-windows-msvc"]);
        let mixed = json!(["x86_64-pc-windows-msvc", "x86_64-unknown-linux-gnu"]);
        let m = meta(vec![
            package("a", vec![target("a", "lib")], Some(win.clone())),
            package("b", vec![target("b", "proc-macro")], Some(mixed)),
        ]);
        assert_eq!(classify(&m, "a"), BuildKind::Lib);
        let m = meta(vec![
            package("a", vec![target("a", "lib")], Some(win)),
            package("b", vec![target("b", "lib")], None),
        ]);
        assert_eq!(classify(&m, "a"), BuildKind::Lib);
    }

    #[test]
    fn no_lib_targets_is_none() {
        let m = meta(vec![package("t", vec![target("t", "test")], None)]);
        assert_eq!(classify(&m, "other"), BuildKind::None);
    }

    #[test]
    fn metadata_command_carries_no_token() {
        let cfg = crate::config::Config::from_lookup(
            &crate::cli::Options::default(),
            &Default::default(),
            Path::new("/home/u"),
            |_| None,
        );
        let cmd = metadata_command(Path::new("."), &GitEnv::new(&cfg, "tok"));
        crate::gitenv::assert_no_token(&cmd);
    }

    #[test]
    fn read_metadata_and_classify_on_temp_crate() {
        let dir = std::env::temp_dir().join(format!("craft-builder-kind-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(
            dir.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let cfg = crate::config::Config::from_lookup(
            &crate::cli::Options::default(),
            &Default::default(),
            Path::new("/home/u"),
            |_| None,
        );
        let env = GitEnv::new(&cfg, "tok");
        let build = repo_build(&dir, "demo", &env);
        std::fs::remove_dir_all(&dir).unwrap();
        let build = build.unwrap();
        assert_eq!(build.kind, BuildKind::Bin);
        assert!(build.workspace);
    }
}
