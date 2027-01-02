use std::{
    io::Write,
    process::{Command, Stdio},
};

use turbopath::{AbsoluteSystemPath, AbsoluteSystemPathBuf};

use crate::OidHash;

pub(crate) fn tmp_dir() -> (tempfile::TempDir, AbsoluteSystemPathBuf) {
    let tmp_dir = tempfile::tempdir().unwrap();
    let dir = AbsoluteSystemPathBuf::try_from(tmp_dir.path())
        .unwrap()
        .to_realpath()
        .unwrap();
    (tmp_dir, dir)
}

pub(crate) fn require_git_cmd(repo_root: &AbsoluteSystemPath, args: &[&str]) {
    let output = Command::new("git")
        .args(args)
        .current_dir(repo_root)
        .output()
        .unwrap_or_else(|e| panic!("failed to run git {:?}: {}", args, e));
    assert!(
        output.status.success(),
        "git {:?} failed in {}: {}",
        args,
        repo_root,
        String::from_utf8_lossy(&output.stderr),
    );
}

pub(crate) fn init_repo(repo_root: &AbsoluteSystemPath) {
    let cmds: &[&[&str]] = &[
        &["init", "."],
        &["config", "--local", "user.name", "test"],
        &["config", "--local", "user.email", "test@example.com"],
    ];
    for cmd in cmds {
        require_git_cmd(repo_root, cmd);
    }
}

pub(crate) fn init_repo_with_object_format(repo_root: &AbsoluteSystemPath, object_format: &str) {
    let object_format = format!("--object-format={object_format}");
    require_git_cmd(repo_root, &["init", &object_format, "."]);
    init_repo(repo_root);
}

pub(crate) fn commit_all(repo_root: &AbsoluteSystemPath) {
    let cmds: &[&[&str]] = &[&["add", "."], &["commit", "-m", "test commit"]];
    for cmd in cmds {
        require_git_cmd(repo_root, cmd);
    }
}

pub(crate) fn git_hash_objects(
    repo_root: &AbsoluteSystemPath,
    paths: &[&str],
    no_filters: bool,
) -> Vec<OidHash> {
    let mut cmd = Command::new("git");
    cmd.arg("hash-object");
    if no_filters {
        cmd.arg("--no-filters");
    }
    cmd.arg("--stdin-paths")
        .current_dir(repo_root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().expect("failed to spawn git hash-object");
    {
        let stdin = child.stdin.as_mut().expect("stdin must be piped");
        for path in paths {
            writeln!(stdin, "{path}").unwrap();
        }
    }

    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "git hash-object --stdin-paths failed in {}: {}",
        repo_root,
        String::from_utf8_lossy(&output.stderr),
    );

    let stdout = String::from_utf8(output.stdout).unwrap();
    let hashes: Vec<OidHash> = stdout
        .lines()
        .map(|line| OidHash::from_hex_str(line.trim()))
        .collect();
    assert_eq!(
        hashes.len(),
        paths.len(),
        "git hash-object returned {} hashes for {} paths",
        hashes.len(),
        paths.len()
    );
    hashes
}
