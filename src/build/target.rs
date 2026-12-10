//! One cargo build for one target.

use super::kind::{BuildKind, RepoBuild};
use crate::config::Config;
use crate::gitenv::GitEnv;
use crate::report::{CARGO_TIMEOUT, Log};
use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::Command;

/// A build target and how to invoke cargo for it.
pub struct Target {
    /// Asset label, e.g. `linux-x86_64`.
    pub label: &'static str,
    /// Directory name under `target_dir` (no glibc suffix).
    pub triple: &'static str,
    /// Subdirectory of `CARGO_TARGET_DIR` for this platform's builds.
    pub target_dir: &'static str,
    pub suffix: &'static str,
    /// Cargo subcommand and target, before `--release`.
    pub cargo_args: &'static [&'static str],
    /// Extra env for this target's build only.
    pub extra_env: &'static [(&'static str, &'static str)],
}

pub const LINUX: Target = Target {
    label: "linux-x86_64",
    triple: "x86_64-unknown-linux-gnu",
    target_dir: "linux",
    suffix: "",
    cargo_args: &["zigbuild", "--target", "x86_64-unknown-linux-gnu.2.35"],
    extra_env: &[(
        "CFLAGS_x86_64_unknown_linux_gnu",
        "-fno-function-sections -fno-data-sections",
    )],
};

pub const WINDOWS: Target = Target {
    label: "windows-x86_64",
    triple: "x86_64-pc-windows-msvc",
    target_dir: "windows",
    suffix: ".exe",
    cargo_args: &["xwin", "build", "--target", "x86_64-pc-windows-msvc"],
    extra_env: &[],
};

/// Release asset file name of `name`'s binary for `target`.
pub fn asset_name(name: &str, target: &Target) -> String {
    format!("{name}-{}{}", target.label, target.suffix)
}

/// Asset file names of an app's binaries, one per target.
pub fn asset_names(name: &str) -> [String; 2] {
    [asset_name(name, &LINUX), asset_name(name, &WINDOWS)]
}

/// Reads an app's asset files from `build_dir`; call right after its build, before another repo's build can touch them.
pub fn read_assets(build_dir: &Path, name: &str) -> Result<Vec<(String, Bytes)>> {
    let dir = build_dir.join(name);
    asset_names(name)
        .into_iter()
        .map(|file| {
            let path = dir.join(&file);
            let mut data = Vec::new();
            open_regular_file(&path)?
                .read_to_end(&mut data)
                .with_context(|| format!("can't read {}", path.display()))?;
            Ok((file, data.into()))
        })
        .collect()
}

/// Builds `dir` for `target`; for `Bin` repos copies the binary to `build_dir/<name>/` as [`asset_name`].
pub fn build_target(
    cfg: &Config,
    env: &GitEnv,
    build: RepoBuild,
    dir: &Path,
    name: &str,
    target: &Target,
    log: &mut Log,
) -> Result<()> {
    let RepoBuild { kind, workspace } = build;
    let args = cargo_args(target, kind, name, workspace);

    log.out(format_args!("Building {name} for {}...", target.label));
    let target_dir = cfg.cargo_target_dir.join(target.target_dir);
    let mut cmd = build_command(env, target, &args, dir, &target_dir);
    let status = log
        .run_with_timeout(&mut cmd, CARGO_TIMEOUT)
        .context("failed to run cargo")?;
    if !status.success() {
        bail!("cargo {} failed ({status})", args[0]);
    }

    if kind != BuildKind::Bin {
        log.out(format_args!(
            "Built {name}'s libraries for {}.",
            target.label
        ));
        return Ok(());
    }

    let file = format!("{name}{}", target.suffix);
    let out = target_dir.join(target.triple).join("release").join(&file);
    let mut binary = open_regular_file(&out)?;
    let dest_dir = cfg.build_dir.join(name);
    std::fs::create_dir_all(&dest_dir)?;
    let dest = dest_dir.join(asset_name(name, target));
    copy_file(&mut binary, &dest)
        .with_context(|| format!("failed to copy {} to {}", out.display(), dest.display()))?;
    log.out(format_args!("Built: {}", dest.display()));
    Ok(())
}

/// Build code could leave a symlink to a local secret where the binary belongs. Opening without following
/// links and checking the open handle, which is then the only thing read, leaves no gap to swap the file in.
/// `O_NONBLOCK` keeps a FIFO from blocking the open.
fn open_regular_file(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| {
            format!(
                "build succeeded but {} is unreadable or a symlink",
                path.display()
            )
        })?;
    ensure!(
        file.metadata()?.is_file(),
        "build succeeded but {} is not a regular file.",
        path.display()
    );
    Ok(file)
}

/// Like `fs::copy` from an open file: contents and permissions.
fn copy_file(src: &mut File, dest: &Path) -> std::io::Result<()> {
    let mut out = File::create(dest)?;
    std::io::copy(src, &mut out)?;
    out.set_permissions(src.metadata()?.permissions())
}

/// The build runs untrusted build scripts: no token, and `cargo fetch` has already downloaded everything.
fn build_command(
    env: &GitEnv,
    target: &Target,
    args: &[String],
    dir: &Path,
    target_dir: &Path,
) -> Command {
    let mut cmd = Command::new("cargo");
    cmd.args(args).current_dir(dir);
    env.apply_cargo(&mut cmd);
    cmd.env("CARGO_TARGET_DIR", target_dir);
    cmd.envs(target.extra_env.iter().copied());
    cmd
}

fn cargo_args(target: &Target, kind: BuildKind, name: &str, workspace: bool) -> Vec<String> {
    let mut args: Vec<String> = target.cargo_args.iter().map(|a| a.to_string()).collect();
    args.push("--release".into());
    args.extend(["--offline", "--locked"].map(String::from));
    if kind == BuildKind::Bin {
        args.extend(["-p", name, "--bin", name].map(String::from));
    } else {
        args.push("--lib".into());
        if workspace {
            args.push("--workspace".into());
        }
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bin_selection() {
        assert_eq!(
            cargo_args(&LINUX, BuildKind::Bin, "app", true),
            [
                "zigbuild",
                "--target",
                "x86_64-unknown-linux-gnu.2.35",
                "--release",
                "--offline",
                "--locked",
                "-p",
                "app",
                "--bin",
                "app"
            ]
        );
    }

    #[test]
    fn lib_with_workspace() {
        assert_eq!(
            cargo_args(&WINDOWS, BuildKind::Lib, "l", true),
            [
                "xwin",
                "build",
                "--target",
                "x86_64-pc-windows-msvc",
                "--release",
                "--offline",
                "--locked",
                "--lib",
                "--workspace"
            ]
        );
    }

    #[test]
    fn lib_with_default_members_has_no_workspace() {
        let args = cargo_args(&WINDOWS, BuildKind::WindowsLib, "l", false);
        assert_eq!(args[4..], ["--release", "--offline", "--locked", "--lib"]);
    }

    #[test]
    fn asset_names_per_target() {
        assert_eq!(
            asset_names("app"),
            ["app-linux-x86_64", "app-windows-x86_64.exe"]
        );
    }

    #[test]
    fn reads_only_regular_asset_files() {
        let dir = std::env::temp_dir().join(format!("craft-builder-assets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let app = dir.join("app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("app-linux-x86_64"), "elf").unwrap();
        let missing = read_assets(&dir, "app").is_err();
        std::fs::write(dir.join("secret"), "s").unwrap();
        std::os::unix::fs::symlink(dir.join("secret"), app.join("app-windows-x86_64.exe")).unwrap();
        let linked = read_assets(&dir, "app").is_err();
        std::fs::remove_file(app.join("app-windows-x86_64.exe")).unwrap();
        std::fs::write(app.join("app-windows-x86_64.exe"), "pe").unwrap();
        let assets = read_assets(&dir, "app");
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(missing && linked);
        assert_eq!(
            assets.unwrap(),
            [
                ("app-linux-x86_64".to_owned(), Bytes::from("elf")),
                ("app-windows-x86_64.exe".to_owned(), Bytes::from("pe"))
            ]
        );
    }

    #[test]
    fn symlinked_artifact_is_rejected() {
        let dir = std::env::temp_dir().join(format!("craft-builder-target-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("bin");
        let link = dir.join("link");
        std::fs::write(&file, "x").unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        let regular = open_regular_file(&file);
        let linked = open_regular_file(&link).unwrap_err().to_string();
        let directory = open_regular_file(&dir).unwrap_err().to_string();
        let missing = open_regular_file(&dir.join("none")).unwrap_err();
        std::fs::remove_dir_all(&dir).unwrap();
        regular.unwrap();
        assert!(linked.contains("or a symlink"), "{linked}");
        assert!(directory.contains("not a regular file"), "{directory}");
        assert!(
            format!("{missing:#}").contains("No such file"),
            "{missing:#}"
        );
    }

    #[test]
    fn copy_keeps_contents_and_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("craft-builder-copy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (src, dest) = (dir.join("src"), dir.join("dest"));
        std::fs::write(&src, "elf").unwrap();
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o755)).unwrap();
        copy_file(&mut open_regular_file(&src).unwrap(), &dest).unwrap();
        let copied = (std::fs::read(&dest).unwrap(), dest.metadata().unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(copied.0, b"elf");
        assert_eq!(copied.1.permissions().mode() & 0o777, 0o755);
    }

    #[test]
    fn build_command_carries_no_token() {
        let cfg = Config::from_lookup(
            &crate::cli::Options::default(),
            &Default::default(),
            Path::new("/home/u"),
            |_| None,
        );
        let env = GitEnv::new(&cfg, "tok");
        let cmd = build_command(&env, &LINUX, &[], Path::new("."), Path::new("/t"));
        crate::gitenv::assert_no_token(&cmd);
    }
}
