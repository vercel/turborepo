#![allow(clippy::disallowed_methods)]

use super::*;

/// Sets up `tools` for `repo`, staging each tree with `stage`. Also returns
/// whether setup asked the caller to record an environment.
fn setup(
    store: &UserStore,
    repo: &Path,
    tools: &[Tool],
    stage: impl FnMut(&Tool, &Path) -> Result<(), Error>,
) -> (Result<Ensured, Error>, bool) {
    let selection = Selection::new(tools.to_vec()).unwrap();
    let recorded = Cell::new(false);
    let result = store
        .begin_setup(repo, Reuse::Sealed)
        .unwrap()
        .ensure(&selection, stage, |_| {
            recorded.set(true);
            Ok(())
        });
    (result, recorded.get())
}

fn count(store: &UserStore, kind: &str) -> usize {
    fs::read_dir(store.root().join(kind)).unwrap().count()
}

fn assert_nothing_published(store: &UserStore, repo: &Path) {
    for kind in ["trees", "envs", "repos", "tmp"] {
        assert_eq!(count(store, kind), 0, "{kind} is not empty");
    }
    assert!(!repo.join(".turbo").exists());
}

#[test]
fn a_staged_link_out_of_its_tree_is_rejected_and_nothing_is_published() {
    let f = fixture();
    let repo = repo();
    let (result, recorded) = setup(&f.store, repo.path(), &[tool("node")], |tool, root| {
        populate(tool, root)?;
        fs::write(root.join("../x"), "outside").map_err(|source| crate::Error::Io {
            operation: "a_staged_link_out_of_its_tree_is_rejected_and_nothing_is_published",
            source,
        })?;
        symlink("../../x", root.join("bin/escape")).map_err(|source| crate::Error::Io {
            operation: "a_staged_link_out_of_its_tree_is_rejected_and_nothing_is_published",
            source,
        })?;
        Ok(())
    });
    assert!(matches!(result, Err(Error::UnsafePath)), "{result:?}");
    assert!(!recorded);
    assert_nothing_published(&f.store, repo.path());
}

#[test]
fn a_staged_absolute_link_is_rejected_even_into_its_own_tree() {
    let f = fixture();
    let repo = repo();
    let (result, recorded) = setup(&f.store, repo.path(), &[tool("node")], |tool, root| {
        populate(tool, root)?;
        symlink(root.join("bin/tool"), root.join("bin/absolute")).map_err(|source| {
            crate::Error::Io {
                operation: "a_staged_absolute_link_is_rejected_even_into_its_own_tree",
                source,
            }
        })?;
        Ok(())
    });
    assert!(matches!(result, Err(Error::UnsafePath)), "{result:?}");
    assert!(!recorded);
    assert_nothing_published(&f.store, repo.path());
}

#[test]
fn an_export_its_owner_cannot_execute_gets_no_environment() {
    let f = fixture();
    let repo = repo();
    let tools = [tool("node")];
    let (result, recorded) = setup(&f.store, repo.path(), &tools, |tool, root| {
        populate(tool, root)?;
        fs::set_permissions(root.join("bin/tool"), fs::Permissions::from_mode(0o655)).map_err(
            |source| crate::Error::Io {
                operation: "an_export_its_owner_cannot_execute_gets_no_environment",
                source,
            },
        )?;
        Ok(())
    });
    assert!(matches!(result, Err(Error::InvalidInventory)), "{result:?}");
    assert!(!recorded);
    assert_eq!(count(&f.store, "envs"), 0);
    assert_eq!(count(&f.store, "repos"), 0);
    assert!(!repo.path().join(".turbo").exists());
    let selection = Selection::new(tools.to_vec()).unwrap();
    assert!(matches!(
        f.store.check(&selection),
        Err(Error::NotInstalled(env)) if env.starts_with("environment ")
    ));
}

#[test]
fn an_installed_export_that_loses_owner_execute_fails_check_until_forced_setup() {
    let f = fixture();
    let repo = repo();
    let tools = vec![tool("node")];
    let ensured = ensure(&f.store, repo.path(), &tools, &Cell::new(0));
    let selection = Selection::new(tools).unwrap();
    let root = fs::canonicalize(repo.path()).unwrap();
    let bin = f
        .store
        .activate(&root, &ensured.env)
        .unwrap()
        .bin()
        .join("node");
    let file = fs::canonicalize(&bin).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o455)).unwrap();

    // Root may execute a file that grants any execute bit.
    if !rustix::process::geteuid().is_root() {
        assert!(
            Command::new(&bin).output().is_err(),
            "the export still runs"
        );
    }
    assert!(matches!(f.store.check(&selection), Err(Error::Damaged(tool)) if tool == "node 1.2.3"));
    assert!(f.store.activate(&root, &ensured.env).is_ok());

    let staged = Cell::new(0);
    f.store
        .begin_setup(repo.path(), Reuse::Verified)
        .unwrap()
        .ensure(
            &selection,
            |tool, root| {
                staged.set(staged.get() + 1);
                populate(tool, root)
            },
            |_| Ok(()),
        )
        .unwrap();
    assert_eq!(staged.get(), 1);
    f.store.check(&selection).unwrap();
    assert!(Command::new(&bin).output().unwrap().status.success());
}

#[test]
fn a_failed_same_key_replacement_leaves_the_previous_tree_runnable() {
    let f = fixture();
    let repo = repo();
    let tools = [tool("node")];
    let ensured = ensure(&f.store, repo.path(), &tools, &Cell::new(0));
    let selection = Selection::new(tools.to_vec()).unwrap();
    let tree = f.store.sealed_tree(&tools[0]).unwrap().unwrap();
    let resource = tree.join("resource");
    fs::set_permissions(&resource, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&resource, "changed").unwrap();
    assert!(matches!(f.store.check(&selection), Err(Error::Damaged(_))));

    let recorded = Cell::new(false);
    let result = f
        .store
        .begin_setup(repo.path(), Reuse::Verified)
        .unwrap()
        .ensure(
            &selection,
            |tool, root| {
                populate(tool, root)?;
                Err(Error::Io {
                    operation: "stage replacement",
                    source: std::io::Error::other("interrupted copy"),
                })
            },
            |_| {
                recorded.set(true);
                Ok(())
            },
        );
    assert!(
        matches!(
            result,
            Err(Error::Io {
                operation: "stage replacement",
                ..
            })
        ),
        "{result:?}"
    );
    assert!(!recorded.get());
    assert_eq!(count(&f.store, "tmp"), 0);
    assert_eq!(fs::read(resource).unwrap(), b"changed");
    let root = fs::canonicalize(repo.path()).unwrap();
    let activation = f.store.activate(&root, &ensured.env).unwrap();
    let output = Command::new(activation.stable_bin().join("node"))
        .env_remove("GOTOOLCHAIN")
        .env_remove("CARGO_HOME")
        .arg("previous")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"||previous\n");
}

const CRASH_STORE: &str = "TURBO_TOOL_INSTALL_TEST_CRASH_STORE";
const CRASH_REPO: &str = "TURBO_TOOL_INSTALL_TEST_CRASH_REPO";
const CRASH_CODE: i32 = 86;

/// The child process of
/// `a_setup_killed_before_publishing_leaves_only_staging`.
#[test]
#[ignore = "runs only as that test's child process"]
fn setup_exits_abruptly_while_staging() {
    let (Some(store), Some(repo)) = (std::env::var_os(CRASH_STORE), std::env::var_os(CRASH_REPO))
    else {
        return;
    };
    let store = UserStore::at(Path::new(&store), Path::new(&repo)).unwrap();
    let _ = setup(&store, Path::new(&repo), &[tool("node")], |tool, root| {
        populate(tool, root)?;
        std::process::exit(CRASH_CODE)
    });
    unreachable!("setup returned instead of exiting");
}

#[test]
fn a_setup_killed_before_publishing_leaves_only_staging() {
    let f = fixture();
    let repo = repo();
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "--ignored",
            "tests::publish::setup_exits_abruptly_while_staging",
        ])
        .env(CRASH_STORE, f.store.root())
        .env(CRASH_REPO, repo.path())
        .output()
        .unwrap()
        .status;
    assert_eq!(status.code(), Some(CRASH_CODE), "the child did not crash");
    assert_eq!(count(&f.store, "tmp"), 1);
    for kind in ["trees", "envs", "repos"] {
        assert_eq!(count(&f.store, kind), 0, "{kind} is not empty");
    }
    assert!(!repo.path().join(".turbo").exists());

    let tools = vec![tool("node")];
    let staged = Cell::new(0);
    let ensured = ensure(&f.store, repo.path(), &tools, &staged);
    assert_eq!(staged.get(), 1);
    assert_eq!(count(&f.store, "trees"), 1);
    assert_eq!(count(&f.store, "envs"), 1);
    assert_eq!(count(&f.store, "tmp"), 1);
    f.store.check(&Selection::new(tools).unwrap()).unwrap();

    let root = fs::canonicalize(repo.path()).unwrap();
    let bin = f
        .store
        .activate(&root, &ensured.env)
        .unwrap()
        .bin()
        .join("node");
    assert!(Command::new(bin).output().unwrap().status.success());
}

#[test]
fn stale_repair_owner_cannot_retire_a_tree_repaired_concurrently() {
    let f = fixture();
    let repo = repo();
    let node = tool("node");
    let tools = [node.clone()];
    let selection = Selection::new(tools.to_vec()).unwrap();
    let ensured = ensure(&f.store, repo.path(), &tools, &Cell::new(0));

    let tree_root = f.store.sealed_tree(&node).unwrap().unwrap();
    let target = tree_root.parent().unwrap().to_path_buf();
    let resource = tree_root.join("resource");
    fs::set_permissions(&resource, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&resource, "damaged").unwrap();
    assert!(matches!(f.store.check(&selection), Err(Error::Damaged(_))));

    let damaged_id = store::entry_identity(&target).unwrap();
    let stale_mode = store::PublishMode::at_start(&target);
    assert_eq!(stale_mode, store::PublishMode::ReplaceExisting(damaged_id));

    let repaired_staged = Cell::new(0);
    f.store
        .begin_setup(repo.path(), Reuse::Verified)
        .unwrap()
        .ensure(
            &selection,
            |tool, root| {
                repaired_staged.set(repaired_staged.get() + 1);
                populate(tool, root)
            },
            |_| Ok(()),
        )
        .unwrap();
    assert_eq!(repaired_staged.get(), 1);
    let current_id = store::entry_identity(&target).unwrap();
    assert_ne!(current_id, damaged_id);

    let staged = store::staging(&f.store.tmp(), "tree-").unwrap();
    let stale_root = staged.path().join("root");
    fs::create_dir(&stale_root).unwrap();
    fs::write(stale_root.join("resource"), "stale-owner").unwrap();
    let sealed =
        store::SealedEntry::prepare(staged, &serde_json::json!({ "stale": true })).unwrap();
    store::publish(sealed, &target, &f.store.tmp(), stale_mode, || {
        Ok(f.store.sealed_tree(&node)?.is_some())
    })
    .unwrap();

    assert_eq!(store::entry_identity(&target), Some(current_id));
    assert_eq!(fs::read(target.join("root/resource")).unwrap(), b"node");
    assert_eq!(count(&f.store, "tmp"), 0);
    f.store.check(&selection).unwrap();

    let root = fs::canonicalize(repo.path()).unwrap();
    let activation = f.store.activate(&root, &ensured.env).unwrap();
    assert!(
        Command::new(activation.bin().join("node"))
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[test]
fn concurrent_repair_is_serialized_between_identity_check_and_retirement() {
    use std::sync::mpsc;

    struct HookedPublishOps<'a, F, H> {
        inner: store::FsPublishOps<'a, F>,
        on_after_target_id: Option<H>,
    }

    impl<F, H> store::PublishOps for HookedPublishOps<'_, F, H>
    where
        F: Fn() -> Result<bool, Error>,
        H: FnOnce(),
    {
        type Sealed = store::SealedEntry;
        type LockGuard = crate::publish_lock::PublishLock;

        fn lock_publish(&mut self) -> Result<crate::publish_lock::PublishLock, Error> {
            self.inner.lock_publish()
        }

        fn target_id(&mut self) -> Option<store::EntryId> {
            let id = self.inner.target_id();
            if let Some(hook) = self.on_after_target_id.take() {
                hook();
            }
            id
        }

        fn retire_target(&mut self) -> Result<(), Error> {
            self.inner.retire_target()
        }

        fn rename_staged(
            &mut self,
            sealed: store::SealedEntry,
        ) -> Result<(), (store::SealedEntry, std::io::Error)> {
            self.inner.rename_staged(sealed)
        }

        fn discard_sealed(&mut self, sealed: store::SealedEntry) {
            self.inner.discard_sealed(sealed);
        }

        fn target_valid(&mut self) -> Result<bool, Error> {
            self.inner.target_valid()
        }

        fn sync_parent(&mut self) -> Result<(), Error> {
            self.inner.sync_parent()
        }
    }

    let f = fixture();
    let repo = repo();
    let node = tool("node");
    let tools = [node.clone()];
    let selection = Selection::new(tools.to_vec()).unwrap();
    ensure(&f.store, repo.path(), &tools, &Cell::new(0));

    let tree_root = f.store.sealed_tree(&node).unwrap().unwrap();
    let target = tree_root.parent().unwrap().to_path_buf();
    let valid_seal: serde_json::Value =
        serde_json::from_slice(&fs::read(target.join("seal.json")).unwrap()).unwrap();
    let resource = tree_root.join("resource");
    fs::set_permissions(&resource, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&resource, "damaged").unwrap();
    assert!(matches!(f.store.check(&selection), Err(Error::Damaged(_))));

    let damaged_id = store::entry_identity(&target).unwrap();
    let stale_mode = store::PublishMode::at_start(&target);
    assert_eq!(stale_mode, store::PublishMode::ReplaceExisting(damaged_id));

    let staged_a = store::staging(&f.store.tmp(), "tree-").unwrap();
    let root_a = staged_a.path().join("root");
    fs::create_dir(&root_a).unwrap();
    populate(&node, &root_a).unwrap();
    crate::make_read_only(&root_a).unwrap();
    let sealed_a = store::SealedEntry::prepare(staged_a, &valid_seal).unwrap();

    let staged_b = store::staging(&f.store.tmp(), "tree-").unwrap();
    let root_b = staged_b.path().join("root");
    fs::create_dir(&root_b).unwrap();
    populate(&node, &root_b).unwrap();
    fs::write(root_b.join("marker"), "owner-b").unwrap();
    crate::make_read_only(&root_b).unwrap();
    let sealed_b = store::SealedEntry::prepare(staged_b, &valid_seal).unwrap();

    let (checked_tx, checked_rx) = mpsc::channel();
    let (contended_tx, contended_rx) = mpsc::channel();

    let (decision_a, decision_b) = std::thread::scope(|scope| {
        let store_ref = &f.store;
        let target_ref = &target;
        let node_ref = &node;
        let thread_b = scope.spawn(move || {
            checked_rx.recv().unwrap();
            assert!(
                crate::publish_lock::PublishLock::try_acquire(&store_ref.tmp())
                    .unwrap()
                    .is_none(),
                "publish lock must block concurrent publishers between identity check and \
                 retirement"
            );
            contended_tx.send(()).unwrap();
            let tmp_b = store_ref.tmp();
            let mut ops_b = store::FsPublishOps::new(target_ref, &tmp_b, || {
                Ok(store_ref.sealed_tree(node_ref)?.is_some())
            });
            store::publish_with(sealed_b, stale_mode, &mut ops_b).unwrap()
        });

        let tmp = f.store.tmp();
        let mut ops = HookedPublishOps {
            inner: store::FsPublishOps::new(&target, &tmp, || {
                Ok(f.store.sealed_tree(&node)?.is_some())
            }),
            on_after_target_id: Some(|| {
                checked_tx.send(()).unwrap();
                contended_rx.recv().unwrap();
            }),
        };
        let decision_a = store::publish_with(sealed_a, stale_mode, &mut ops).unwrap();
        let decision_b = thread_b.join().unwrap();
        (decision_a, decision_b)
    });

    assert_eq!(decision_a, store::PublishDecision::Published);
    assert_eq!(decision_b, store::PublishDecision::AcceptedConcurrent);
    let winner_id = store::entry_identity(&target).unwrap();
    assert_ne!(winner_id, damaged_id);
    assert!(!target.join("root/marker").exists());
    assert_eq!(count(&f.store, "tmp"), 0);
    f.store.check(&selection).unwrap();
}

#[test]
fn atomic_visibility_and_idempotent_retry_over_unsealed_target() {
    let f = fixture();
    let repo = repo();
    let node = tool("node");
    let tools = [node.clone()];
    let selection = Selection::new(tools.to_vec()).unwrap();
    let _session = f.store.begin_setup(repo.path(), Reuse::Sealed).unwrap();

    let key = TreeSpecKey::of(&node);
    let target = f.store.root().join("trees").join(&key);

    let staged = store::staging(&f.store.tmp(), "tree-").unwrap();
    let staged_root = staged.path().join("root");
    fs::create_dir(&staged_root).unwrap();
    populate(&node, &staged_root).unwrap();
    assert!(f.store.sealed_tree(&node).unwrap().is_none());
    assert!(matches!(
        f.store.check(&selection),
        Err(Error::NotInstalled(_))
    ));
    assert_eq!(count(&f.store, "trees"), 0);
    assert_eq!(count(&f.store, "tmp"), 1);

    let preserve_mode = store::PublishMode::at_start(&target);
    assert_eq!(preserve_mode, store::PublishMode::PreserveExisting);

    fs::create_dir(&target).unwrap();
    fs::write(target.join("partial"), "incomplete").unwrap();
    let interloper_id = store::entry_identity(&target).unwrap();

    let sealed =
        store::SealedEntry::prepare(staged, &serde_json::json!({ "unmatched": true })).unwrap();
    let err = store::publish(sealed, &target, &f.store.tmp(), preserve_mode, || {
        Ok(f.store.sealed_tree(&node)?.is_some())
    });
    assert!(matches!(
        err,
        Err(Error::Io {
            operation: "publish",
            ..
        })
    ));
    assert_eq!(store::entry_identity(&target), Some(interloper_id));
    assert_eq!(count(&f.store, "tmp"), 0);

    let staged_count = Cell::new(0);
    ensure(&f.store, repo.path(), &tools, &staged_count);
    assert_eq!(staged_count.get(), 1);
    let converged_id = store::entry_identity(&target).unwrap();
    assert_ne!(converged_id, interloper_id);
    assert_eq!(count(&f.store, "tmp"), 0);
    f.store.check(&selection).unwrap();

    let repeat_sealed = ensure(&f.store, repo.path(), &tools, &staged_count);
    assert!(repeat_sealed.installed.is_empty());
    assert_eq!(staged_count.get(), 1);

    let repeat_verified = f
        .store
        .begin_setup(repo.path(), Reuse::Verified)
        .unwrap()
        .ensure(
            &selection,
            |tool, root| {
                staged_count.set(staged_count.get() + 1);
                populate(tool, root)
            },
            |_| Ok(()),
        )
        .unwrap();
    assert!(repeat_verified.installed.is_empty());
    assert_eq!(staged_count.get(), 1);
    assert_eq!(store::entry_identity(&target), Some(converged_id));
}

#[test]
fn publish_lock_adds_one_file_and_leaves_tmp_clean() {
    let f = fixture();
    let repo = repo();
    ensure(&f.store, repo.path(), &[tool("node")], &Cell::new(0));

    let mut entries: Vec<_> = fs::read_dir(f.store.root())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        [".publish-lock", "cargo", "envs", "repos", "tmp", "trees"]
    );
    assert_eq!(count(&f.store, "tmp"), 0);
}
