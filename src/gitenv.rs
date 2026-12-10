//! Environment for child processes (git, cargo), applied per `Command`.
//!
//! The process environment is never mutated. Only git and `cargo fetch` get the GitHub token;
//! cargo builds run untrusted build scripts and proc macros, so they get none.

use crate::config::Config;
use std::fmt;
use std::process::Command;

pub const TOKEN_VAR: &str = "CRAFT_BUILDER_GH_TOKEN";

const CREDENTIAL_HELPER: &str = r#"!f() { test "$1" = get && echo username=x-access-token && printf 'password=%s\n' "$CRAFT_BUILDER_GH_TOKEN"; }; f"#;

/// Every variable that can carry a GitHub token to a child.
const TOKEN_VARS: [&str; 4] = [TOKEN_VAR, "GH_TOKEN", "GITHUB_TOKEN", "GH_ENTERPRISE_TOKEN"];

/// A git child that moves fewer than `LIMIT` bytes/s for `TIME` seconds fails instead of hanging.
const HTTP_LOW_SPEED: [(&str, &str); 2] = [
    ("GIT_HTTP_LOW_SPEED_LIMIT", "1000"),
    ("GIT_HTTP_LOW_SPEED_TIME", "60"),
];

/// Variables cleared on every child unless set again with [`GitEnv::set`].
const CLEARED: [&str; 2] = ["CRAFT_FONTS_DIR", "CRAFT_FONTS_REQUIRED"];

#[derive(Clone)]
pub struct GitEnv {
    inherited_count: usize,
    token: String,
    config: Vec<(String, String)>,
    vars: Vec<(String, String)>,
}

impl fmt::Debug for GitEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut vars: Vec<(&str, &str)> = self
            .vars
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        vars.push((TOKEN_VAR, "<redacted>"));
        f.debug_struct("GitEnv")
            .field("inherited_count", &self.inherited_count)
            .field("config", &self.config)
            .field("vars", &vars)
            .finish()
    }
}

impl GitEnv {
    /// Base env for children; `token` reaches git through a credential helper.
    pub fn new(cfg: &Config, token: &str) -> Self {
        let inherited = std::env::var("GIT_CONFIG_COUNT")
            .ok()
            .and_then(|c| c.trim().parse().ok())
            .unwrap_or(0);
        Self::with_inherited_count(cfg, token, inherited)
    }

    /// Like [`GitEnv::new`] with an explicit inherited `GIT_CONFIG_COUNT`.
    pub fn with_inherited_count(cfg: &Config, token: &str, inherited_count: usize) -> Self {
        let mut env = Self {
            inherited_count,
            token: token.to_owned(),
            config: Vec::new(),
            vars: Vec::new(),
        };
        env.push_config("url.https://github.com/.insteadOf", "git@github.com:");
        env.push_config("url.https://github.com/.insteadOf", "ssh://git@github.com/");
        env.set("CARGO_TARGET_DIR", cfg.cargo_target_dir.to_string_lossy());
        env.set("RUSTC_WRAPPER", &cfg.rustc_wrapper);
        env.set("SCCACHE_DIR", cfg.sccache_dir.to_string_lossy());
        env.set("SCCACHE_CACHE_SIZE", &cfg.sccache_cache_size);
        if cfg.build {
            env.set("CARGO_NET_GIT_FETCH_WITH_CLI", "true");
        }
        env
    }

    /// Append a `GIT_CONFIG_KEY_n`/`VALUE_n` pair after all earlier ones.
    pub fn push_config(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.config.push((key.into(), value.into()));
    }

    pub fn set(&mut self, key: &str, value: impl AsRef<str>) {
        let value = value.as_ref().to_owned();
        match self.vars.iter_mut().find(|(k, _)| k == key) {
            Some(slot) => slot.1 = value,
            None => self.vars.push((key.to_owned(), value)),
        }
    }

    /// For git children, and `cargo fetch` (which runs no build code): the token and the env-var credential helper.
    pub fn apply(&self, cmd: &mut Command) {
        self.apply_with(cmd, true);
    }

    /// For cargo builds and metadata: no token variable and no credential helper.
    pub fn apply_cargo(&self, cmd: &mut Command) {
        self.apply_with(cmd, false);
    }

    fn apply_with(&self, cmd: &mut Command, credentialed: bool) {
        for var in CLEARED.into_iter().chain(TOKEN_VARS) {
            cmd.env_remove(var);
        }
        cmd.envs(self.vars.iter().map(|(k, v)| (k, v)));
        cmd.env("GIT_TERMINAL_PROMPT", "0");
        cmd.envs(HTTP_LOW_SPEED);
        const KEY: &str = "credential.https://github.com.helper";
        let mut helpers = vec![(KEY.to_owned(), String::new())];
        if credentialed {
            cmd.env(TOKEN_VAR, &self.token);
            helpers.push((KEY.to_owned(), CREDENTIAL_HELPER.to_owned()));
        }
        let config = self.config.iter().chain(&helpers);
        cmd.env(
            "GIT_CONFIG_COUNT",
            (self.inherited_count + self.config.len() + helpers.len()).to_string(),
        );
        for (i, (key, value)) in config.enumerate() {
            let n = self.inherited_count + i;
            cmd.env(format!("GIT_CONFIG_KEY_{n}"), key);
            cmd.env(format!("GIT_CONFIG_VALUE_{n}"), value);
        }
    }
}

/// Panics unless `cmd` removes every token variable and sets no credential helper.
#[cfg(test)]
pub fn assert_no_token(cmd: &Command) {
    for (key, value) in cmd.get_envs() {
        let key = key.to_string_lossy();
        if TOKEN_VARS.contains(&&*key) {
            assert_eq!(value, None, "{key} must be removed");
        }
        let value = value.map(|v| v.to_string_lossy());
        assert_ne!(value.as_deref(), Some(CREDENTIAL_HELPER), "{key}");
    }
    for var in TOKEN_VARS {
        assert!(
            cmd.get_envs().any(|(k, _)| k == var),
            "{var} must be removed"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Options;
    use std::path::Path;

    type Vars = std::collections::HashMap<String, Option<String>>;

    fn env_of(env: &GitEnv) -> Vars {
        vars_of(|cmd| env.apply(cmd))
    }

    fn cargo_env_of(env: &GitEnv) -> Vars {
        vars_of(|cmd| env.apply_cargo(cmd))
    }

    fn vars_of(apply: impl Fn(&mut Command)) -> Vars {
        let mut cmd = Command::new("true");
        apply(&mut cmd);
        cmd.get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect()
    }

    fn base_with_token(token: &str, inherited: usize) -> GitEnv {
        let cfg = Config::from_lookup(
            &Options::default(),
            &Default::default(),
            Path::new("/home/u"),
            |_| None,
        );
        GitEnv::with_inherited_count(&cfg, token, inherited)
    }

    fn base(inherited: usize) -> GitEnv {
        base_with_token("tok", inherited)
    }

    #[test]
    fn numbering_continues_after_inherited_count() {
        let mut env = base(3);
        env.push_config("a.b", "c");
        let vars = env_of(&env);
        assert_eq!(vars["GIT_CONFIG_COUNT"].as_deref(), Some("8"));
        assert_eq!(
            vars["GIT_CONFIG_KEY_3"].as_deref(),
            Some("url.https://github.com/.insteadOf")
        );
        assert_eq!(
            vars["GIT_CONFIG_VALUE_3"].as_deref(),
            Some("git@github.com:")
        );
        assert_eq!(vars["GIT_CONFIG_KEY_5"].as_deref(), Some("a.b"));
        assert!(!vars.contains_key("GIT_CONFIG_KEY_2"));
        assert!(!vars.contains_key("GIT_CONFIG_KEY_8"));
    }

    #[test]
    fn base_vars_and_cleared_fonts_vars() {
        let vars = env_of(&base(0));
        assert_eq!(vars["GIT_CONFIG_COUNT"].as_deref(), Some("4"));
        assert_eq!(vars["GIT_TERMINAL_PROMPT"].as_deref(), Some("0"));
        assert_eq!(vars[TOKEN_VAR].as_deref(), Some("tok"));
        assert_eq!(vars["RUSTC_WRAPPER"].as_deref(), Some("sccache"));
        assert_eq!(vars["SCCACHE_CACHE_SIZE"].as_deref(), Some("30G"));
        assert_eq!(
            vars["SCCACHE_DIR"].as_deref(),
            Some("/home/u/.cache/craft-forks/sccache")
        );
        assert_eq!(
            vars["CARGO_NET_GIT_FETCH_WITH_CLI"].as_deref(),
            Some("true")
        );
        assert_eq!(vars["CRAFT_FONTS_DIR"], None);
    }

    #[test]
    fn set_replaces() {
        let mut env = base(0);
        env.set("CRAFT_FONTS_DIR", "/a");
        env.set("CRAFT_FONTS_DIR", "/b");
        assert_eq!(env_of(&env)["CRAFT_FONTS_DIR"].as_deref(), Some("/b"));
    }

    #[test]
    fn git_children_get_token_and_env_helper() {
        let vars = env_of(&base(0));
        assert_eq!(vars[TOKEN_VAR].as_deref(), Some("tok"));
        assert_eq!(
            vars["GIT_CONFIG_VALUE_3"].as_deref(),
            Some(CREDENTIAL_HELPER)
        );
    }

    #[test]
    fn cargo_gets_no_token_and_no_credential_helper() {
        let mut cmd = Command::new("true");
        base(0).apply_cargo(&mut cmd);
        assert_no_token(&cmd);
        let vars = cargo_env_of(&base(0));
        assert_eq!(vars["GIT_CONFIG_COUNT"].as_deref(), Some("3"));
        assert_eq!(vars["GIT_CONFIG_VALUE_2"].as_deref(), Some(""));
        assert!(!vars.contains_key("GIT_CONFIG_KEY_3"));
        assert_eq!(vars["GIT_TERMINAL_PROMPT"].as_deref(), Some("0"));
    }

    #[test]
    fn git_children_drop_other_token_vars_and_get_low_speed_limits() {
        let vars = env_of(&base(0));
        for var in &TOKEN_VARS[1..] {
            assert_eq!(vars.get(*var), Some(&None), "{var} must be removed");
        }
        assert_eq!(vars["GIT_HTTP_LOW_SPEED_LIMIT"].as_deref(), Some("1000"));
        assert_eq!(vars["GIT_HTTP_LOW_SPEED_TIME"].as_deref(), Some("60"));
    }

    #[test]
    fn debug_redacts_token() {
        let env = base_with_token("s3cr3t-tok-9f2", 0);
        let text = format!("{env:?}");
        assert!(!text.contains("s3cr3t-tok-9f2"), "{text}");
        assert!(text.contains("<redacted>"));
    }

    #[test]
    fn helper_prints_password_literally() {
        let out = Command::new("sh")
            .args([
                "-c",
                &format!("{} get", &CREDENTIAL_HELPER[1..]),
                "sh",
                "get",
            ])
            .env(TOKEN_VAR, "-n %s\\n")
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "username=x-access-token\npassword=-n %s\\n\n"
        );
    }
}
