#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

#[cfg(unix)]
mod unix {
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
        process::{Child, Stdio},
        thread,
        time::{Duration, Instant},
    };

    use crate::{
        common,
        common::{process::wait_for_process_exit, setup::prepend_to_path},
    };

    const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);
    const SIGNAL_TIMEOUT: Duration = Duration::from_secs(10);
    const EXIT_TIMEOUT: Duration = Duration::from_secs(20);

    const CHILD: &str = r#"#!/bin/sh
echo $$ > "$TURBO_TEST_DIR/child.pid"
printf 'generate started\n'
trap 'printf "generate stopping\n"; touch "$TURBO_TEST_DIR/stopped"; while [ ! -f "$TURBO_TEST_DIR/release" ]; do sleep 0.05; done; printf "generate exited\n"; exit 0' TERM
printf 'generate ready\n'
touch "$TURBO_TEST_DIR/ready"
while :; do sleep 0.05; done
"#;

    struct Fixture {
        _temp: tempfile::TempDir,
        root: PathBuf,
        bin: PathBuf,
    }

    fn fixture() -> Fixture {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("repo");
        let bin = temp.path().join("bin");
        fs::create_dir_all(&root).expect("repo directory");
        fs::create_dir_all(&bin).expect("bin directory");
        fs::write(
            root.join("package.json"),
            r#"{"name":"generate-fixture","packageManager":"npm@10.5.0"}"#,
        )
        .expect("package.json");
        let npx = bin.join("npx");
        fs::write(&npx, CHILD).expect("fake npx");
        fs::set_permissions(&npx, fs::Permissions::from_mode(0o755)).expect("chmod npx");
        Fixture {
            _temp: temp,
            root,
            bin,
        }
    }

    struct TurboChild {
        child: Option<Child>,
    }

    impl TurboChild {
        fn new(root: &Path, bin: &Path, config: &Path) -> Self {
            let mut command = turborepo_testkit::turbo_command(root).expect("turbo command");
            command
                .args(["generate", "--tag", "0.0.0"])
                .env("PATH", prepend_to_path(bin))
                .env("TURBO_TEST_DIR", root)
                .env("TURBO_CONFIG_DIR_PATH", config)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            Self {
                child: Some(command.spawn().expect("spawn turbo")),
            }
        }

        fn child(&mut self) -> &mut Child {
            self.child.as_mut().expect("turbo child consumed")
        }

        fn wait_for_marker(&mut self, path: &Path, timeout: Duration) {
            let start = Instant::now();
            loop {
                if path.exists() {
                    return;
                }
                if let Some(status) = self.child().try_wait().expect("turbo wait") {
                    panic!(
                        "turbo exited with {status} before {} appeared",
                        path.display()
                    );
                }
                if start.elapsed() > timeout {
                    panic!("timed out waiting for {}", path.display());
                }
                thread::sleep(Duration::from_millis(25));
            }
        }

        fn interrupt(&mut self) {
            // SAFETY: `child()` is a live child process of this test.
            let sent = unsafe { libc::kill(self.child().id() as i32, libc::SIGINT) };
            assert_eq!(sent, 0, "send SIGINT to turbo");
        }

        fn assert_running(&mut self) {
            let status = self.child().try_wait().expect("turbo wait");
            assert!(
                status.is_none(),
                "turbo exited before its foreground child finished: {status:?}"
            );
        }

        fn finish(mut self) -> (std::process::ExitStatus, String) {
            let status = wait_for_process_exit(self.child(), EXIT_TIMEOUT);
            let output = self
                .child
                .take()
                .expect("turbo child consumed")
                .wait_with_output()
                .expect("turbo output");
            let combined = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            (status, combined)
        }
    }

    impl Drop for TurboChild {
        fn drop(&mut self) {
            if let Some(child) = &mut self.child {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    #[test]
    fn generate_keeps_turbo_alive_and_forwards_interrupt_to_its_child() {
        let fixture = fixture();
        let config = tempfile::tempdir().expect("config dir");
        let mut turbo = TurboChild::new(&fixture.root, &fixture.bin, config.path());

        turbo.wait_for_marker(&fixture.root.join("ready"), STARTUP_TIMEOUT);
        turbo.interrupt();
        turbo.wait_for_marker(&fixture.root.join("stopped"), SIGNAL_TIMEOUT);
        turbo.assert_running();

        fs::write(fixture.root.join("release"), "").expect("release child");
        let (status, output) = turbo.finish();

        assert!(
            status.success(),
            "turbo should exit with its child: {output}"
        );
        let events = [
            "generate started",
            "generate ready",
            "generate stopping",
            "generate exited",
        ];
        let mut search_from = 0;
        for event in events {
            let offset = output[search_from..]
                .find(event)
                .unwrap_or_else(|| panic!("missing {event:?} in output:\n{output}"));
            search_from += offset + event.len();
        }
        assert_eq!(
            output.matches("generate stopping").count(),
            1,
            "interrupt should reach the child once:\n{output}"
        );

        let child_pid: i32 = fs::read_to_string(fixture.root.join("child.pid"))
            .expect("child pid")
            .trim()
            .parse()
            .expect("numeric child pid");
        common::process::unix::wait_for_process_gone(child_pid, Duration::from_secs(5));
    }
}
