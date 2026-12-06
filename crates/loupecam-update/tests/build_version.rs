#[path = "../build_version.rs"]
mod build_version;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Repo(PathBuf);

impl Repo {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "loupecam-version-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir_all(&path).unwrap();
        let repo = Self(path);
        repo.git(&["init", "-q"]);
        fs::create_dir(repo.0.join("src")).unwrap();
        fs::write(repo.0.join("src/main.rs"), "first\n").unwrap();
        fs::write(repo.0.join("Cargo.toml"), "fixture\n").unwrap();
        repo.commit();
        repo
    }

    fn git(&self, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C").arg(&self.0)
            .args(["-c", "user.name=Version Test", "-c", "user.email=version@example.invalid",
                "-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", self.0.join("absent-global-config"))
            .args(args).output().unwrap();
        assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn commit(&self) {
        self.git(&["add", "."]);
        self.git(&["commit", "-qm", "fixture"]);
    }

    fn version(&self) -> String {
        build_version::resolve(&self.0, "0.1.2", None).unwrap().version.to_string()
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn tags_commits_dirty_and_restoration() {
    let repo = Repo::new();
    repo.git(&["tag", "v0.2.0"]);
    let hash = repo.git(&["rev-parse", "--short=7", "HEAD"]);
    assert_eq!(repo.version(), format!("0.2.0+dev.0.g{hash}"));

    // Untracked files do not affect identity; modified/staged tracked files do.
    fs::write(repo.0.join("untracked"), "ignored\n").unwrap();
    assert!(!repo.version().ends_with(".dirty"));
    fs::write(repo.0.join("src/main.rs"), "second\n").unwrap();
    assert!(repo.version().ends_with(".dirty"));
    repo.git(&["add", "src/main.rs"]);
    assert!(repo.version().ends_with(".dirty"));
    repo.git(&["reset", "-q", "HEAD", "src/main.rs"]);
    repo.git(&["checkout", "--", "src/main.rs"]);
    assert_eq!(repo.version(), format!("0.2.0+dev.0.g{hash}"));

    fs::write(repo.0.join("src/main.rs"), "third\n").unwrap();
    repo.commit();
    assert!(repo.version().starts_with("0.2.0+dev.1.g"));
    repo.git(&["tag", "vnot-a-version"]);
    assert!(repo.version().starts_with("0.2.0+dev.1.g"));
    repo.git(&["tag", "v0.3.0-rc.1"]);
    assert!(repo.version().starts_with("0.3.0-rc.1+dev.0.g"));
}

#[test]
fn release_override_validates_package_and_ignores_dirty_tree() {
    let repo = Repo::new();
    fs::write(repo.0.join("src/main.rs"), "modified\n").unwrap();
    let build = build_version::resolve(&repo.0, "0.2.0", Some("0.2.0")).unwrap();
    assert_eq!(build.version.to_string(), "0.2.0");
    assert!(build.warning.is_none());
    assert!(build_version::resolve(&repo.0, "0.1.2", Some("0.2.0")).is_err());
    assert!(build_version::resolve(&repo.0, "0.1.2", Some("not-semver")).is_err());
}

#[test]
fn missing_history_and_source_archive_are_explicit() {
    let repo = Repo::new();
    let build = build_version::resolve(&repo.0, "0.1.2", None).unwrap();
    assert!(build.version.to_string().starts_with("0.1.2+dev.notag.g"));
    assert!(build.warning.is_some());

    // This directory is inside a repository, but is not itself the workspace.
    let archive = repo.0.join("archive");
    fs::create_dir(&archive).unwrap();
    let build = build_version::resolve(&archive, "0.1.2", None).unwrap();
    assert_eq!(build.version.to_string(), "0.1.2+dev.unknown");
    assert!(build.warning.is_some());

    let shallow = repo.0.join("shallow-copy");
    repo.git(&["clone", "-q", "--depth=1", "--no-local", "--no-tags", ".", shallow.to_str().unwrap()]);
    assert!(build_version::resolve(&shallow, "0.1.2", None).unwrap()
        .version.to_string().starts_with("0.1.2+dev.notag.g"));
    assert!(build_version::inputs(&shallow).iter().any(|p| p.ends_with("shallow")));
}

#[test]
fn worktree_detached_head_and_watched_inputs() {
    let repo = Repo::new();
    repo.git(&["tag", "v0.2.0"]);
    let linked = repo.0.join("linked");
    repo.git(&["worktree", "add", "-q", "--detach", linked.to_str().unwrap()]);
    assert_eq!(build_version::resolve(&linked, "0.1.2", None).unwrap().version.to_string(), repo.version());
    let inputs = build_version::inputs(&linked);
    assert!(inputs.contains(&linked.join(".git")));
    assert!(inputs.contains(&linked.join("src/main.rs")));
    for name in ["HEAD", "index", "refs"] {
        let path = Command::new("git").arg("-C").arg(&linked)
            .args(["rev-parse", "--path-format=absolute", "--git-path", name])
            .output().unwrap();
        let path = PathBuf::from(String::from_utf8(path.stdout).unwrap().trim());
        assert!(inputs.contains(&path), "missing Git input {path:?}");
    }
    assert!(inputs.iter().all(|p| p.exists()));
    assert!(!inputs.contains(&repo.0.join(".git")));

    let before: Vec<_> = inputs.iter().map(|p| fs::metadata(p).unwrap().modified().unwrap()).collect();
    build_version::resolve(&linked, "0.1.2", None).unwrap();
    assert_eq!(build_version::inputs(&linked), inputs);
    let after: Vec<_> = inputs.iter().map(|p| fs::metadata(p).unwrap().modified().unwrap()).collect();
    assert_eq!(before, after, "reading the version must not modify watched inputs");

    fs::remove_file(linked.join("src/main.rs")).unwrap();
    assert!(build_version::inputs(&linked).contains(&linked.join("src/main.rs")));
    assert!(!build_version::inputs(&linked).contains(&linked.join("src")));
    assert!(!build_version::inputs(&linked).contains(&linked));
    repo.git(&["pack-refs", "--all"]);
    assert!(build_version::inputs(&linked).iter().any(|p| p.ends_with("packed-refs")));
}

#[test]
fn unknown_workspace_inputs_do_not_scan_ancestors() {
    let inputs = build_version::inputs(Path::new("nonexistent-source-archive"));
    assert_eq!(inputs, vec![Path::new("nonexistent-source-archive").join("Cargo.toml")]);
}

#[test]
fn missing_git_executable_is_explicit() {
    const CHILD_REPO: &str = "LOUPECAM_TEST_WITHOUT_GIT";
    if let Some(root) = std::env::var_os(CHILD_REPO) {
        let build = build_version::resolve(Path::new(&root), "0.1.2", None).unwrap();
        assert_eq!(build.version.to_string(), "0.1.2+dev.unknown");
        assert!(build.warning.is_some());
        return;
    }
    let repo = Repo::new();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "missing_git_executable_is_explicit"])
        .env(CHILD_REPO, &repo.0)
        .env("PATH", repo.0.join("no-executables"))
        .current_dir(&repo.0)
        .output().unwrap();
    assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
}
