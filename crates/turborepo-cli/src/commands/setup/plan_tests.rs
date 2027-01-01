use super::{checks::snapshot, *};

const PLAN: &[&str] = &["--plan", "--tools-only"];

impl Fixture {
    fn plan_report(&self, force: bool) -> Result<String, Error> {
        let discovery = discovery(&self.args(PLAN), self.git.clone())?;
        let sources = self.sources()?;
        plan::inspect(&discovery, sources, force, self.owned.home(), || {
            Ok(self
                .owned
                .policy_at(&self.owned.root().join("apps/web/src"))?)
        })
        .map(|report| trees(&report))
    }
}

#[test]
fn node_only_plan_ignores_disabled_ecosystems_without_probing_or_creating_storage() {
    let mut f = Fixture::new();
    f.lock["tools"].as_object_mut().unwrap().remove("pnpm");
    f.declare(json!({}));
    for name in ["Cargo.toml", "pyproject.toml", "go.mod"] {
        fs::write(f.owned.root().join(name), "not enabled; must not probe").unwrap();
    }
    let u = Upstream::new(&f, false, None);
    let before = snapshot(f.owned.root().parent().unwrap());
    assert_eq!(f.run(&u, PLAN).unwrap(), 0);
    assert_eq!(f.plan_report(false).unwrap(), format!(
        "Using versions in turbo.lock:\n\nToolchains\n\
         \x20 node 24.0.0: install (missing installation)\n    Declaration: .nvmrc (24.0.0)\n    Source: https://nodejs.org{}\n    SHA-256: {:x}",
        f.node_path, Sha256::digest(&f.node),
    ));
    assert_eq!(snapshot(f.owned.root().parent().unwrap()), before);
    assert_eq!(u.hits(), 0);
    assert!(!f.owned.root().join(".turbo").exists());
}

const PROPOSE: &[&str] = &["--plan", "--tools-only", "--no-frozen"];
const SETUP: &[&str] = &["--tools-only", "--no-frozen"];

fn loopback(f: &Fixture, u: &LoopbackServer) -> provision::Transports {
    use turborepo_setup::{
        node_provision::NodeTransport, pnpm_provision::PnpmTransport,
        registry_resolution::RegistryTransport,
    };
    provision::Transports {
        tool_store: Some(f.owned.home().to_owned()),
        node: NodeTransport::loopback_http_for_tests(u.origin()).unwrap(),
        pnpm: PnpmTransport::loopback_http_for_tests(u.origin()).unwrap(),
        registry: RegistryTransport::loopback_http_for_tests(u.origin()).unwrap(),
        uv: turborepo_setup::uv_resolution::UvTransport::loopback_http_for_tests(u.origin())
            .unwrap(),
        rustup: turborepo_setup::rustup_provision::RustupTransport::loopback_http_for_tests(
            u.origin(),
        )
        .unwrap(),
        bun: turborepo_setup::bun_provision::BunTransport::loopback_http_for_tests(u.origin())
            .unwrap(),
        python: turborepo_setup::python_resolution::PythonTransport::loopback_http_for_tests(
            u.origin(),
        )
        .unwrap(),
        catalog: None,
        artifact: None,
        go: turborepo_setup::go_resolution::GoTransport::loopback_http_for_tests(u.origin())
            .unwrap(),
    }
}

impl Fixture {
    /// The real parser, request normalization and plan dispatch, captured.
    fn proposed(&self, upstream: &LoopbackServer, flags: &[&str]) -> Result<String, Error> {
        self.proposed_in(upstream, flags, Default::default())
    }

    /// Captures sources like setup does when `ecosystems` are enabled.
    fn proposed_in(
        &self,
        upstream: &LoopbackServer,
        flags: &[&str],
        ecosystems: turborepo_setup::lock::Ecosystems,
    ) -> Result<String, Error> {
        let mut report = None;
        crate::cli::dispatch_setup(&self.args(flags), |args, setup_args| {
            let request = setup_request(setup_args, turborepo_ci::is_ci())?;
            let ValidatedRequest::Plan(plan_request) = validate_request(&request)? else {
                panic!("expected plan request for {flags:?}");
            };
            let discovery = discovery(args, self.git.clone())?;
            let sources =
                turborepo_setup::lock::Snapshot::capture_with(self.owned.root(), ecosystems)?;
            let transports = Some(loopback(self, upstream));
            let session = turborepo_setup::SetupSession::new();
            report = Some(plan::report(
                &discovery,
                sources,
                plan_request,
                &dependencies::Dependencies::tools_only(),
                transports,
                &catalog::Resolver,
                || {
                    Ok(self
                        .owned
                        .policy_at(&self.owned.root().join("apps/web/src"))?)
                },
                &|_| {},
                &session,
            )?);
            Ok(0)
        })
        .unwrap()?;
        Ok(trees(&report.unwrap()))
    }

    /// Byte-for-byte unchanged files around the repository and no execution.
    fn readonly<T>(&self, plan: impl FnOnce() -> T) -> T {
        let before = snapshot(self.owned.root().parent().unwrap());
        let result = plan();
        assert_eq!(snapshot(self.owned.root().parent().unwrap()), before);
        self.no_execution();
        result
    }

    /// Tool lines of the locked report for what setup actually wrote.
    fn locked_tools(&self) -> String {
        let report = self.plan_report(false).unwrap();
        let lines: Vec<_> = report.lines().collect();
        lines[1..].join("\n")
    }
}

fn not_reused(tools: &str, tool: Option<&str>, action: &str) -> String {
    let mut lines = Vec::new();
    let mut dropping = false;
    for line in tools.lines() {
        if dropping && line.trim_start().starts_with("Installed: ") {
            continue;
        }
        dropping = false;
        match line.strip_suffix(": reuse") {
            Some(name) if tool.is_none_or(|tool| tool == name.trim_start()) => {
                lines.push(format!("{name}: {action}"));
                dropping = true;
            }
            _ => lines.push(line.to_owned()),
        }
    }
    lines.join("\n")
}

#[test]
fn proposed_creation_drift_and_refresh_match_what_setup_then_writes() {
    let f = super::first_lock::fresh();
    fs::write(f.owned.root().join(".nvmrc"), "24.x").unwrap();
    let u = LoopbackServer::new(super::first_lock::routes(&f, "24.0.0", "10.0.0"), |_| {}).unwrap();
    let created = f.readonly(|| f.proposed(&u, PROPOSE).unwrap());
    assert_eq!(u.hits(), 4);
    assert_eq!(f.readonly(|| f.run(&u, PROPOSE).unwrap()), 0);
    assert!(!f.owned.root().join(".turbo").exists());
    assert_eq!(f.run(&u, SETUP).unwrap(), 0);
    let missing = "install (missing installation)";
    let tools = not_reused(&f.locked_tools(), None, missing);
    assert_eq!(
        created,
        format!(
            "No turbo.lock yet. Setup would create one with these \
             versions:\n{tools}\n\nturbo.lock changes\n  node: locked 24.0.0\n  pnpm: locked \
             10.0.0",
        )
    );

    fs::write(
        f.owned.root().join("package.json"),
        r#"{"packageManager":"pnpm@10.1.0"}"#,
    )
    .unwrap();
    let update = LoopbackServer::new(super::first_lock::routes(&f, "25.0.0", "10.1.0"), |p| {
        assert!(!p.starts_with("/dist/"))
    })
    .unwrap();
    let drifted = f.readonly(|| f.proposed(&update, PROPOSE).unwrap());
    assert_eq!(update.hits(), 2);
    assert_eq!(f.run(&update, SETUP).unwrap(), 0);
    let stale = "install (not in current installation)";
    let tools = not_reused(&f.locked_tools(), Some("pnpm 10.1.0"), stale);
    assert_eq!(
        drifted,
        format!(
            "Setup would update turbo.lock to these versions:\n{tools}\n\nturbo.lock changes\n  \
             pnpm: 10.0.0 -> 10.1.0",
        )
    );

    let newer =
        LoopbackServer::new(super::first_lock::routes(&f, "24.1.0", "10.1.0"), |_| {}).unwrap();
    let mut refresh = PROPOSE.to_vec();
    refresh.push("--update-lock");
    let refreshed = f.readonly(|| f.proposed(&newer, &refresh).unwrap());
    assert_eq!(newer.hits(), 4);
    let mut write = SETUP.to_vec();
    write.push("--update-lock");
    assert_eq!(f.run(&newer, &write).unwrap(), 0);
    let tools = not_reused(&f.locked_tools(), Some("node 24.1.0"), stale);
    assert_eq!(
        refreshed,
        format!(
            "Setup would update turbo.lock to these versions:\n{tools}\n\nturbo.lock changes\n  \
             node: 24.0.0 -> 24.1.0",
        )
    );
    let unchanged = f.readonly(|| f.proposed(&newer, &refresh).unwrap());
    assert_eq!(
        unchanged,
        format!("turbo.lock is already up to date:\n{}", f.locked_tools())
    );
}

#[test]
fn proposed_first_lock_resolves_rust_alongside_node_and_pnpm() {
    use super::rustup::{FLAGS, TOOLCHAIN, rust_routes, triple};
    let f = super::first_lock::fresh();
    let root = f.owned.root();
    fs::write(root.join("turbo.json"), FLAGS).unwrap();
    fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
    fs::write(root.join("rust-toolchain.toml"), TOOLCHAIN).unwrap();
    let installer = format!("/rustup/archive/1.29.1/{}/rustup-init", triple());
    let mut routes = super::first_lock::routes(&f, "24.0.0", "10.0.0");
    routes.extend(rust_routes("never run\n", &installer, "1.99.0"));
    let u = LoopbackServer::new(routes, |_| {}).unwrap();
    assert_eq!(f.readonly(|| f.run(&u, PROPOSE).unwrap()), 0);
    let rust = turborepo_setup::lock::Ecosystems {
        rust: true,
        ..Default::default()
    };
    let report = f.readonly(|| f.proposed_in(&u, PROPOSE, rust).unwrap());
    assert!(
        report.starts_with("No turbo.lock yet. Setup would create one with these versions:\n"),
        "{report}"
    );
    for tool in ["node 24.0.0", "pnpm 10.0.0", "rust 1.99.0", "rustup 1.29.1"] {
        assert!(
            report.contains(&format!("\n  {tool}: install (missing installation)\n")),
            "{tool}: {report}"
        );
    }
    let lines: Vec<_> = report.lines().collect();
    for change in ["rust: locked 1.99.0", "rustup: locked 1.29.1"] {
        assert!(
            lines.contains(&format!("  {change}").as_str()),
            "{change}: {report}"
        );
    }
    assert!(!root.join(".turbo").exists());
}
