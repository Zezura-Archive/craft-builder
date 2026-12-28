//! What a repo builds: binary, library, Windows-only library or nothing.

use crate::gitenv::GitEnv;
use crate::report::Log;
use anyhow::{Context, Result, bail, ensure};
use cargo_metadata::{Metadata, Package, PackageId, TargetKind};
use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read, Seek};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

/// How long `cargo metadata` may take; rustup may first download the repo's toolchain.
const METADATA_TIMEOUT: Duration = Duration::from_secs(10 * 60);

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
    // The dependency checks read the repo root's `Cargo.lock`; cargo uses the workspace root's.
    let root = meta.workspace_root.as_std_path();
    ensure!(
        root.canonicalize()? == dir.canonicalize()?,
        "the cargo workspace root is {}, not {}, so cargo would ignore the repo's Cargo.lock.",
        root.display(),
        dir.display()
    );
    Ok(RepoBuild {
        kind: classify(&meta, name),
        workspace: !narrows_default_members(&meta),
    })
}

/// Reads `cargo metadata` for all workspace members; also used by release.
pub fn read_metadata(dir: &Path, env: &GitEnv) -> Result<Metadata> {
    let out = bounded_output(&mut metadata_command(dir, env), METADATA_TIMEOUT)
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

/// Like [`Command::output`], killing the process group after `limit`. The output goes to unnamed files,
/// not pipes: no size fills them, and a process left behind can't hold them open.
fn bounded_output(cmd: &mut Command, limit: Duration) -> io::Result<Output> {
    let unnamed = || {
        File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_TMPFILE)
            .open(std::env::temp_dir())
    };
    let (mut stdout, mut stderr) = (unnamed()?, unnamed()?);
    cmd.stdout(stdout.try_clone()?).stderr(stderr.try_clone()?);
    // A live log leaves the output where `cmd` sends it.
    let status = Log::live().run_with_timeout(cmd, limit)?;
    let read = |file: &mut File| {
        let mut data = Vec::new();
        file.rewind()?;
        file.read_to_end(&mut data)?;
        io::Result::Ok(data)
    };
    Ok(Output {
        status,
        stdout: read(&mut stdout)?,
        stderr: read(&mut stderr)?,
    })
}

fn metadata_command(dir: &Path, env: &GitEnv) -> Command {
    let mut cmd = Command::new("cargo");
    cmd.args(["metadata", "--no-deps", "--format-version", "1", "--locked"])
        .current_dir(dir)
        .stdin(Stdio::null());
    env.apply_without_token(&mut cmd);
    cmd
}

/// `Bin` if the package named `name` has a `bin` target of that name; else `None` without library packages,
/// `WindowsLib` if every Rust library package (or C library package, without any) declares only `windows`
/// docs.rs targets, else `Lib`.
fn classify(meta: &Metadata, name: &str) -> BuildKind {
    let is_bin = meta
        .packages
        .iter()
        .filter(|p| p.name == name)
        .flat_map(|p| &p.targets)
        .any(|t| t.name == name && t.kind.contains(&TargetKind::Bin));
    if is_bin {
        return BuildKind::Bin;
    }
    let with_target = |kinds: &[TargetKind]| -> Vec<&Package> {
        let has_target = |p: &&Package| {
            let mut found = p.targets.iter().flat_map(|t| &t.kind);
            found.any(|kind| kinds.contains(kind))
        };
        meta.packages.iter().filter(has_target).collect()
    };
    let mut libs = with_target(&[TargetKind::Lib, TargetKind::RLib, TargetKind::ProcMacro]);
    if libs.is_empty() {
        libs = with_target(&[TargetKind::DyLib, TargetKind::CDyLib, TargetKind::StaticLib]);
    }
    if libs.is_empty() {
        BuildKind::None
    } else if libs.into_iter().all(windows_only_docs_targets) {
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
        let m = meta(vec![package(
            "w",
            vec![target("w", "rlib")],
            Some(docs.clone()),
        )]);
        assert_eq!(classify(&m, "w"), BuildKind::WindowsLib);
        let m = meta(vec![
            package("w", vec![target("w", "lib")], Some(docs)),
            package("dll", vec![target("dll", "cdylib")], None),
        ]);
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
    fn every_library_crate_type_is_a_library() {
        for kind in ["lib", "rlib", "dylib", "cdylib", "staticlib", "proc-macro"] {
            let m = meta(vec![package("a", vec![target("a", kind)], None)]);
            assert_eq!(classify(&m, "a"), BuildKind::Lib, "{kind}");
        }
    }

    #[test]
    fn bounded_output_takes_more_than_a_pipe_holds_and_kills_what_hangs() {
        let sh = |script: &str| {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", script]);
            bounded_output(&mut cmd, Duration::from_secs(2))
        };
        let out = sh("head -c 1000000 /dev/zero; echo oops >&2; exit 3").unwrap();
        assert_eq!(out.stdout.len(), 1_000_000);
        assert_eq!((out.status.code(), &*out.stderr), (Some(3), &b"oops\n"[..]));
        assert_eq!(sh("sleep 60").unwrap_err().kind(), io::ErrorKind::TimedOut);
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
