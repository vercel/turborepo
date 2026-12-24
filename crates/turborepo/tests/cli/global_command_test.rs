//! `turbo setup` and `turbo hook` are answered by the invoking binary from one
//! scan of the command line, before any repository is inferred. The internal
//! helper commands are answered from that same scan.
#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use crate::common::run_turbo;

#[test]
fn the_hook_prints_outside_a_repository_with_or_without_the_stripped_flag() {
    let (shell, expected) = if cfg!(windows) {
        ("powershell", "__TurboHookPrompt")
    } else {
        ("bash", "_turbo_hook()")
    };
    let dir = tempfile::tempdir().unwrap();
    for args in [
        vec!["hook", shell],
        vec!["--single-package", "hook", shell],
        // A profile on a global command is skipped, never reported missing.
        vec!["--heap", "profile.out", "--single-package", "hook", shell],
    ] {
        let output = run_turbo(dir.path(), &args);
        assert_eq!(output.status.code(), Some(0), "{args:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains(expected),
            "{args:?}"
        );
        assert!(
            output.stderr.is_empty(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert!(!dir.path().join("profile.out").exists());
}

#[test]
fn a_rejected_global_command_exits_with_its_own_argument_error() {
    let dir = tempfile::tempdir().unwrap();
    for (args, expected) in [
        (vec!["hook", "nope"], "unsupported shell: nope"),
        (
            vec!["--single-package", "hook", "nope"],
            "unsupported shell: nope",
        ),
        (
            vec!["setup", "--plan=true"],
            "unexpected value for switch '--plan'",
        ),
        (
            vec!["--single-package", "setup", "--plan=true"],
            "unexpected value for switch '--plan'",
        ),
    ] {
        let output = run_turbo(dir.path(), &args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(expected), "{args:?}: {stderr}");
    }
}

#[test]
fn the_lsp_probe_answers_before_cli_initialization() {
    let dir = tempfile::tempdir().unwrap();
    // A normal CLI run fails on this lock and would report it.
    std::fs::write(dir.path().join("turbo.lock"), "not a lock").unwrap();
    let mut original: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    original.sort();

    for args in [
        vec!["__internal_lsp", "--probe"],
        vec!["--skip-infer", "__internal_lsp", "--probe", "--"],
        vec![
            "--single-package",
            "--skip-infer",
            "__internal_lsp",
            "--probe",
        ],
        vec!["--cwd", "missing", "__internal_lsp", "--probe"],
        vec!["--cwd", "run", "__internal_lsp", "--probe"],
    ] {
        let output = run_turbo(dir.path(), &args);
        assert_eq!(output.status.code(), Some(0), "{args:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "turbo-lsp\n",
            "{args:?}"
        );
        assert!(
            output.stderr.is_empty(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let mut after: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    after.sort();
    assert_eq!(after, original, "the probe wrote local state");
}

#[test]
fn a_word_the_scan_cannot_place_does_not_reach_the_internal_lsp_command() {
    let dir = tempfile::tempdir().unwrap();
    let output = run_turbo(dir.path(), &["--not-a-flag", "__internal_lsp", "--probe"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unexpected argument '--not-a-flag' found"),
        "{stderr}"
    );
}
