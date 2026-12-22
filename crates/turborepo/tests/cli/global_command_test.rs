//! `turbo setup` and `turbo hook` are answered by the invoking binary from one
//! scan of the command line, before any repository is inferred.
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
