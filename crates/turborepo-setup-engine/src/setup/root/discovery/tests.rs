#![allow(clippy::unwrap_used)]

use std::{fs, sync::Arc};

use turborepo_setup::git::FakeGit;

use super::*;

const ENABLED: &str = r#"{"futureFlags":{"experimentalSetup":true}}"#;

struct Fixture {
    _temp: tempfile::TempDir,
    root: AbsoluteSystemPathBuf,
    nested: AbsoluteSystemPathBuf,
    git: Arc<FakeGit>,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = AbsoluteSystemPathBuf::try_from(temp.path())
            .unwrap()
            .to_realpath()
            .unwrap();
        root.join_component(".git").create_dir_all().unwrap();
        root.join_component("turbo.json")
            .create_with_contents(ENABLED)
            .unwrap();
        let nested = root.join_components(&["apps", "web"]);
        nested.create_dir_all().unwrap();
        Self {
            _temp: temp,
            root,
            nested,
            git: FakeGit::shared(),
        }
    }

    fn capture(&self, cwd: &str, config: Option<&str>) -> Discovery {
        self.capture_at(Some(cwd), config, &self.root).unwrap()
    }

    fn capture_at(
        &self,
        cwd: Option<&str>,
        config: Option<&str>,
        invocation: &AbsoluteSystemPath,
    ) -> Result<Discovery, Error> {
        Discovery::capture_at(cwd, config, invocation, self.git.clone())
    }

    fn discovery(&self) -> Discovery {
        self.capture("apps/web", None)
    }
}

#[test]
fn real_parser_captures_relative_and_absolute_invocation_once() {
    let f = Fixture::new();
    for cwd in ["apps/web", f.nested.as_str()] {
        let d = f.capture(cwd, None);
        assert!(d.explicit_cwd);
        assert_eq!(d.cwd, f.nested);
        assert_eq!(d.root_path(), &*f.root);
        assert_eq!(d.snapshot_root().unwrap(), &*f.root);
        assert!(d.flags().experimental_setup);
        assert!(d.source_eligibility().node());
        assert!(!d.source_eligibility().cargo());
        assert!(!d.source_eligibility().python());
        assert!(!d.source_eligibility().go());
        assert!(d.revalidate().unwrap());
    }
    let d = f.capture_at(None, None, &f.nested).unwrap();
    assert!(!d.explicit_cwd);
    assert_eq!(d.root_path(), &*f.root);
    assert!(d.revalidate().unwrap());
}

#[test]
fn explicit_config_is_invocation_relative_not_cwd_relative() {
    let f = Fixture::new();
    f.root
        .join_component("turbo.jsonc")
        .create_with_contents(ENABLED)
        .unwrap();
    assert!(matches!(
        f.capture_at(Some("apps/web"), None, &f.root),
        Err(Error::Config(_))
    ));
    for config in ["turbo.jsonc", f.root.join_component("turbo.jsonc").as_str()] {
        let d = f.capture("apps/web", Some(config));
        assert_eq!(
            d.config.as_ref().unwrap(),
            &f.root.join_component("turbo.jsonc")
        );
        assert_eq!(d.snapshot_root().unwrap(), &*f.root);
        assert!(d.revalidate().unwrap());
    }
}

#[test]
fn unsupported_custom_config_still_gates_but_cannot_be_guarded() {
    let f = Fixture::new();
    f.root
        .join_component("custom.json")
        .create_with_contents(ENABLED)
        .unwrap();
    let d = f.capture("apps/web", Some("custom.json"));
    assert!(d.flags().experimental_setup);
    assert!(matches!(d.snapshot_root(), Err(Error::UnsupportedConfig)));
    assert!(matches!(d.revalidate(), Err(Error::UnsupportedConfig)));
    assert_eq!(format!("{d:?}"), "Discovery { .. }");
    assert!(
        !Error::UnsupportedConfig
            .to_string()
            .contains(f.root.as_str())
    );
    assert!(!f.root.join_component(".turbo").exists());
}

#[test]
fn same_root_flag_and_eligibility_drift_is_not_a_root_only_check() {
    for flag in [
        "experimentalSetup",
        "experimentalCargoWorkspaces",
        "experimentalPythonWorkspaces",
        "experimentalGoWorkspaces",
        "errorsOnlyShowHash",
    ] {
        let f = Fixture::new();
        let d = f.discovery();
        let changed = if flag == "experimentalSetup" {
            r#"{"futureFlags":{"experimentalSetup":false}}"#.to_owned()
        } else {
            format!(r#"{{"futureFlags":{{"experimentalSetup":true,"{flag}":true}}}}"#)
        };
        f.root
            .join_component("turbo.json")
            .create_with_contents(&changed)
            .unwrap();
        assert!(!d.revalidate().unwrap(), "{flag}");
        assert_eq!(infer(&f.nested, true, None).unwrap().path, f.root);
        assert_eq!(
            d.flags(),
            FutureFlags {
                experimental_setup: true,
                ..Default::default()
            }
        );
        assert!(!d.source_eligibility().cargo());
    }
}

#[test]
fn non_js_markers_and_version_files_are_ignored_until_their_flag_is_on() {
    for (flag, marker, body, version) in [
        (
            "experimentalCargoWorkspaces",
            "Cargo.toml",
            "[workspace]\nmembers = []\n",
            "rust-toolchain.toml",
        ),
        (
            "experimentalPythonWorkspaces",
            "pyproject.toml",
            "[tool.uv.workspace]\nmembers = []\n",
            ".python-version",
        ),
        ("experimentalGoWorkspaces", "go.work", "go 1.22\n", "go.mod"),
    ] {
        let f = Fixture::new();
        let d = f.discovery();
        f.nested
            .join_component(marker)
            .create_with_contents(body)
            .unwrap();
        f.nested
            .join_component(version)
            .create_with_contents("ignored version request")
            .unwrap();
        assert!(d.revalidate().unwrap(), "inactive {marker}");
        f.root
            .join_component("turbo.json")
            .create_with_contents(format!(
                r#"{{"futureFlags":{{"experimentalSetup":true,"{flag}":true}}}}"#
            ))
            .unwrap();
        assert!(
            matches!(d.revalidate(), Err(Error::Nested { .. })),
            "active {marker}"
        );
        fs::remove_file(f.nested.join_component(marker)).unwrap();
        let active = f.discovery();
        let eligible = active.source_eligibility();
        assert_eq!(eligible.cargo(), flag == "experimentalCargoWorkspaces");
        assert_eq!(eligible.python(), flag == "experimentalPythonWorkspaces");
        assert_eq!(eligible.go(), flag == "experimentalGoWorkspaces");
        assert!(active.revalidate().unwrap());
    }
}

#[test]
fn new_nested_js_root_markers_preserve_root_diagnostics() {
    for (marker, body) in [
        ("turbo.json", ENABLED),
        ("turbo.jsonc", ENABLED),
        ("pnpm-workspace.yaml", "packages: []\n"),
        ("package.json", r#"{"workspaces":[]}"#),
        ("package.json", r#"{"name":"independent"}"#),
    ] {
        for explicit_config in [None, Some("turbo.json")] {
            let f = Fixture::new();
            let d = f.capture("apps/web", explicit_config);
            f.nested
                .join_component(marker)
                .create_with_contents(body)
                .unwrap();
            if marker.starts_with("turbo.json") && explicit_config.is_none() {
                assert!(!d.revalidate().unwrap(), "{marker}");
            } else {
                assert!(
                    matches!(d.revalidate(), Err(Error::Nested { .. })),
                    "{marker}"
                );
            }
            assert!(!f.root.join_component(".turbo").exists());
        }
    }
}

#[test]
fn new_ancestor_config_is_ambiguous_and_disabled_setup_has_no_eligible_sources() {
    let f = Fixture::new();
    let start = f.nested.join_component("src");
    start.create_dir_all().unwrap();
    let d = f.capture(start.as_str(), None);
    f.nested
        .join_component("turbo.json")
        .create_with_contents(ENABLED)
        .unwrap();
    assert!(matches!(d.revalidate(), Err(Error::Ambiguous { .. })));
    f.root.join_component("turbo.json").create_with_contents(
        r#"{"futureFlags":{"experimentalCargoWorkspaces":true,"experimentalPythonWorkspaces":true,"experimentalGoWorkspaces":true}}"#,
    ).unwrap();
    let disabled = f.capture(".", None);
    let policy = disabled.source_eligibility();
    assert!(!policy.node() && !policy.cargo() && !policy.python() && !policy.go());
    assert!(disabled.revalidate().unwrap());
}

#[test]
fn included_js_member_stays_valid_until_outer_workspace_membership_changes() {
    let f = Fixture::new();
    f.root
        .join_component("package.json")
        .create_with_contents(r#"{"workspaces":["apps/*"]}"#)
        .unwrap();
    f.nested
        .join_component("package.json")
        .create_with_contents(r#"{"name":"web"}"#)
        .unwrap();
    f.nested
        .join_component("turbo.json")
        .create_with_contents(r#"{"extends":["//"]}"#)
        .unwrap();
    let d = f.discovery();
    assert!(d.revalidate().unwrap());
    f.root
        .join_component("package.json")
        .create_with_contents(r#"{"workspaces":["other/*"]}"#)
        .unwrap();
    assert!(matches!(d.revalidate(), Err(Error::Nested { .. })));
}

#[test]
fn config_selection_drift_and_malformed_roots_are_not_hidden() {
    let f = Fixture::new();
    let d = f.discovery();
    fs::rename(
        f.root.join_component("turbo.json"),
        f.root.join_component("turbo.jsonc"),
    )
    .unwrap();
    assert!(!d.revalidate().unwrap());
    f.root
        .join_component("turbo.jsonc")
        .create_with_contents("{invalid")
        .unwrap();
    assert!(matches!(d.revalidate(), Err(Error::TurboJson(_))));
}

#[test]
fn explicit_exact_root_does_not_begin_searching_ancestors_on_recheck() {
    let f = Fixture::new();
    f.nested
        .join_component("turbo.json")
        .create_with_contents(ENABLED)
        .unwrap();
    let exact = f.capture("apps/web", None);
    assert_eq!(exact.root_path(), &*f.nested);
    assert!(exact.revalidate().unwrap());
    assert!(matches!(
        f.capture_at(None, None, &f.nested),
        Err(Error::Ambiguous { .. })
    ));
}

#[test]
fn modeled_download_checks_fail_before_storage_and_preserve_prior_selection() {
    for prior in [false, true] {
        let f = Fixture::new();
        let d = f.discovery();
        let config_before = fs::read(f.root.join_component("turbo.json")).unwrap();
        let inventory = f
            .root
            .join_components(&[".turbo", "tools", "manifest.json"]);
        if prior {
            inventory.parent().unwrap().create_dir_all().unwrap();
            inventory.create_with_contents("prior selection").unwrap();
        }
        let download = || {
            f.nested.join_component(".git").create_dir_all().unwrap();
            f.nested
                .join_component("turbo.json")
                .create_with_contents(ENABLED)
                .unwrap();
        };
        download();
        assert_eq!(infer(&f.nested, true, None).unwrap().path, f.nested);
        assert_eq!(
            config_before,
            fs::read(f.root.join_component("turbo.json")).unwrap()
        );
        assert!(!d.revalidate().unwrap());
        let guarded_publish = || -> Result<bool, Error> {
            if !d.revalidate()? {
                return Ok(false);
            }
            inventory.parent().unwrap().create_dir_all().unwrap();
            inventory.create_with_contents("new selection").unwrap();
            Ok(true)
        };
        assert!(!guarded_publish().unwrap());
        if prior {
            assert_eq!(fs::read_to_string(inventory).unwrap(), "prior selection");
        } else {
            assert!(!f.root.join_component(".turbo").exists());
        }
    }
}

#[cfg(unix)]
#[test]
fn git_init_and_worktree_file_boundaries_change_nested_discovery() {
    let f = Fixture::new();
    let d = f.discovery();
    turborepo_setup::git::fake_repository(f.nested.as_std_path()).unwrap();
    assert!(!d.revalidate().unwrap());
    fs::remove_dir_all(f.nested.join_component(".git")).unwrap();
    let again = f.discovery();
    f.nested
        .join_component(".git")
        .create_with_contents("gitdir: /not-probed/worktrees/web\n")
        .unwrap();
    assert!(!again.revalidate().unwrap());
    let explicit = f.capture(".", Some("turbo.json"));
    assert!(explicit.revalidate().unwrap());
    assert!(matches!(
        f.capture_at(Some("apps/web"), Some("turbo.json"), &f.root),
        Err(Error::Nested { .. })
    ));
}

#[cfg(unix)]
#[test]
fn cwd_and_config_symlink_retargeting_cannot_redirect_captured_context() {
    let f = Fixture::new();
    let second = f.root.join_component("second");
    second.create_dir_all().unwrap();
    second.join_component(".git").create_dir_all().unwrap();
    second
        .join_component("turbo.json")
        .create_with_contents(ENABLED)
        .unwrap();
    let link = f.root.join_component("linked");
    std::os::unix::fs::symlink(&f.nested, &link).unwrap();
    let d = f.capture("linked", None);
    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&second, &link).unwrap();
    assert!(!d.revalidate().unwrap());
    let config_link = f.root.join_component("selected");
    std::os::unix::fs::symlink(f.root.join_component("turbo.json"), &config_link).unwrap();
    let custom = f.capture(".", Some("selected"));
    assert!(matches!(custom.revalidate(), Err(Error::UnsupportedConfig)));
    fs::remove_file(&config_link).unwrap();
    let config_link = f.root.join_component("turbo.jsonc");
    std::os::unix::fs::symlink(f.root.join_component("turbo.json"), &config_link).unwrap();
    let custom = f.capture(".", Some("turbo.jsonc"));
    assert!(custom.revalidate().unwrap());
    fs::remove_file(&config_link).unwrap();
    std::os::unix::fs::symlink(second.join_component("turbo.json"), &config_link).unwrap();
    assert!(matches!(custom.revalidate(), Err(Error::Outside { .. })));
}

#[test]
fn effective_worktree_comes_from_the_injected_git() {
    use turborepo_setup::git::Failure;
    let f = Fixture::new();
    fs::remove_dir(f.root.join_component(".git")).unwrap();
    turborepo_setup::git::fake_repository(f.root.as_std_path()).unwrap();
    let d = f.discovery();
    let asked = f.git.queries();
    assert!(asked > 0);
    assert!(d.revalidate().unwrap());
    assert!(f.git.queries() > asked);
    f.git
        .set_toplevel(f.root.as_std_path(), f.nested.as_std_path());
    assert!(!d.revalidate().unwrap());
    f.git
        .set_toplevel(f.root.as_std_path(), f.root.as_std_path());
    assert!(d.revalidate().unwrap());
    f.git
        .fail(Some(Failure::Fatal("fatal: not a git repository".into())));
    let error = d.revalidate().err().unwrap().to_string();
    assert!(
        error.contains("cannot guard effective Git worktree"),
        "{error}"
    );
    f.git.fail(Some(Failure::Spawn));
    let error = d.revalidate().err().unwrap().to_string();
    assert!(error.contains("not found on PATH"), "{error}");
}

#[test]
fn uncommitted_lock_reads_git_status_for_the_root_lock_and_tolerates_failure() {
    use turborepo_setup::git::Failure;

    use super::UncommittedLock;
    let f = Fixture::new();
    let d = f.discovery();
    assert_eq!(d.uncommitted_lock(), None);
    let lock = f.root.join_component("turbo.lock");
    for (code, expected) in [
        ("??", UncommittedLock::New),
        ("A ", UncommittedLock::New),
        ("AM", UncommittedLock::New),
        (" M", UncommittedLock::Modified),
        ("M ", UncommittedLock::Modified),
    ] {
        f.git.set_status(lock.as_std_path(), code);
        assert_eq!(d.uncommitted_lock(), Some(expected), "{code}");
    }
    f.git
        .fail(Some(Failure::Fatal("fatal: not a git repository".into())));
    assert_eq!(d.uncommitted_lock(), None);
    f.git.fail(Some(Failure::Spawn));
    assert_eq!(d.uncommitted_lock(), None);
}

#[test]
fn source_eligibility_matrix_matches_effective_plan_and_ecosystems() {
    use turborepo_repository::toolchain::ToolchainId;
    use turborepo_setup::lock::Ecosystems;
    use turborepo_turbo_json::{DependencyPolicy, SetupPolicy, ToolPolicy};

    use crate::setup::effective::{self, Source};

    let default_policy = SetupPolicy::default();

    for bits in 0u8..16 {
        let setup = bits & 1 != 0;
        let cargo = bits & 2 != 0;
        let python = bits & 4 != 0;
        let go = bits & 8 != 0;

        for unrelated in [false, true] {
            let flags = FutureFlags {
                experimental_setup: setup,
                experimental_cargo_workspaces: cargo,
                experimental_python_workspaces: python,
                experimental_go_workspaces: go,
                errors_only_show_hash: unrelated,
                ..Default::default()
            };

            let eligible = SourceEligibility::from_flags(flags);
            assert_eq!(eligible.node(), setup, "bits={bits:#06b}");
            assert_eq!(eligible.cargo(), setup && cargo, "bits={bits:#06b}");
            assert_eq!(eligible.python(), setup && python, "bits={bits:#06b}");
            assert_eq!(eligible.go(), setup && go, "bits={bits:#06b}");

            let mut expected_toolchains = Vec::new();
            if setup {
                expected_toolchains.push(ToolchainId::JAVASCRIPT);
                if cargo {
                    expected_toolchains.push(ToolchainId::RUST);
                }
                if python {
                    expected_toolchains.push(ToolchainId::PYTHON);
                }
                if go {
                    expected_toolchains.push(ToolchainId::GO);
                }
            }
            let actual_toolchains: Vec<_> = eligible.toolchains().collect();
            assert_eq!(actual_toolchains, expected_toolchains, "bits={bits:#06b}");

            assert_eq!(
                crate::managed::discovery_probes_tools(&flags),
                eligible.cargo() || eligible.python() || eligible.go(),
                "bits={bits:#06b}"
            );
            assert_eq!(
                effective::ecosystems(&flags, &default_policy),
                Ecosystems {
                    rust: eligible.cargo(),
                    python: eligible.python(),
                    go: eligible.go(),
                },
                "bits={bits:#06b}"
            );

            for tools_only in [false, true] {
                let plan = effective::Plan::new(&default_policy, eligible.toolchains(), tools_only);
                assert_eq!(plan.toolchains().len(), expected_toolchains.len());
                assert!(plan.report().is_empty());
                assert_eq!(plan.tools_only(), tools_only || !setup);
                assert_eq!(plan.all_tools_skipped(), !setup);
                for toolchain in plan.toolchains() {
                    assert_eq!(toolchain.tools, (ToolPolicy::Managed, Source::Inferred));
                    assert_eq!(
                        toolchain.dependencies,
                        if tools_only {
                            (DependencyPolicy::Skip, Source::Cli(effective::TOOLS_ONLY))
                        } else {
                            (DependencyPolicy::Locked, Source::Inferred)
                        }
                    );
                }
            }
        }
    }
}
