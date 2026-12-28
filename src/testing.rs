//! Helpers shared by the unit tests: temp dirs, git repos and a scripted GitHub API.

use crate::cli::Options;
use crate::config::Config;
use crate::context::Ctx;
use crate::gitenv::GitEnv;
use crate::github::Clients;
use crate::repo::{RepoItem, RepoKind};
use octocrab::Octocrab;
use octocrab::service::middleware::retry::RetryConfig;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// An empty directory, removed on drop.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new() -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "craft-builder-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Deref for TempDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(["-c", "commit.gpgsign=false"])
        .args(["-c", "init.defaultBranch=main"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// Writes and commits `file`, with `content` as the message too; returns the new commit's sha.
pub fn commit(dir: &Path, file: &str, content: &str) -> String {
    let path = dir.join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
    git(dir, &["add", file]);
    git(dir, &["commit", "-q", "-m", content]);
    git(dir, &["rev-parse", "HEAD"])
}

/// An empty repo on `main` at `dir`.
pub fn init(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q"]);
}

pub fn clone(origin: &Path, dest: &Path) {
    let [origin, dest] = [origin, dest].map(|p| p.to_str().unwrap());
    git(Path::new("/"), &["clone", "-q", origin, dest]);
}

/// Commits an app crate named `name`, version 1.2.3, with its `Cargo.lock`.
pub fn commit_app(dir: &Path, name: &str) {
    let package = format!("name = \"{name}\"\nversion = \"1.2.3\"\n");
    let manifest = format!("[package]\n{package}edition = \"2021\"\n");
    let lock = format!("version = 4\n\n[[package]]\n{package}");
    commit(dir, "Cargo.toml", &manifest);
    commit(dir, "Cargo.lock", &lock);
    commit(dir, "src/main.rs", "fn main() {}\n");
}

/// Our fork `O/<name>` of `Up/<name>`, on `main`.
pub fn fork(name: &str) -> RepoItem {
    RepoItem {
        repo: format!("O/{name}"),
        is_fork: true,
        archived: false,
        permission: "ADMIN".into(),
        branch: "main".into(),
        parent: format!("Up/{name}"),
        kind: RepoKind::App,
    }
}

/// The default config with every directory under `root`.
pub fn config(root: &Path) -> Config {
    let home = root.join("home");
    Config::from_lookup(&Options::default(), &Default::default(), &home, |_| None)
}

pub fn git_env(cfg: &Config) -> GitEnv {
    GitEnv::with_inherited_count(cfg, "tok", 0)
}

/// A GitHub API on localhost. Each scripted reply answers one request for its route, in order;
/// a request without one gets a 404 with the message `unscripted`. A comparison without one says
/// `behind` instead, and isn't recorded.
pub struct FakeGitHub {
    pub client: Octocrab,
    pub base: String,
    requests: Arc<Mutex<Vec<String>>>,
}

/// `METHOD path`, status and body. `{base}` in the body becomes the server's URL.
pub type Reply<'a> = (&'a str, u16, Value);

impl FakeGitHub {
    pub fn start(replies: &[Reply]) -> Self {
        Self::with_scopes("", replies)
    }

    /// Every response reports `scopes` in `x-oauth-scopes`.
    pub fn with_scopes(scopes: &str, replies: &[Reply]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let mut replies: Vec<(String, u16, String)> = replies
            .iter()
            .map(|(route, status, body)| {
                let body = body.to_string().replace("{base}", &base);
                ((*route).to_owned(), *status, body)
            })
            .collect();
        let scopes = scopes.to_owned();
        let server = base.clone();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let (route, body) = read_request(&stream);
                let request = format!("{route} {body}").trim_end().to_owned();
                let scripted = replies.iter().position(|(r, ..)| *r == route);
                let comparison = scripted.is_none() && route.contains("/compare/");
                if !comparison {
                    seen.lock().unwrap().push(request);
                }
                let (status, body) = match scripted {
                    Some(i) => {
                        let (_, status, body) = replies.remove(i);
                        (status, body)
                    }
                    None if comparison => (200, json!({ "status": "behind" }).to_string()),
                    None => (404, json!({ "message": "unscripted" }).to_string()),
                };
                // A 204 has no body, not even an empty JSON object.
                let body = if status == 204 { "" } else { &body };
                write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nx-oauth-scopes: {scopes}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let client = Octocrab::builder()
            .base_uri(server)
            .unwrap()
            .add_retry_config(RetryConfig::None)
            .build()
            .unwrap();
        Self {
            client,
            base,
            requests,
        }
    }

    /// `METHOD path body` of every request so far.
    pub fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }

    pub fn ctx(&self, cfg: Config) -> Ctx {
        Ctx {
            cfg,
            gh: Clients {
                api: self.client.clone(),
                uploads: self.client.clone(),
            },
            token: "tok".into(),
            gh_user: "me".into(),
        }
    }
}

/// `METHOD path` and the body.
fn read_request(stream: &TcpStream) -> (String, String) {
    let mut reader = BufReader::new(stream);
    let mut start = String::new();
    reader.read_line(&mut start).unwrap();
    let mut length = 0;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).unwrap();
        let Some((name, value)) = header.split_once(':') else {
            break;
        };
        if name.eq_ignore_ascii_case("content-length") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let route = start.rsplit_once(' ').unwrap().0.to_owned();
    (route, String::from_utf8(body).unwrap())
}
