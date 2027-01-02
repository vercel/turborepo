use std::collections::BTreeSet;

use aqua_registry::{AquaPackage as RefPackage, RegistryYaml as RefRegistryYaml};

use crate::{
    Registry,
    aqua::{self, AquaPackage as OurPackage, RegistryYaml as OurRegistryYaml},
};

const FIXTURE: &str = include_str!("../../tests/fixtures/differential.yaml");
const EXPRESSIONS: &str = include_str!("../../tests/fixtures/expressions.txt");

const VERSIONS: &[&str] = &[
    "",
    "0.0.0",
    "0.5.0",
    "0.9.0",
    "1.2.3",
    "1.5.0",
    "1.6.0",
    "2.1.0",
    "3.0.0-beta.1",
    "v1.2.3",
    "cli-1.2.3",
    "cli-v0.5.0",
    "preview-0.9.0",
    "1.6.0a+2014+m872b87e73dfb-1",
    "1:2.a.4.5.6.7-r1",
    "1.2.3r1",
    "12.0.0-3ubuntu1~20.04.5",
    "!!!",
];

const EXPRESSION_VERSIONS: &[&str] = &[
    "",
    "0.0.0",
    "0.1.0",
    "0.1.45",
    "1.2.3",
    "1.2.3-beta.2",
    "1.0.0-rc.1",
    "2.0.0",
    "3.00",
    "22.00",
    "2024-03-28",
    "v0.3.33",
    "v1.2.3",
    "cli-0.5.0",
    "release-cli-0.6.0",
    "release-taplo-cli-0.8.0",
    "latest-commit",
    "preview-0.9.0",
    "1.6.0a+2014+m872b87e73dfb-1",
    "20.0026.1_0-2+0.93",
    "1:2.a.4.5.6.7-r1",
    "1.2.3.4_123_abc+101a",
    "0:1.6a.0+2014+m872b87e73dfb-1",
    "12.0.0-3ubuntu1~20.04.5",
    "1.2.3r1",
    "000.007-1",
    "1.2.3-1",
    "1.003.04",
    "v1.2.3+build.5",
];

const PLATFORMS: &[(&str, &str, Option<&str>)] = &[
    ("darwin", "amd64", None),
    ("darwin", "arm64", None),
    ("linux", "amd64", Some("gnu")),
    ("linux", "arm64", Some("gnu")),
    ("linux", "amd64", Some("musl")),
    ("linux", "arm64", Some("musl")),
    ("windows", "amd64", None),
    ("windows", "arm64", None),
];

macro_rules! assert_same_result {
    ($context:expr, $ours:expr, $reference:expr) => {{
        let ours = $ours;
        let reference = $reference;
        match (ours, reference) {
            (Ok(ours), Ok(reference)) => assert_eq!(ours, reference, "{}", $context),
            (Err(ours), Err(reference)) => {
                assert_eq!(ours, reference.to_string(), "{}", $context)
            }
            (ours, reference) => {
                panic!("{}: ours={ours:?}, reference={reference:?}", $context)
            }
        }
    }};
}

fn assert_fields(ours: &OurPackage, reference: &RefPackage, context: &str) {
    assert_eq!(
        ours.r#type.is_some(),
        reference.r#type.is_some(),
        "{context}: package type presence"
    );
    assert_eq!(
        ours.package_type().to_string(),
        reference.package_type().to_string(),
        "{context}: package type"
    );
    assert_eq!(
        ours.repo_owner, reference.repo_owner,
        "{context}: repo_owner"
    );
    assert_eq!(ours.repo_name, reference.repo_name, "{context}: repo_name");
    assert_eq!(ours.name, reference.name, "{context}: name");
    assert_eq!(ours.asset, reference.asset, "{context}: asset");
    assert_eq!(ours.url, reference.url, "{context}: url");
    assert_eq!(ours.format, reference.format, "{context}: format");
    assert_eq!(ours.rosetta2, reference.rosetta2, "{context}: rosetta2");
    assert_eq!(
        ours.windows_arm_emulation, reference.windows_arm_emulation,
        "{context}: windows_arm_emulation"
    );
    assert_eq!(
        ours.complete_windows_ext, reference.complete_windows_ext,
        "{context}: complete_windows_ext"
    );
    assert_eq!(
        ours.windows_ext, reference.windows_ext,
        "{context}: windows_ext"
    );
    assert_eq!(
        ours.append_ext, reference.append_ext,
        "{context}: append_ext"
    );
    assert_eq!(
        ours.supported_envs, reference.supported_envs,
        "{context}: supported_envs"
    );
    assert_eq!(
        ours.replacements, reference.replacements,
        "{context}: replacements"
    );
    assert_eq!(
        ours.version_prefix, reference.version_prefix,
        "{context}: version_prefix"
    );
    assert_eq!(ours.no_asset, reference.no_asset, "{context}: no_asset");
    assert_eq!(ours.private, reference.private, "{context}: private");
    assert_eq!(
        ours.error_message, reference.error_message,
        "{context}: error_message"
    );
    assert_eq!(ours.path, reference.path, "{context}: path");

    let ours_files: Vec<_> = ours
        .files
        .iter()
        .map(|file| (file.name.clone(), file.src.clone()))
        .collect();
    let reference_files: Vec<_> = reference
        .files
        .iter()
        .map(|file| (file.name.clone(), file.src.clone()))
        .collect();
    assert_eq!(ours_files, reference_files, "{context}: files");

    let ours_vars: Vec<_> = ours
        .vars
        .iter()
        .map(|var| (var.name.clone(), var.default.clone(), var.required))
        .collect();
    let reference_vars: Vec<_> = reference
        .vars
        .iter()
        .map(|var| (var.name.clone(), var.default.clone(), var.required))
        .collect();
    assert_eq!(ours_vars, reference_vars, "{context}: vars");

    assert_eq!(
        ours.version_overrides.len(),
        reference.version_overrides.len(),
        "{context}: version override count"
    );
    for (index, (ours, reference)) in ours
        .version_overrides
        .iter()
        .zip(&reference.version_overrides)
        .enumerate()
    {
        assert_fields(
            ours,
            reference,
            &format!("{context}: version_overrides[{index}]"),
        );
    }
}

fn assert_behavior(
    ours: &OurPackage,
    reference: &RefPackage,
    version: &str,
    os: &str,
    arch: &str,
    context: &str,
) {
    assert_eq!(
        ours.windows_ext(),
        reference.windows_ext(),
        "{context}: windows_ext()"
    );
    assert_same_result!(
        format!("{context}: format()"),
        ours.format(version, os, arch).map(str::to_owned),
        reference.format(version, os, arch).map(str::to_owned)
    );
    assert_same_result!(
        format!("{context}: asset()"),
        ours.asset(version, os, arch),
        reference.asset(version, os, arch)
    );
    assert_same_result!(
        format!("{context}: url()"),
        ours.url(version, os, arch),
        reference.url(version, os, arch)
    );
    for src in ["bin/tool", "tool", "tool.exe"] {
        assert_eq!(
            ours.complete_windows_ext_to_file_src(src, version, os),
            reference.complete_windows_ext_to_file_src(src, version, os),
            "{context}: complete_windows_ext_to_file_src({src:?})"
        );
    }
    assert_eq!(
        ours.files.len(),
        reference.files.len(),
        "{context}: file count"
    );
    for (index, (ours_file, reference_file)) in ours.files.iter().zip(&reference.files).enumerate()
    {
        assert_same_result!(
            format!("{context}: file[{index}] src()"),
            ours_file.src(ours, version, os, arch),
            reference_file.src(reference, version, os, arch)
        );
    }
}

fn canonical_id(package: &OurPackage) -> Option<String> {
    let repository = (!package.repo_owner.is_empty() && !package.repo_name.is_empty())
        .then(|| format!("{}/{}", package.repo_owner, package.repo_name));
    package
        .name
        .clone()
        .or(repository)
        .or_else(|| package.path.clone())
}

fn collect_constraints(package: &OurPackage, constraints: &mut BTreeSet<String>) {
    if !package.version_constraint.is_empty() {
        constraints.insert(package.version_constraint.clone());
    }
    for version_override in &package.version_overrides {
        collect_constraints(version_override, constraints);
    }
}

#[test]
fn fixture_recipes_match_the_reference_reader() {
    let ours = OurRegistryYaml::from_yaml(FIXTURE).unwrap();
    let reference = RefRegistryYaml::from_yaml(FIXTURE).unwrap();
    assert_eq!(ours.packages.len(), reference.packages.len());
    for (index, (ours, row)) in ours.packages.iter().zip(&reference.packages).enumerate() {
        let context = format!("fixture package {index} ({:?})", ours.name);
        assert_fields(ours, &row.package, &context);
        assert_eq!(ours.aliases, row.aliases, "{context}: aliases");
        for &version in VERSIONS {
            for &(os, arch, libc) in PLATFORMS {
                let ours = ours.clone().with_version_libc(&[version], os, arch, libc);
                let reference = row
                    .package
                    .clone()
                    .with_version_libc(&[version], os, arch, libc);
                let context = format!("{context}: {version} on {os}/{arch}/{libc:?}");
                assert_fields(&ours, &reference, &context);
                assert_behavior(&ours, &reference, version, os, arch, &context);
            }
        }
    }
}

#[test]
fn fixture_lookups_match_the_reference_reader() {
    let ours = OurRegistryYaml::from_yaml(FIXTURE).unwrap();
    let reference = aqua_registry::ParsedRegistry::parse_yaml(FIXTURE).unwrap();
    let registry = Registry::declared("fixture", "tests/fixtures/differential.yaml", |_| {
        Ok(FIXTURE.as_bytes().to_vec())
    });
    let recipes = registry.recipes().unwrap();
    let mut ids = BTreeSet::new();
    for package in &ours.packages {
        if let Some(id) = canonical_id(package) {
            ids.insert(id);
        }
        ids.extend(package.aliases.iter().cloned());
    }
    ids.insert("example/missing".into());
    for id in ids {
        let found = recipes.recipe(&id);
        let expected = reference.package(&id).ok();
        match (found, expected) {
            (Some((canonical, found)), Some(expected)) => {
                assert_eq!(
                    found.name.as_deref(),
                    expected.name.as_deref(),
                    "lookup {id}: name"
                );
                assert_eq!(
                    canonical,
                    canonical_id(found).unwrap(),
                    "lookup {id}: canonical"
                );
                assert_fields(found, &expected, &format!("lookup {id}"));
            }
            (None, None) => {}
            (found, expected) => panic!("lookup {id}: ours={found:?}, reference={expected:?}"),
        }
    }
}

fn constraint_shape(constraint: &str) -> String {
    let mut out = String::with_capacity(constraint.len());
    let mut in_quotes = false;
    let mut escaped = false;
    let mut in_digits = false;
    for ch in constraint.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
            continue;
        }
        if in_quotes && ch == '\\' {
            out.push(ch);
            escaped = true;
            in_digits = false;
            continue;
        }
        if ch == '"' {
            in_quotes = !in_quotes;
            in_digits = false;
            out.push(ch);
            continue;
        }
        if in_quotes && ch.is_ascii_digit() {
            if !in_digits {
                out.push('N');
                in_digits = true;
            }
            continue;
        }
        in_digits = false;
        out.push(ch);
    }
    out
}

fn reference_packages_for_constraints(constraints: &[String]) -> RefRegistryYaml {
    let mut yaml = String::from("packages:\n");
    for (index, constraint) in constraints.iter().enumerate() {
        let quoted = serde_json::to_string(constraint).unwrap();
        yaml.push_str(&format!(
            "  - name: expression-{index}\n    type: http\n    url: https://e.test/tool\n    \
             format: raw\n    version_constraint: {quoted}\n"
        ));
    }
    let reference = RefRegistryYaml::from_yaml(&yaml).unwrap();
    assert_eq!(reference.packages.len(), constraints.len());
    reference
}

#[test]
fn bundled_recipes_match_the_reference_reader() {
    let ours = super::bundled_our_yaml();
    let reference = super::bundled_reference();
    assert_eq!(ours.packages.len(), reference.packages.len());
    let platforms = [("linux", "amd64", Some("musl")), ("windows", "amd64", None)];
    for (index, (ours, row)) in ours.packages.iter().zip(&reference.packages).enumerate() {
        let context = format!("bundled package {index}");
        assert_fields(ours, &row.package, &context);
        assert_eq!(ours.aliases, row.aliases, "{context}: aliases");
        for &(os, arch, libc) in &platforms {
            let ours = ours.clone().with_version_libc(&["1.2.3"], os, arch, libc);
            let reference = row
                .package
                .clone()
                .with_version_libc(&["1.2.3"], os, arch, libc);
            let context = format!("{context}: 1.2.3 on {os}/{arch}/{libc:?}");
            assert_fields(&ours, &reference, &context);
            assert_behavior(&ours, &reference, "1.2.3", os, arch, &context);
        }
    }
}

#[test]
fn expressions_match_the_reference_evaluator() {
    // Evaluate every hand-written and fixture expression, plus one
    // representative of every unique digit-normalized constraint shape from the
    // bundled catalog, across the full version matrix. Also probe every
    // distinct bundled constraint string at least once so no bundled entry is
    // skipped in default runs.
    let mut full_matrix: BTreeSet<String> = EXPRESSIONS
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect();
    let fixture = OurRegistryYaml::from_yaml(FIXTURE).unwrap();
    for package in &fixture.packages {
        collect_constraints(package, &mut full_matrix);
    }

    let mut bundled = BTreeSet::new();
    for package in &super::bundled_our_yaml().packages {
        collect_constraints(package, &mut bundled);
    }
    let mut seen_shapes = BTreeSet::new();
    let mut probe_only = Vec::new();
    for constraint in bundled {
        let shape = constraint_shape(&constraint);
        if seen_shapes.insert(shape) {
            full_matrix.insert(constraint);
        } else if !full_matrix.contains(&constraint) {
            probe_only.push(constraint);
        }
    }

    let full_matrix: Vec<_> = full_matrix.into_iter().collect();
    let reference = reference_packages_for_constraints(&full_matrix);
    for (constraint, row) in full_matrix.iter().zip(&reference.packages) {
        for &version in EXPRESSION_VERSIONS {
            let expected = row.package.version_constraint_ok(&[version]);
            let found = aqua::version_constraint_ok(constraint, version);
            assert_eq!(
                found, expected,
                "expression {constraint:?} on version {version:?}"
            );
        }
    }

    let probe_reference = reference_packages_for_constraints(&probe_only);
    for (constraint, row) in probe_only.iter().zip(&probe_reference.packages) {
        let expected = row.package.version_constraint_ok(&["v1.2.3"]);
        let found = aqua::version_constraint_ok(constraint, "v1.2.3");
        assert_eq!(
            found, expected,
            "bundled expression {constraint:?} on probe version \"v1.2.3\""
        );
    }
}

#[test]
#[ignore = "extended exhaustive bundled expression matrix"]
fn bundled_expressions_exhaustive_match_the_reference_evaluator() {
    let mut constraints = BTreeSet::new();
    for package in &super::bundled_our_yaml().packages {
        collect_constraints(package, &mut constraints);
    }
    let constraints: Vec<_> = constraints.into_iter().collect();
    let reference = reference_packages_for_constraints(&constraints);
    for (constraint, row) in constraints.iter().zip(&reference.packages) {
        for &version in EXPRESSION_VERSIONS {
            let expected = row.package.version_constraint_ok(&[version]);
            let found = aqua::version_constraint_ok(constraint, version);
            assert_eq!(
                found, expected,
                "expression {constraint:?} on version {version:?}"
            );
        }
    }
}

#[test]
fn malformed_documents_are_rejected_by_both_readers() {
    for yaml in [
        "packages: [\n",
        "packages: 7\n",
        "packages:\n  - name: tool\n    type: unknown\n",
        "packages:\n  - name: tool\n    url: [\n",
        "packages:\n  - name: tool\n    url: https://e.test/a\n    url: https://e.test/b\n",
        "packages: []\npackages: []\n",
        "packages:\n  - name: tool\n    url: https://e.test/a\n    format: raw\n    \
         replacements:\n      amd64: x\n      amd64: y\n",
    ] {
        let registry = Registry::declared("acme", "tools/registry.yaml", |_| {
            Ok(yaml.as_bytes().to_vec())
        });
        assert!(
            registry.recipes().is_err(),
            "compact reader accepted {yaml:?}"
        );
        assert!(
            RefRegistryYaml::from_yaml(yaml).is_err(),
            "reference reader accepted {yaml:?}"
        );
    }
}
