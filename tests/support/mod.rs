//! What the integration and end-to-end tests share: a throwaway repository, a real local Board
//! and the stand-in for Termic.
#![allow(dead_code)]

use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};

pub fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

pub fn fake_termic() -> PathBuf {
    root().join("tests/support/fake-termic.mjs")
}

/// A free port that no other test gets. It is below the ports that the system gives out by itself, to
/// connections as well, so nothing takes it before its server starts.
pub fn free_port() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let first = (std::process::id() % 20_000) as u16;
    loop {
        let port = 10_000 + (first + NEXT.fetch_add(1, Ordering::Relaxed)) % 20_000;
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

pub fn signal(name: &str, pid: &str) -> bool {
    let mut kill = Command::new("kill");
    kill.args([name, pid]).stderr(Stdio::null()).status().unwrap().success()
}

/// Writes a shell script that can be run, and returns its path.
pub fn script(path: PathBuf, text: &str) -> String {
    std::fs::write(&path, format!("#!/bin/sh\n{text}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path.to_str().unwrap().into()
}

/// Runs git in `dir` and returns what it printed. Panics when it fails.
pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git").current_dir(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A repository on `main` with one commit, which signs nothing.
pub fn repo(dir: &Path) -> PathBuf {
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    for (k, v) in [("user.name", "Test"), ("user.email", "test@example.com"), ("commit.gpgsign", "false")] {
        git(&repo, &["config", k, v]);
    }
    commit(&repo, "README.md", "hello\n");
    repo.canonicalize().unwrap()
}

/// Writes one file, commits it and returns the commit.
pub fn commit(dir: &Path, file: &str, text: &str) -> String {
    std::fs::write(dir.join(file), text).unwrap();
    git(dir, &["add", file]);
    git(dir, &["commit", "-q", "-m", &format!("Change {file}")]);
    git(dir, &["rev-parse", "HEAD"])
}

/// A real Vercel Board on a free port, stopped when dropped.
pub struct Board {
    child: Child,
    pub url: String,
    pub config_home: PathBuf,
}

impl Board {
    pub fn start(dir: &Path) -> Board {
        let cli = root().join("tests/board/node_modules/@vercel/board/dist/cli.mjs");
        assert!(cli.exists(), "run `npm ci --prefix tests/board` first");
        let port = free_port();
        let config_home = dir.join("xdg");
        let mut child = Command::new("node")
            .arg(cli)
            .args(["serve", "--no-open", "--no-inspect", "--port", &port.to_string(), "--dir"])
            .arg(dir.join("board"))
            .env("XDG_CONFIG_HOME", &config_home)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let start = Instant::now();
        // It answers a moment before it has saved the token that lets us in.
        let saved = config_home.join("board/local");
        let has_token = |f: std::io::Result<std::fs::DirEntry>| {
            f.is_ok_and(|f| std::fs::read_to_string(f.path()).is_ok_and(|text| text.trim_end().ends_with('}')))
        };
        while !std::fs::read_dir(&saved).is_ok_and(|mut d| d.any(has_token)) {
            assert!(start.elapsed() < Duration::from_secs(30), "Board did not start");
            assert!(child.try_wait().unwrap().is_none(), "Board stopped: was its port taken?");
            std::thread::sleep(Duration::from_millis(50));
        }
        Board { child, url: format!("http://127.0.0.1:{port}/api/board"), config_home }
    }
}

impl Board {
    pub fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Board {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Polls until `f` answers, or fails after 20 seconds.
pub async fn eventually<T>(what: &str, mut f: impl AsyncFnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(v) = f().await {
            return v;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}
