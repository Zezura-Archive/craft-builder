//! Runs the binary in a controlled environment, up to the point where it would contact GitHub.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

const CACHEDIR_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n";

/// A home directory, removed on drop.
struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "craft-builder-cli-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        Self(dir)
    }

    fn write(&self, file: &str, text: &str) -> PathBuf {
        let path = self.0.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }

    /// Only `$HOME/bin` is on PATH, and nothing else is inherited.
    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_craft-builder"));
        cmd.args(args)
            .env_clear()
            .env("HOME", &self.0)
            .env("PATH", self.0.join("bin"))
            .env("RUSTC_WRAPPER", "");
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn assert_fails(out: &Output, expected: &str) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains(expected), "{stderr}");
}

#[test]
fn help_and_version_succeed() {
    let home = Home::new();
    for (arg, expected) in [
        ("--help", "--clean"),
        ("--version", env!("CARGO_PKG_VERSION")),
    ] {
        let out = home.run(&[arg]);
        assert_eq!(out.status.code(), Some(0));
        assert!(String::from_utf8_lossy(&out.stdout).contains(expected));
    }
}

#[test]
fn bad_command_lines_exit_with_1() {
    let home = Home::new();
    for args in [
        &["--nope"][..],
        &["--sync", "--build"],
        &["--clean", "--force"],
        &["--jobs", "0"],
    ] {
        assert_fails(&home.run(args), "error:");
    }
}

#[test]
fn missing_home_and_bad_configs_are_errors() {
    let home = Home::new();
    let out = home.command(&["--sync"]).env_remove("HOME").output();
    assert_fails(&out.unwrap(), "HOME is not set.");
    assert_fails(&home.run(&["--sync"]), "No config file was found");
    let out = home.run(&["--sync", "--config", "/nonexistent.toml"]);
    assert_fails(&out, "cannot read config file /nonexistent.toml");
    home.write(".config/craft-builder/config.toml", "nope = 1");
    assert_fails(&home.run(&["--sync"]), "invalid config file");
}

#[test]
fn stops_without_the_commands_or_a_token() {
    let home = Home::new();
    home.write(".config/craft-builder/config.toml", "apps = [\"a\"]");
    let missing_git = home.run(&["--sync"]);
    assert_fails(&missing_git, "required command 'git' not found");
    // Never run: only its presence is checked before the token lookup fails.
    std::os::unix::fs::symlink("/bin/sh", home.0.join("bin/git")).unwrap();
    assert_fails(&home.run(&["--sync"]), "no GitHub token");
    assert_fails(&home.run(&["--build"]), "required command 'cargo'");
    assert!(!home.0.join("repos").exists());
}

#[test]
fn clean_removes_only_the_default_caches() {
    let home = Home::new();
    let cache = home.0.join(".cache/craft-forks");
    let kept = home.write(".cache/craft-forks/craft-fonts/font", "x");
    home.write(".cache/craft-forks/target/x", "x");
    home.write(".cache/craft-forks/sccache/x", "x");
    let clone = home.write("repos/craft-apps/app/file", "x");
    for _ in 0..2 {
        let out = home.run(&["--clean"]);
        assert!(out.status.success(), "{out:?}");
        assert!(!cache.join("target").exists() && !cache.join("sccache").exists());
        assert!(kept.exists() && clone.exists());
    }
}

#[test]
fn clean_removes_a_user_set_dir_only_with_a_cachedir_tag() {
    let home = Home::new();
    let file = home.write("mine/file", "x");
    let dir = file.parent().unwrap();
    let clean = |dir: &Path| {
        let mut cmd = home.command(&["--clean"]);
        cmd.env("CARGO_TARGET_DIR", dir).output().unwrap()
    };
    assert_fails(&clean(dir), "no valid CACHEDIR.TAG");
    assert!(file.exists());

    home.write("mine/CACHEDIR.TAG", CACHEDIR_TAG);
    let link = home.0.join("link");
    std::os::unix::fs::symlink(dir, &link).unwrap();
    assert_fails(&clean(&link), "it is a symlink");
    assert!(file.exists());

    assert!(clean(dir).status.success());
    assert!(!dir.exists());
}
