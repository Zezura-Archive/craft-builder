//! Environment for child processes (git, cargo), applied per `Command`.
//!
//! The process environment is never mutated. Only `cargo fetch` gets the GitHub token, when a git
//! dependency comes from a fork; cargo builds run untrusted build scripts and proc macros, so they get none.

use crate::config::Config;
use std::fmt;
use std::process::Command;

const TOKEN_VAR: &str = "CRAFT_BUILDER_GH_TOKEN";

const CREDENTIAL_HELPER: &str = r#"!f() { test "$1" = get && echo username=x-access-token && printf 'password=%s\n' "$CRAFT_BUILDER_GH_TOKEN"; }; f"#;

/// Every variable that can carry a GitHub token to a child.
const TOKEN_VARS: [&str; 4] = [TOKEN_VAR, "GH_TOKEN", "GITHUB_TOKEN", "GH_ENTERPRISE_TOKEN"];

/// Variables that make git log requests, which includes the `Authorization` header.
const TRACE_VARS: [&str; 7] = [
    "GIT_TRACE",
    "GIT_TRACE_CURL",
    "GIT_TRACE_PACKET",
    "GIT_CURL_VERBOSE",
    "GIT_TRACE2",
    "GIT_TRACE2_EVENT",
    "GIT_TRACE2_PERF",
];

/// craft-builder's own sccache server port, so it never shares (or stops) a server you run on the default 4226.
const SCCACHE_SERVER_PORT: &str = "4227";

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
    /// The `owner/name` repos the credential helper answers for.
    token_repos: Vec<String>,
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
            token_repos: Vec::new(),
        };
        env.push_config("url.https://github.com/.insteadOf", "git@github.com:");
        env.push_config("url.https://github.com/.insteadOf", "ssh://git@github.com/");
        // A build can write to a clone's `.git`, so nothing planted there may run in a later git command.
        env.push_config("core.hooksPath", "/dev/null");
        env.push_config("core.fsmonitor", "false");
        env.set("CARGO_TARGET_DIR", cfg.cargo_target_dir.to_string_lossy());
        env.set("RUSTC_WRAPPER", &cfg.rustc_wrapper);
        for (key, value) in sccache_vars(cfg) {
            env.set(key, value);
        }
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

    /// Lets the git of an [`GitEnv::apply`] child have the token for this GitHub repo, and no other.
    pub fn allow_token_for(&mut self, repo: &str) {
        self.token_repos.push(repo.to_owned());
    }

    /// For fetches made in this process.
    pub fn token(&self) -> &str {
        &self.token
    }

    /// For `cargo fetch` when a git dependency is redirected to a fork: the token and the env-var credential helper.
    pub fn apply(&self, cmd: &mut Command) {
        self.apply_with(cmd, true);
    }

    /// For cargo builds and metadata, and git commands that stay local: no token variable and no credential helper.
    pub fn apply_without_token(&self, cmd: &mut Command) {
        self.apply_with(cmd, false);
    }

    fn apply_with(&self, cmd: &mut Command, credentialed: bool) {
        for var in CLEARED.into_iter().chain(TOKEN_VARS) {
            cmd.env_remove(var);
        }
        if credentialed {
            for var in TRACE_VARS {
                cmd.env_remove(var);
            }
        }
        cmd.envs(self.vars.iter().map(|(k, v)| (k, v)));
        cmd.env("GIT_TERMINAL_PROMPT", "0");
        cmd.envs(HTTP_LOW_SPEED);
        // An empty helper drops the ones configured before it.
        let mut credentials = vec![(
            "credential.https://github.com.helper".to_owned(),
            String::new(),
        )];
        if credentialed {
            cmd.env(TOKEN_VAR, &self.token);
            credentials.push(("credential.useHttpPath".to_owned(), "true".to_owned()));
            // git matches a URL's path by whole segments, so `name` doesn't cover `name.git`. A helper for
            // one repo is more specific than the reset above, so each needs its own.
            for repo in &self.token_repos {
                for suffix in ["", ".git"] {
                    let key = format!("credential.https://github.com/{repo}{suffix}.helper");
                    credentials.push((key.clone(), String::new()));
                    credentials.push((key, CREDENTIAL_HELPER.to_owned()));
                }
            }
        }
        let config = self.config.iter().chain(&credentials);
        cmd.env(
            "GIT_CONFIG_COUNT",
            (self.inherited_count + self.config.len() + credentials.len()).to_string(),
        );
        for (i, (key, value)) in config.enumerate() {
            let n = self.inherited_count + i;
            cmd.env(format!("GIT_CONFIG_KEY_{n}"), key);
            cmd.env(format!("GIT_CONFIG_VALUE_{n}"), value);
        }
    }
}

fn sccache_vars(cfg: &Config) -> [(&'static str, String); 3] {
    [
        (
            "SCCACHE_DIR",
            cfg.sccache_dir.to_string_lossy().into_owned(),
        ),
        ("SCCACHE_CACHE_SIZE", cfg.sccache_cache_size.clone()),
        ("SCCACHE_SERVER_PORT", SCCACHE_SERVER_PORT.to_owned()),
    ]
}

/// For running sccache itself (`--show-stats`, `--stop-server`): craft-builder's private server and no token,
/// since a server it starts keeps its environment across runs.
pub fn apply_sccache(cmd: &mut Command, cfg: &Config) {
    for var in TOKEN_VARS {
        cmd.env_remove(var);
    }
    cmd.envs(sccache_vars(cfg));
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
    use std::io::Write;
    use std::path::Path;
    use std::process::Stdio;

    type Vars = std::collections::HashMap<String, Option<String>>;

    fn env_of(env: &GitEnv) -> Vars {
        vars_of(|cmd| env.apply(cmd))
    }

    fn env_without_token_of(env: &GitEnv) -> Vars {
        vars_of(|cmd| env.apply_without_token(cmd))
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
        assert_eq!(vars["GIT_CONFIG_COUNT"].as_deref(), Some("10"));
        assert_eq!(
            vars["GIT_CONFIG_KEY_3"].as_deref(),
            Some("url.https://github.com/.insteadOf")
        );
        assert_eq!(
            vars["GIT_CONFIG_VALUE_3"].as_deref(),
            Some("git@github.com:")
        );
        assert_eq!(vars["GIT_CONFIG_KEY_7"].as_deref(), Some("a.b"));
        assert!(!vars.contains_key("GIT_CONFIG_KEY_2"));
        assert!(!vars.contains_key("GIT_CONFIG_KEY_10"));
    }

    #[test]
    fn base_vars_and_cleared_fonts_vars() {
        let vars = env_of(&base(0));
        assert_eq!(vars["GIT_CONFIG_COUNT"].as_deref(), Some("6"));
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
        assert_eq!(vars["SCCACHE_SERVER_PORT"].as_deref(), Some("4227"));
        assert_eq!(vars["CRAFT_FONTS_DIR"], None);
    }

    #[test]
    fn credentialed_children_drop_trace_vars() {
        let vars = env_of(&base(0));
        for var in TRACE_VARS {
            assert_eq!(vars.get(var), Some(&None), "{var} must be removed");
        }
    }

    #[test]
    fn sccache_gets_the_private_server_and_no_token() {
        let cfg = Config::from_lookup(
            &Options::default(),
            &Default::default(),
            Path::new("/home/u"),
            |_| None,
        );
        let mut cmd = Command::new("sccache");
        apply_sccache(&mut cmd, &cfg);
        assert_no_token(&cmd);
        let vars = vars_of(|c| apply_sccache(c, &cfg));
        assert_eq!(vars["SCCACHE_SERVER_PORT"].as_deref(), Some("4227"));
        assert_eq!(
            vars["SCCACHE_DIR"].as_deref(),
            Some("/home/u/.cache/craft-forks/sccache")
        );
        assert_eq!(vars["SCCACHE_CACHE_SIZE"].as_deref(), Some("30G"));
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
        let mut env = base(0);
        env.allow_token_for("o/r");
        let vars = env_of(&env);
        assert_eq!(vars[TOKEN_VAR].as_deref(), Some("tok"));
        assert_eq!(vars["GIT_CONFIG_COUNT"].as_deref(), Some("10"));
        assert_eq!(
            vars["GIT_CONFIG_KEY_7"].as_deref(),
            Some("credential.https://github.com/o/r.helper")
        );
        assert_eq!(
            vars["GIT_CONFIG_VALUE_7"].as_deref(),
            Some(CREDENTIAL_HELPER)
        );
    }

    #[test]
    fn helper_answers_only_for_the_allowed_repos() {
        let mut env = base(0);
        env.allow_token_for("o/r");
        let gives_token = |url: &str| {
            let mut cmd = Command::new("git");
            env.apply(&mut cmd);
            cmd.args(["credential", "fill"])
                .envs([
                    ("GIT_CONFIG_GLOBAL", "/dev/null"),
                    ("GIT_CONFIG_NOSYSTEM", "1"),
                ])
                .envs([("GIT_ASKPASS", ""), ("SSH_ASKPASS", "")])
                .current_dir("/")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            let mut child = cmd.spawn().unwrap();
            writeln!(child.stdin.take().unwrap(), "url={url}\n").unwrap();
            let out = child.wait_with_output().unwrap().stdout;
            String::from_utf8(out).unwrap().contains("password=tok")
        };
        for url in ["https://github.com/o/r", "https://github.com/o/r.git"] {
            assert!(gives_token(url), "{url}");
        }
        for url in [
            "https://github.com/o/r-x",
            "https://github.com/o/other",
            "https://github.com",
        ] {
            assert!(!gives_token(url), "{url}");
        }
    }

    #[test]
    fn cargo_gets_no_token_and_no_credential_helper() {
        let mut cmd = Command::new("true");
        base(0).apply_without_token(&mut cmd);
        assert_no_token(&cmd);
        let vars = env_without_token_of(&base(0));
        assert_eq!(vars["GIT_CONFIG_COUNT"].as_deref(), Some("5"));
        assert_eq!(vars["GIT_CONFIG_VALUE_4"].as_deref(), Some(""));
        assert!(!vars.contains_key("GIT_CONFIG_KEY_5"));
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
