use semver::{BuildMetadata, Version};
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct BuildVersion {
    pub version: Version,
    pub warning: Option<&'static str>,
}

fn git(root: &Path, args: &[&str]) -> Option<String> {
    // A source archive must not inherit the identity of a parent repository.
    if !root.join(".git").exists() {
        return None;
    }
    let output = Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C").arg(root)
        .args(args).output().ok()?;
    output.status.success().then_some(())?;
    String::from_utf8(output.stdout).ok().map(|s| s.trim_end_matches(['\r', '\n']).to_owned())
}

fn described_version(description: &str) -> Option<Version> {
    // Split from the right to preserve tags such as v0.3.0-rc.1.
    let mut parts = description.rsplitn(3, '-');
    let hash = parts.next()?;
    let distance = parts.next()?.parse::<u64>().ok()?;
    let mut version = Version::parse(parts.next()?.strip_prefix('v')?).ok()?;
    let hex = hash.strip_prefix('g')?;
    if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    version.build = BuildMetadata::new(&format!("dev.{distance}.{hash}")).ok()?;
    Some(version)
}

pub fn resolve(root: &Path, package: &str, release: Option<&str>) -> Result<BuildVersion, String> {
    let package = Version::parse(package).map_err(|e| format!("invalid package version: {e}"))?;
    if let Some(release) = release {
        let release = Version::parse(release).map_err(|e| format!("invalid release version: {e}"))?;
        if release != package {
            return Err(format!("release version {release} does not match stamped package version {package}"));
        }
        return Ok(BuildVersion { version: release, warning: None });
    }

    let tags = git(root, &["tag", "--merged", "HEAD"]).unwrap_or_default();
    let tags: Vec<_> = tags.lines().filter(|tag| {
        tag.strip_prefix('v').is_some_and(|v| Version::parse(v).is_ok())
    }).collect();
    let described = if tags.is_empty() {
        None
    } else {
        let mut args = vec!["describe", "--tags", "--long", "--abbrev=7"];
        for tag in tags {
            args.extend(["--match", tag]);
        }
        git(root, &args).and_then(|s| described_version(&s))
    };

    let (mut version, mut warning) = match described {
        Some(version) => (version, None),
        None => {
            let mut version = package;
            let metadata = match git(root, &["rev-parse", "--short=7", "HEAD"]) {
                Some(hash) => format!("dev.notag.g{hash}"),
                None => "dev.unknown".to_owned(),
            };
            version.build = BuildMetadata::new(&metadata).map_err(|e| e.to_string())?;
            (version, Some("release tag or Git history unavailable"))
        }
    };
    let suffix = match git(root, &["status", "--porcelain", "--untracked-files=no"]) {
        Some(status) if !status.is_empty() => ".dirty",
        Some(_) => "",
        None if version.build.as_str() == "dev.unknown" => "",
        None => {
            warning = Some("could not inspect tracked working-tree changes");
            ".unknown"
        }
    };
    version.build = BuildMetadata::new(&format!("{}{suffix}", version.build)).map_err(|e| e.to_string())?;
    Ok(BuildVersion { version, warning })
}

/// Inputs to Cargo's fingerprint: worktree state and refs, never Git objects/logs.
pub fn inputs(root: &Path) -> Vec<PathBuf> {
    let mut paths = vec![root.join("Cargo.toml")];
    if root.join(".git").is_file() {
        paths.push(root.join(".git"));
    }
    for name in ["HEAD", "index", "refs", "packed-refs", "shallow"] {
        if let Some(path) = git(root, &["rev-parse", "--path-format=absolute", "--git-path", name]) {
            let path = PathBuf::from(path);
            if path.exists() {
                paths.push(path);
            }
        }
    }
    if let Some(files) = git(root, &["ls-files", "--cached", "-z"]) {
        for file in files.split('\0').filter(|file| !file.is_empty()) {
            // Keep deleted inputs watched to detect restoration. They deliberately
            // rerun until restored/staged, avoiding parent scans of ignored outputs.
            paths.push(root.join(file));
        }
    }
    paths.sort();
    paths.dedup();
    paths
}
