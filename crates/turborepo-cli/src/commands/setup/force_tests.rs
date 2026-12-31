use super::*;

const FORCE: &[&str] = &["--force", "--tools-only", "--no-frozen"];

fn assert_locked_traffic(f: &Fixture, u: &Upstream, rounds: usize) {
    let requests = u.requests();
    for path in [
        f.node_path.as_str(),
        "/pnpm/10.0.0",
        "/pnpm/-/pnpm-10.0.0.tgz",
    ] {
        assert_eq!(
            requests.iter().filter(|p| p.as_str() == path).count(),
            rounds
        );
    }
    assert_eq!(requests.len(), 3 * rounds);
}

#[test]
fn force_modes_parse_but_unimplemented_combinations_never_mutate() {
    for flags in [
        vec!["--force", "--offline"],
        vec!["--force", "--tools-only", "--offline"],
        vec!["--force", "--tools-only", "--plan", "--no-lock"],
        vec!["--force", "--tools-only", "--no-lock"],
        vec!["--force", "--tools-only", "--no-frozen", "--update-lock"],
    ] {
        let f = Fixture::new();
        let u = Upstream::new(&f, false, None);
        let result = f.run(&u, &flags);
        if flags.contains(&"--offline") && !flags.contains(&"--tools-only") {
            assert!(matches!(result, Err(Error::Dependencies(_))));
        } else if flags.contains(&"--offline") {
            assert!(matches!(result, Err(Error::OfflineMissing(_))));
        } else {
            assert!(matches!(result, Err(Error::NotImplemented)));
        }
        assert_eq!(u.hits(), 0);
        assert!(!f.owned.root().join(".turbo").exists());
    }
    for flags in [
        vec!["--force", "--check"],
        vec!["--force", "--frozen", "--no-frozen"],
        vec!["--force", "--frozen", "--update-lock"],
        vec!["--force", "--frozen", "--no-lock"],
    ] {
        let words = ["turbo", "setup"].into_iter().chain(flags);
        assert!(Args::parse_args(words.map(std::ffi::OsString::from).collect()).is_err());
    }
}

#[test]
fn force_node_only_uses_locked_bytes_without_selection_traffic() {
    let mut f = Fixture::new();
    f.lock["tools"].as_object_mut().unwrap().remove("pnpm");
    f.declare(json!({}));
    let lock = fs::read(f.owned.root().join("turbo.lock")).unwrap();
    let u = Upstream::new(&f, false, None);
    f.run(&u, FORCE).unwrap();
    let before = f.manifest().unwrap();
    f.run(&u, FORCE).unwrap();
    assert_eq!(f.manifest().unwrap(), before);
    assert_eq!(u.requests(), [f.node_path.clone()]);
    assert_eq!(fs::read(f.owned.root().join("turbo.lock")).unwrap(), lock);
    assert_eq!(
        Installed::open(&f.owned)
            .current()
            .unwrap()
            .unwrap()
            .tools
            .len(),
        1
    );
    f.no_execution();
}

#[test]
fn force_keeps_authored_sha512_verification_and_binding() {
    let mut f = Fixture::new();
    let pin = format!("pnpm@10.0.0+sha512.{:x}", sha2::Sha512::digest(&f.pnpm));
    f.declare(json!({"packageManager":pin}));
    let u = Upstream::new(&f, false, None);
    f.run(&u, FROZEN).unwrap();
    f.run(&u, FORCE).unwrap();
    assert_locked_traffic(&f, &u, 1);
    let before = f.manifest().unwrap();
    let selected = Installed::open(&f.owned).current().unwrap().unwrap();
    let pin = format!("pnpm@10.0.0+sha512.{}", "0".repeat(128));
    f.declare(json!({"packageManager":pin}));
    assert!(f.run(&u, FORCE).is_err());
    assert_eq!(u.hits(), 4);
    assert_eq!(f.manifest().unwrap(), before);
    assert_eq!(
        Installed::open(&f.owned).current().unwrap().unwrap().tools,
        selected.tools
    );
    f.no_execution();
}

#[test]
fn local_write_normalization_never_authorizes_force_resolution_or_lock_writes() {
    for ci in [false, true] {
        for flags in [
            vec!["--force", "--tools-only"],
            vec!["--force", "--tools-only", "--no-frozen"],
        ] {
            let args = Args::parse_args(
                ["turbo", "setup"]
                    .into_iter()
                    .chain(flags)
                    .map(std::ffi::OsString::from)
                    .collect(),
            )
            .unwrap();
            let Some(crate::cli::Command::Setup { setup_args }) = args.command else {
                panic!()
            };
            let request = setup_request(&setup_args, ci).unwrap();
            assert!(validate_request(&request).is_ok());
            assert!(request.force && !request.update_lock);
            assert_eq!(
                request.lock,
                if ci && !setup_args.no_frozen {
                    LockMode::Frozen
                } else {
                    LockMode::Write
                }
            );
        }
    }
}
