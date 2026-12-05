//! End-to-end API tests: build a throwaway git repo, mirror it into a temp
//! cache dir, boot the real binary and talk HTTP to it. No network, no GitHub.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime};

fn git(dir: &Path, args: &[&str], dates: Option<(&str, &str)>) -> String {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir).args(args);
    if let Some((author, committer)) = dates {
        cmd.env("GIT_AUTHOR_DATE", author)
            .env("GIT_COMMITTER_DATE", committer);
    }
    let out = cmd
        .output()
        .unwrap_or_else(|e| panic!("spawn git {args:?}: {e}"));
    assert!(
        out.status.success(),
        "git {args:?} failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn commit(dir: &Path, msg: &str, date: &str) {
    git(
        dir,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qm",
            msg,
        ],
        Some((date, date)),
    );
}

struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("xlr8-it-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&root).expect("create sandbox");
        Self { root }
    }

    fn cache(&self) -> PathBuf {
        self.root.join("cache")
    }

    /// Two-commit fixture: a modified file, a new file and a rename.
    fn fixture(&self) -> PathBuf {
        let fx = self.root.join("fixture");
        std::fs::create_dir_all(fx.join("src")).unwrap();
        git(&fx, &["init", "-q"], None);
        git(&fx, &["symbolic-ref", "HEAD", "refs/heads/main"], None);
        std::fs::write(
            fx.join("src/main.rs"),
            "fn main() {\n    println!(\"one\");\n}\n",
        )
        .unwrap();
        std::fs::write(fx.join("README.md"), "# fixture\n").unwrap();
        git(&fx, &["add", "-A"], None);
        commit(&fx, "initial", "2026-01-01T00:00:00 +0000");
        git(&fx, &["tag", "v1"], None);

        // a branch off the first commit, the way a pull request looks: the
        // merge base is not the base branch tip
        git(&fx, &["checkout", "-q", "-b", "pr-branch"], None);
        std::fs::create_dir_all(fx.join("docs")).unwrap();
        std::fs::write(fx.join("docs/pr-note.md"), "PR body\n").unwrap();
        git(&fx, &["add", "-A"], None);
        commit(&fx, "pr work", "2026-01-01T12:00:00 +0000");
        git(&fx, &["checkout", "-q", "main"], None);

        std::fs::write(
            fx.join("src/main.rs"),
            "fn main() {\n    println!(\"two\");\n}\n",
        )
        .unwrap();
        std::fs::write(
            fx.join("src/util.rs"),
            "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n",
        )
        .unwrap();
        std::fs::create_dir_all(fx.join("docs")).unwrap();
        std::fs::rename(fx.join("README.md"), fx.join("docs/README.md")).unwrap();
        git(&fx, &["add", "-A"], None);
        commit(&fx, "second", "2026-01-02T00:00:00 +0000");
        fx
    }

    /// A mirror clone keeps origin pointing at the fixture, so the server
    /// startup fetch stays on disk.
    fn mirror(&self, fixture: &Path) -> PathBuf {
        let dest = self
            .cache()
            .join("xlr8")
            .join("mirrors")
            .join("acme_fixture.git");
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        let out = Command::new("git")
            .args(["clone", "-q", "--mirror"])
            .arg(fixture)
            .arg(&dest)
            .output()
            .expect("spawn git clone");
        assert!(
            out.status.success(),
            "mirror clone failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        dest
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct Server {
    child: Child,
    port: u16,
    log: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    fn boot(sandbox: &Sandbox) -> Self {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let log = sandbox.root.join("server.log");
        let err = std::fs::File::create(&log).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_xlr8"))
            .args(["acme/fixture", "--no-open", "--port", &port.to_string()])
            .env("XDG_CACHE_HOME", sandbox.cache())
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .stdout(Stdio::null())
            .stderr(Stdio::from(err))
            .spawn()
            .expect("spawn xlr8");
        let server = Self { child, port, log };
        for _ in 0..200 {
            if TcpStream::connect(("127.0.0.1", port)).is_ok()
                && server.request("GET", "/api/stats", None).0 == 200
            {
                return server;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!(
            "server never answered on port {port}:\n{}",
            std::fs::read_to_string(&server.log).unwrap_or_default()
        );
    }

    fn request(&self, method: &str, path: &str, body: Option<&str>) -> (u16, String) {
        let mut sock = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n",
            self.port
        );
        if let Some(b) = body {
            req.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                b.len()
            ));
        }
        req.push_str("\r\n");
        if let Some(b) = body {
            req.push_str(b);
        }
        sock.write_all(req.as_bytes()).unwrap();
        let mut buf = Vec::new();
        sock.read_to_end(&mut buf).unwrap();
        let text = String::from_utf8_lossy(&buf).to_string();
        let status = text
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| panic!("no status line in {method} {path}: {text}"));
        (
            status,
            text.split("\r\n\r\n").nth(1).unwrap_or("").to_string(),
        )
    }

    fn json(&self, path: &str) -> serde_json::Value {
        let (status, body) = self.request("GET", path, None);
        assert_eq!(status, 200, "GET {path}: {body}");
        serde_json::from_str(&body).unwrap_or_else(|e| panic!("GET {path}: bad json ({e}): {body}"))
    }
}

#[test]
fn pull_request_prepare_diffs_from_the_merge_base() {
    let sandbox = Sandbox::new();
    let fixture = sandbox.fixture();
    sandbox.mirror(&fixture);
    let srv = Server::boot(&sandbox);

    let v1 = git(&fixture, &["rev-parse", "v1"], None);
    let main = git(&fixture, &["rev-parse", "main"], None);
    let pr = git(&fixture, &["rev-parse", "pr-branch"], None);

    let (status, body) = srv.request(
        "POST",
        &format!("/api/acme/fixture/pr/7/prepare?base={main}&head={pr}"),
        None,
    );
    assert_eq!(status, 200, "prepare: {body}");
    let p: serde_json::Value = serde_json::from_str(&body).expect("json");
    assert_eq!(p["merge_base"], v1, "not the branch point: {body}");
    assert_eq!(p["head"], pr);
    assert_eq!(p["fetched"], false, "branch already mirrored: {body}");

    // the range the UI opens now holds only what the branch added
    let diff = srv.json(&format!("/api/acme/fixture/diff?base={v1}&head={pr}"));
    let files = diff["files"].as_array().expect("files array");
    assert_eq!(files.len(), 1, "files: {files:?}");
    assert_eq!(files[0]["path"], "docs/pr-note.md");
}

#[test]
fn pull_request_head_is_fetched_when_the_mirror_lacks_it() {
    let sandbox = Sandbox::new();
    let fixture = sandbox.fixture();
    let mirror = sandbox.mirror(&fixture);
    let srv = Server::boot(&sandbox);

    // work that lands after the mirror was made and lives only on
    // refs/pull/9/head, the way a fork PR does
    let main = git(&fixture, &["rev-parse", "main"], None);
    git(&fixture, &["checkout", "-q", "-b", "fork-branch"], None);
    std::fs::write(fixture.join("fork.txt"), "from a fork\n").unwrap();
    git(&fixture, &["add", "-A"], None);
    commit(&fixture, "fork work", "2026-01-03T00:00:00 +0000");
    let head = git(&fixture, &["rev-parse", "HEAD"], None);
    git(&fixture, &["update-ref", "refs/pull/9/head", &head], None);
    git(&fixture, &["checkout", "-q", "main"], None);
    git(&fixture, &["branch", "-q", "-D", "fork-branch"], None);

    let armed = Command::new("git")
        .args(["cat-file", "-e", &format!("{head}^{{commit}}")])
        .current_dir(&mirror)
        .status()
        .expect("spawn git cat-file")
        .success();
    assert!(
        !armed,
        "mirror already has the fork commit, test proves nothing"
    );

    let (status, body) = srv.request(
        "POST",
        &format!("/api/acme/fixture/pr/9/prepare?base={main}&head={head}"),
        None,
    );
    assert_eq!(status, 200, "prepare: {body}");
    let p: serde_json::Value = serde_json::from_str(&body).expect("json");
    assert_eq!(p["fetched"], true, "head should have been fetched: {body}");
    assert_eq!(p["merge_base"], main, "branched off main tip: {body}");

    // and the commit is usable now
    let diff = srv.json(&format!("/api/acme/fixture/diff?base={main}&head={head}"));
    let files = diff["files"].as_array().expect("files array");
    assert_eq!(files.len(), 1, "files: {files:?}");
    assert_eq!(files[0]["path"], "fork.txt");
}

#[test]
fn api_serves_a_real_mirror() {
    let sandbox = Sandbox::new();
    let fixture = sandbox.fixture();
    sandbox.mirror(&fixture);
    let srv = Server::boot(&sandbox);

    let repos = srv.json("/api/repos");
    assert_eq!(repos["repos"][0], "acme/fixture");

    let refs = srv.json("/api/acme/fixture/refs");
    let names: Vec<&str> = refs["refs"]
        .as_array()
        .expect("refs array")
        .iter()
        .map(|r| r["name"].as_str().unwrap_or_default())
        .collect();
    assert!(names.contains(&"main"), "refs: {names:?}");
    assert!(names.contains(&"v1"), "tag missing from refs: {names:?}");

    let commits = srv.json("/api/acme/fixture/commits?limit=10");
    let list = commits["commits"].as_array().expect("commits array");
    assert_eq!(list.len(), 2);
    assert_eq!(list[0]["summary"], "second");
    assert_eq!(list[0]["id"].as_str().unwrap().len(), 40);

    let count = srv.json("/api/acme/fixture/commits?limit=10&count=1");
    assert_eq!(count["count"], 2);

    let diff = srv.json("/api/acme/fixture/diff?base=v1&head=main");
    let files = diff["files"].as_array().expect("files array");
    assert_eq!(files.len(), 3, "files: {files:?}");
    let stat = |p: &str| {
        files
            .iter()
            .find(|f| f["path"] == p)
            .unwrap_or_else(|| panic!("{p} missing from {files:?}"))
    };
    assert_eq!(stat("src/main.rs")["additions"], 1);
    assert_eq!(stat("src/main.rs")["deletions"], 1);
    assert_eq!(stat("src/util.rs")["additions"], 3);
    assert_eq!(stat("src/util.rs")["deletions"], 0);
    assert_eq!(stat("docs/README.md")["old_path"], "README.md");
    assert_eq!(diff["total_additions"], 4);
    assert_eq!(diff["total_deletions"], 1);

    let file = srv.json("/api/acme/fixture/file?base=v1&head=main&path=src/main.rs");
    let hunks = file["hunks"].as_array().expect("hunks array");
    assert_eq!(hunks.len(), 1, "hunks: {hunks:?}");
    let lines: Vec<(String, String)> = hunks[0]["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            (
                l["kind"].as_str().unwrap_or_default().to_string(),
                l["text"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    assert!(
        lines.iter().any(|(k, t)| k == "add" && t.contains("two")),
        "no added line: {lines:?}"
    );
    assert!(
        lines.iter().any(|(k, t)| k == "del" && t.contains("one")),
        "no deleted line: {lines:?}"
    );

    let tree = srv.json("/api/acme/fixture/tree?ref=main");
    let entries: Vec<&str> = tree["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap_or_default())
        .collect();
    assert!(
        entries.contains(&"src") && entries.contains(&"docs"),
        "tree: {entries:?}"
    );

    let blob = srv.json("/api/acme/fixture/blob?ref=main&path=src/util.rs");
    assert_eq!(blob["binary"], false);
    assert!(
        blob["text"]
            .as_str()
            .unwrap_or_default()
            .contains("pub fn add"),
        "blob body: {blob}"
    );

    let files_resp = srv.json("/api/acme/fixture/files?ref=main");
    let paths: Vec<&str> = files_resp["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f.as_str().unwrap_or_default())
        .collect();
    assert!(paths.contains(&"src/util.rs"), "files: {paths:?}");
    assert!(paths.contains(&"docs/README.md"), "files: {paths:?}");

    let meta = srv.json("/api/acme/fixture/meta?ref=main&path=src/util.rs");
    assert!(meta["size"].as_u64().unwrap_or(0) > 0, "meta: {meta}");

    let (status, body) = srv.request(
        "GET",
        "/api/acme/fixture/search?q=util&ref=main&fresh=1",
        None,
    );
    assert_eq!(status, 200, "search: {body}");

    let (status, body) = srv.request(
        "GET",
        "/api/acme/fixture/file?base=v1&head=main&path=nope.rs",
        None,
    );
    assert_eq!(status, 404, "unknown path: {body}");
    let (status, _) = srv.request(
        "GET",
        "/api/acme/fixture/file?base=v1&path=src/main.rs",
        None,
    );
    assert_eq!(status, 400);
    let (status, body) = srv.request("POST", "/api/sync", Some(r#"{"repo":"not-a-repo"}"#));
    assert_eq!(status, 400, "bad sync input: {body}");
}
