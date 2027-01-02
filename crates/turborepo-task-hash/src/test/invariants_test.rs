use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use proptest::{
    prelude::*,
    test_runner::{FileFailurePersistence, TestRunner, contextualize_config},
};
use turborepo_repository::{
    package_manager::JsPackageManager, repo_files::RepoFiles, test_support::StaticPackageDiscovery,
};
use turborepo_scm::FileHashMode;
use turborepo_task_graph::{Building, TaskGraph};
use turborepo_telemetry::events::generic::GenericEventBuilder;
use turborepo_types::TaskOutputs;

use super::*;

const DEFAULT_IN_MEMORY_CASES: u32 = 48;
const DEFAULT_FS_CASES: u32 = 24;
const EXTENDED_IN_MEMORY_CASES: u32 = 512;
const EXTENDED_FS_CASES: u32 = 128;

const DEFAULT_GLOBAL_ENV_VARS: &[&str] = &["VERCEL_ANALYTICS_ID", "VERCEL_TARGET_ENV"];

const ENV_KEYS: &[&str] = &[
    "APP_TOKEN",
    "APP_URL",
    "API_KEY",
    "API_HOST",
    "BUILD_TAG",
    "BUILD_FLAG",
    "NEXT_PUBLIC_SITE",
    "NEXT_PUBLIC_API",
    "PASS_ONLY_A",
    "PASS_ONLY_B",
    "UNRELATED_X",
    "UNRELATED_Y",
    "VERCEL_TARGET_ENV",
];

const ENV_PATTERNS: &[&str] = &[
    "APP_*",
    "API_*",
    "BUILD_TAG",
    "BUILD_FLAG",
    "NEXT_PUBLIC_SITE",
    "!APP_URL",
    "!API_HOST",
    "!BUILD_FLAG",
    "!NEXT_PUBLIC_*",
    "!VERCEL_TARGET_ENV",
];

const PASS_THROUGH_PATTERNS: &[&str] = &["PASS_ONLY_A", "PASS_ONLY_*", "APP_URL", "!PASS_ONLY_B"];

const GLOBAL_FILE_KEYS: &[&str] = &[
    "turbo.json",
    "package.json",
    "config/a.json",
    "config/b.json",
    "scripts/check.mjs",
    "nested/deep/file.txt",
];

const ENGINE_KEYS: &[&str] = &["node", "npm", "pnpm", "yarn", "bun"];

const ARG_TOKENS: &[&str] = &[
    "--watch",
    "--filter=web",
    "--concurrency=4",
    "--dry=json",
    "target/a",
    "target/b",
    "-v",
    "extra",
];

const UPSTREAM_TASKS: &[(&str, &str)] = &[
    ("lib-a", "build"),
    ("lib-b", "build"),
    ("other", "build"),
    ("app", "codegen"),
];

const OUTPUT_INCLUSIONS: &[&str] = &["dist/**", "build/**", ".next/**", "out/index.js"];
const OUTPUT_EXCLUSIONS: &[&str] = &["dist/cache/**", ".next/cache/**", "**/*.map"];

const APP_FILES: &[&str] = &[
    "package.json",
    "src/index.ts",
    "src/util.ts",
    "src/nested/deep.ts",
    "src/data.json",
    "docs/readme.md",
    "tests/app.test.ts",
    "dist/bundle.js",
];

const APP_INCLUSION_GLOBS: &[&str] = &[
    "src/**",
    "src/*.ts",
    "src/data.json",
    "docs/**",
    "tests/**",
    "../../root-shared.txt",
    "../../root-cfg/**",
];

const APP_EXCLUSION_GLOBS: &[&str] = &[
    "!src/util.ts",
    "!src/nested/**",
    "!docs/**",
    "!tests/**",
    "!dist/**",
    "!package.json",
    "!../../root-shared.txt",
    "!../../root-cfg/skip.txt",
];

const ROOT_APP_FILES: &[(&str, &str)] = &[
    ("../../root-shared.txt", "root-shared.txt"),
    ("../../root-cfg/keep.txt", "root-cfg/keep.txt"),
    ("../../root-cfg/skip.txt", "root-cfg/skip.txt"),
];

const ROOT_FILES: &[&str] = &[
    "cfg/a.json",
    "cfg/b.json",
    "cfg/skip.json",
    "notes/readme.md",
    "extra.txt",
];

const ROOT_INCLUSION_GLOBS: &[&str] = &["cfg/**", "cfg/a.json", "notes/**", "extra.txt"];
const ROOT_EXCLUSION_GLOBS: &[&str] = &["!cfg/skip.json", "!notes/**", "!cfg/b.json"];

fn proptest_config(cases: u32) -> ProptestConfig {
    contextualize_config(ProptestConfig {
        cases,
        source_file: Some(file!()),
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        ..ProptestConfig::default()
    })
}

fn assert_valid_cache_key(label: &str, hash: &str) -> Result<(), TestCaseError> {
    prop_assert_eq!(
        hash.len(),
        16,
        "{}: expected 16-char hex cache key, got `{}`",
        label,
        hash
    );
    prop_assert!(
        hash.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "{}: expected lowercase hex cache key, got `{}`",
        label,
        hash
    );
    Ok(())
}

fn make_oid(seed: u8) -> OidHash {
    let hex = format!("{seed:02x}").repeat(20);
    OidHash::from_hex_str(&hex)
}

fn apply_permutation<T: Clone>(items: &[T], order: &[usize]) -> Vec<T> {
    if items.is_empty() {
        return Vec::new();
    }
    let mut pool: Vec<T> = items.to_vec();
    let mut out = Vec::with_capacity(pool.len());
    for &idx in order {
        if pool.is_empty() {
            break;
        }
        let pos = idx % pool.len();
        out.push(pool.swap_remove(pos));
    }
    out.extend(pool);
    out
}

fn env_map_from_pairs(pairs: &[(String, String)]) -> EnvironmentVariableMap {
    let mut map = EnvironmentVariableMap::default();
    for (k, v) in pairs {
        map.insert(k.clone(), v.clone());
    }
    map
}

fn wildcard_matches(pattern: &str, candidate: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == candidate;
    }
    let mut rest = candidate;
    let first = parts[0];
    if !rest.starts_with(first) {
        return false;
    }
    rest = &rest[first.len()..];

    let last = *parts.last().unwrap();
    for middle in &parts[1..parts.len() - 1] {
        if middle.is_empty() {
            continue;
        }
        let Some(pos) = rest.find(middle) else {
            return false;
        };
        rest = &rest[pos + middle.len()..];
    }
    rest.ends_with(last)
}

fn oracle_match_env(
    env: &BTreeMap<String, String>,
    patterns: &[String],
) -> BTreeMap<String, String> {
    let mut inclusions = Vec::new();
    let mut exclusions = Vec::new();
    for pat in patterns {
        if let Some(exc) = pat.strip_prefix('!') {
            exclusions.push(exc);
        } else {
            inclusions.push(pat.as_str());
        }
    }
    env.iter()
        .filter(|(k, _)| {
            inclusions.iter().any(|pat| wildcard_matches(pat, k))
                && !exclusions.iter().any(|pat| wildcard_matches(pat, k))
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

fn oracle_global_env(
    env: &BTreeMap<String, String>,
    global_env: &[String],
) -> BTreeMap<String, String> {
    let mut patterns: Vec<String> = global_env.to_vec();
    for &default_var in DEFAULT_GLOBAL_ENV_VARS {
        patterns.push(default_var.to_string());
    }
    oracle_match_env(env, &patterns)
}

fn oracle_path_matches(glob: &str, path: &str) -> bool {
    if let Some(prefix) = glob.strip_suffix("/**") {
        path.starts_with(&format!("{prefix}/"))
    } else if let Some(prefix) = glob.strip_suffix("/*.ts") {
        path.strip_prefix(&format!("{prefix}/"))
            .is_some_and(|tail| !tail.contains('/') && tail.ends_with(".ts"))
    } else {
        glob == path
    }
}

fn oracle_selected_app_files(
    default: bool,
    inclusions: &[String],
    exclusions: &[String],
    jit_mode: bool,
) -> BTreeSet<String> {
    let stripped_exclusions: Vec<&str> = exclusions
        .iter()
        .filter_map(|e| e.strip_prefix('!'))
        .collect();
    let is_excluded = |path: &str| {
        stripped_exclusions
            .iter()
            .any(|exc| oracle_path_matches(exc, path))
    };

    let mut selected = BTreeSet::new();
    let has_inclusions = !inclusions.is_empty();
    let has_exclusions = !exclusions.is_empty();

    if jit_mode && !default && !has_inclusions && !has_exclusions {
        return selected;
    }

    if default {
        for &file in APP_FILES {
            if !is_excluded(file) {
                selected.insert(file.to_string());
            }
        }
        for &(pkg_rel, _) in ROOT_APP_FILES {
            if inclusions
                .iter()
                .any(|inc| oracle_path_matches(inc, pkg_rel))
                && !is_excluded(pkg_rel)
            {
                selected.insert(pkg_rel.to_string());
            }
        }
        return selected;
    }

    if !has_inclusions && !has_exclusions {
        for &file in APP_FILES {
            selected.insert(file.to_string());
        }
        return selected;
    }

    // Non-default explicit inputs include `package.json` and literal inclusions
    // directly while filtering glob inclusions against exclusions.
    selected.insert("package.json".to_string());
    for inc in inclusions {
        let is_glob = inc.contains('*');
        for &(pkg_rel, _) in ROOT_APP_FILES {
            if oracle_path_matches(inc, pkg_rel) && (!is_glob || !is_excluded(pkg_rel)) {
                selected.insert(pkg_rel.to_string());
            }
        }
        for &file in APP_FILES {
            if oracle_path_matches(inc, file) && (!is_glob || !is_excluded(file)) {
                selected.insert(file.to_string());
            }
        }
    }

    selected
}

fn oracle_selected_root_files(inclusions: &[String], exclusions: &[String]) -> BTreeSet<String> {
    let stripped_exclusions: Vec<&str> = exclusions
        .iter()
        .filter_map(|e| e.strip_prefix('!'))
        .collect();
    let is_excluded = |path: &str| {
        stripped_exclusions
            .iter()
            .any(|exc| oracle_path_matches(exc, path))
    };
    let mut selected = BTreeSet::new();
    for inc in inclusions {
        let is_glob = inc.contains('*');
        for &file in ROOT_FILES {
            if oracle_path_matches(inc, file) && (!is_glob || !is_excluded(file)) {
                selected.insert(file.to_string());
            }
        }
    }
    selected
}

fn build_static_graph(
    rt: &tokio::runtime::Runtime,
    repo_root: &AbsoluteSystemPathBuf,
) -> PackageGraph {
    rt.block_on(async {
        turborepo_javascript::graph_builder(
            repo_root,
            PackageJson::from_value(json!({ "name": "root" })).unwrap(),
        )
        .with_package_discovery(StaticPackageDiscovery::empty(JsPackageManager::npm()))
        .with_package_jsons(Some(HashMap::from([
            (
                repo_root.join_components(&["packages", "app", "package.json"]),
                PackageJson::from_value(json!({ "name": "app" })).unwrap(),
            ),
            (
                repo_root.join_components(&["apps", "web", "package.json"]),
                PackageJson::from_value(json!({
                    "name": "web",
                    "dependencies": { "next": "^15.0.0" }
                }))
                .unwrap(),
            ),
            (
                repo_root.join_components(&["packages", "lib-a", "package.json"]),
                PackageJson::from_value(json!({ "name": "lib-a" })).unwrap(),
            ),
            (
                repo_root.join_components(&["packages", "lib-b", "package.json"]),
                PackageJson::from_value(json!({ "name": "lib-b" })).unwrap(),
            ),
            (
                repo_root.join_components(&["packages", "other", "package.json"]),
                PackageJson::from_value(json!({ "name": "other" })).unwrap(),
            ),
        ])))
        .build()
        .await
        .unwrap()
    })
}

fn single_thread_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
}

fn write_repo_file(repo_root: &AbsoluteSystemPathBuf, rel_unix: &str, contents: &str) {
    let components: Vec<&str> = rel_unix.split('/').collect();
    let path = repo_root.join_components(&components);
    path.ensure_dir().unwrap();
    path.create_with_contents(contents).unwrap();
}

fn env_mode_strategy() -> impl Strategy<Value = EnvMode> {
    prop_oneof![Just(EnvMode::Strict), Just(EnvMode::Loose)]
}

fn unique_subset_strategy(
    domain: &'static [&'static str],
    max_len: usize,
) -> impl Strategy<Value = Vec<String>> {
    prop::collection::btree_set(0..domain.len(), 0..=max_len)
        .prop_map(move |indices| indices.into_iter().map(|i| domain[i].to_string()).collect())
}

fn env_pairs_strategy() -> impl Strategy<Value = Vec<(String, String)>> {
    prop::collection::btree_map(0..ENV_KEYS.len(), "[a-z0-9]{1,8}", 0..=ENV_KEYS.len()).prop_map(
        |m| {
            m.into_iter()
                .map(|(idx, val)| (ENV_KEYS[idx].to_string(), val))
                .collect()
        },
    )
}

fn permutation_strategy(len: usize) -> impl Strategy<Value = Vec<usize>> {
    prop::collection::vec(0..32usize, len)
}

#[derive(Debug, Clone)]
struct GlobalHashCase {
    global_files: Vec<(String, String)>,
    files_order: Vec<usize>,
    engines: Vec<(String, String)>,
    engines_order: Vec<usize>,
    env_pairs: Vec<(String, String)>,
    env_order: Vec<usize>,
    global_env: Vec<String>,
    pass_through_env: Option<Vec<String>>,
    root_internal_dep_hash: Option<String>,
    root_external_dep_hash: Option<String>,
    env_mode: EnvMode,
    framework_inference: bool,
    global_configuration: bool,
}

fn global_hash_case_strategy() -> impl Strategy<Value = GlobalHashCase> {
    let global_files = prop::collection::btree_map(
        0..GLOBAL_FILE_KEYS.len(),
        "[0-9a-f]{16}",
        0..=GLOBAL_FILE_KEYS.len(),
    )
    .prop_map(|m| {
        m.into_iter()
            .map(|(i, h)| (GLOBAL_FILE_KEYS[i].to_string(), h))
            .collect::<Vec<_>>()
    });
    let engines = prop::collection::btree_map(
        0..ENGINE_KEYS.len(),
        "[0-9]{1,2}\\.[0-9]{1,2}",
        0..=ENGINE_KEYS.len(),
    )
    .prop_map(|m| {
        m.into_iter()
            .map(|(i, v)| (ENGINE_KEYS[i].to_string(), format!(">={v}")))
            .collect::<Vec<_>>()
    });

    (
        (
            global_files,
            permutation_strategy(GLOBAL_FILE_KEYS.len()),
            engines,
            permutation_strategy(ENGINE_KEYS.len()),
            env_pairs_strategy(),
            permutation_strategy(ENV_KEYS.len()),
        ),
        (
            unique_subset_strategy(ENV_PATTERNS, 5),
            prop::option::of(unique_subset_strategy(PASS_THROUGH_PATTERNS, 3)),
            prop::option::of("[0-9a-f]{16}"),
            prop::option::of("[0-9a-f]{16}"),
            env_mode_strategy(),
            any::<bool>(),
            any::<bool>(),
        ),
    )
        .prop_map(
            |(
                (global_files, files_order, engines, engines_order, env_pairs, env_order),
                (
                    global_env,
                    pass_through_env,
                    root_internal_dep_hash,
                    root_external_dep_hash,
                    env_mode,
                    framework_inference,
                    global_configuration,
                ),
            )| GlobalHashCase {
                global_files,
                files_order,
                engines,
                engines_order,
                env_pairs,
                env_order,
                global_env,
                pass_through_env,
                root_internal_dep_hash,
                root_external_dep_hash,
                env_mode,
                framework_inference,
                global_configuration,
            },
        )
}

fn check_global_hash_invariants(
    case: &GlobalHashCase,
    graph: &PackageGraph,
) -> Result<(), TestCaseError> {
    let app_ctx = graph
        .package_task_context(&PackageName::from("app"))
        .unwrap();

    let build_inputs = |files: &[(String, String)],
                        engines: &[(String, String)],
                        env_pairs: &[(String, String)],
                        pass_through: Option<&[String]>,
                        root_internal: Option<String>,
                        root_external: Option<String>| {
        let mut file_map = HashMap::with_capacity(files.len());
        for (p, h) in files {
            file_map.insert(RelativeUnixPathBuf::new(p).unwrap(), h.clone());
        }
        let mut engine_map = BTreeMap::new();
        for (k, v) in engines {
            engine_map.insert(k.clone(), v.clone());
        }
        let env_map = env_map_from_pairs(env_pairs);
        let resolved =
            turborepo_env::get_global_hashable_env_vars(&env_map, &case.global_env).unwrap();
        let inputs = GlobalInputs::collect(
            GlobalFileHashInputs {
                global_file_hash_map: file_map,
                global_hashable_env_vars: resolved,
            },
            root_internal,
            root_external,
            GLOBAL_CACHE_KEY.to_string(),
            GlobalConfig {
                root_engines: &engine_map,
                env: &case.global_env,
                pass_through_env: pass_through,
                env_mode: case.env_mode,
                framework_inference: case.framework_inference,
                global_configuration: case.global_configuration,
            },
        );
        let hashes = inputs.calculate_global_hashes();
        let inherited_task_env = inputs.task_env(&env_map).unwrap();
        (inputs, hashes, inherited_task_env)
    };

    let (base_inputs, base_hashes, base_task_env) = build_inputs(
        &case.global_files,
        &case.engines,
        &case.env_pairs,
        case.pass_through_env.as_deref(),
        case.root_internal_dep_hash.clone(),
        case.root_external_dep_hash.clone(),
    );

    assert_valid_cache_key("global.for_task(app)", base_hashes.for_task(&app_ctx))?;

    let shuffled_files = apply_permutation(&case.global_files, &case.files_order);
    let shuffled_engines = apply_permutation(&case.engines, &case.engines_order);
    let shuffled_env = apply_permutation(&case.env_pairs, &case.env_order);
    let (_, perm_hashes, perm_task_env) = build_inputs(
        &shuffled_files,
        &shuffled_engines,
        &shuffled_env,
        case.pass_through_env.as_deref(),
        case.root_internal_dep_hash.clone(),
        case.root_external_dep_hash.clone(),
    );
    prop_assert_eq!(
        &base_hashes,
        &perm_hashes,
        "global hashes must be invariant to map insertion order"
    );
    prop_assert_eq!(
        &base_task_env,
        &perm_task_env,
        "global task_env must be invariant to env insertion order"
    );

    let env_btree: BTreeMap<String, String> = case.env_pairs.iter().cloned().collect();
    let expected_resolved = oracle_global_env(&env_btree, &case.global_env);
    let actual_resolved: BTreeMap<String, String> = base_inputs
        .resolved_env_vars
        .all
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    prop_assert_eq!(
        &actual_resolved,
        &expected_resolved,
        "resolved global env vars must match independent oracle"
    );

    if let Some((rel_key, rel_val)) = expected_resolved.iter().next() {
        let mut mutated = case.env_pairs.clone();
        for (k, v) in &mut mutated {
            if k == rel_key {
                *v = format!("{rel_val}_mut");
            }
        }
        let (_, mutated_hashes, _) = build_inputs(
            &case.global_files,
            &case.engines,
            &mutated,
            case.pass_through_env.as_deref(),
            case.root_internal_dep_hash.clone(),
            case.root_external_dep_hash.clone(),
        );
        prop_assert_ne!(
            &base_hashes,
            &mutated_hashes,
            "mutating matched global env var `{}` must change global hash",
            rel_key
        );
    }

    let mut unrelated_mutated = case.env_pairs.clone();
    let mut touched_unrelated = false;
    for (k, v) in &mut unrelated_mutated {
        if !expected_resolved.contains_key(k) {
            *v = format!("{v}_ignored");
            touched_unrelated = true;
        }
    }
    if !expected_resolved.contains_key("UNRELATED_Z") {
        unrelated_mutated.push(("UNRELATED_Z".to_string(), "added".to_string()));
        touched_unrelated = true;
    }
    if touched_unrelated {
        let (_, unrelated_hashes, _) = build_inputs(
            &case.global_files,
            &case.engines,
            &unrelated_mutated,
            case.pass_through_env.as_deref(),
            case.root_internal_dep_hash.clone(),
            case.root_external_dep_hash.clone(),
        );
        prop_assert_eq!(
            &base_hashes,
            &unrelated_hashes,
            "mutating or adding unrelated global env vars must not change global hash"
        );
    }

    if let Some((first_file, first_hash)) = case.global_files.first() {
        let mut mutated_files = case.global_files.clone();
        mutated_files[0] = (first_file.clone(), format!("{first_hash}x"));
        let (_, mutated_file_hashes, _) = build_inputs(
            &mutated_files,
            &case.engines,
            &case.env_pairs,
            case.pass_through_env.as_deref(),
            case.root_internal_dep_hash.clone(),
            case.root_external_dep_hash.clone(),
        );
        prop_assert_ne!(
            &base_hashes,
            &mutated_file_hashes,
            "changing a global file hash must invalidate global hash"
        );
    }

    let empty_pass_through: [String; 0] = [];
    let (_, none_pt_hashes, none_pt_task_env) = build_inputs(
        &case.global_files,
        &case.engines,
        &case.env_pairs,
        None,
        case.root_internal_dep_hash.clone(),
        case.root_external_dep_hash.clone(),
    );
    let (_, empty_pt_hashes, empty_pt_task_env) = build_inputs(
        &case.global_files,
        &case.engines,
        &case.env_pairs,
        Some(&empty_pass_through),
        case.root_internal_dep_hash.clone(),
        case.root_external_dep_hash.clone(),
    );
    prop_assert_eq!(
        &none_pt_hashes,
        &empty_pt_hashes,
        "empty globalPassThroughEnv must hash identically to omitting it"
    );
    prop_assert_eq!(
        &none_pt_task_env,
        &empty_pt_task_env,
        "empty globalPassThroughEnv must project the same task_env as omitting it"
    );

    let toggled_pass_through = match &case.pass_through_env {
        Some(v) if !v.is_empty() => None,
        _ => Some(vec!["PASS_ONLY_A".to_string()]),
    };
    let (_, pt_hashes, _) = build_inputs(
        &case.global_files,
        &case.engines,
        &case.env_pairs,
        toggled_pass_through.as_deref(),
        case.root_internal_dep_hash.clone(),
        case.root_external_dep_hash.clone(),
    );
    match case.env_mode {
        EnvMode::Strict => prop_assert_ne!(
            &base_hashes,
            &pt_hashes,
            "strict mode must include globalPassThroughEnv in global hash"
        ),
        EnvMode::Loose => prop_assert_eq!(
            &base_hashes,
            &pt_hashes,
            "loose mode must drop globalPassThroughEnv from global hash"
        ),
    }

    let bumped_external = Some(
        case.root_external_dep_hash
            .as_deref()
            .map_or_else(|| "0000000000000001".to_string(), |s| format!("{s}z")),
    );
    let (_, dep_hashes, _) = build_inputs(
        &case.global_files,
        &case.engines,
        &case.env_pairs,
        case.pass_through_env.as_deref(),
        case.root_internal_dep_hash.clone(),
        bumped_external,
    );
    prop_assert_ne!(
        base_hashes.for_task(&app_ctx),
        dep_hashes.for_task(&app_ctx),
        "changing root external deps hash must change inherited global hash"
    );

    Ok(())
}

fn run_global_hash_property(cases: u32) {
    let tmp = tempdir().unwrap();
    let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
    let rt = single_thread_runtime();
    let graph = build_static_graph(&rt, &repo_root);

    let mut runner = TestRunner::new(proptest_config(cases));
    runner
        .run(&global_hash_case_strategy(), |case| {
            check_global_hash_invariants(&case, &graph)
        })
        .unwrap();
}

#[derive(Debug, Clone)]
struct TaskEnvCase {
    env_pairs: Vec<(String, String)>,
    env_order: Vec<usize>,
    global_env: Vec<String>,
    global_pass_through_env: Option<Vec<String>>,
    task_env: Vec<String>,
    pass_through_env: Option<Vec<String>>,
    config_env_mode: EnvMode,
    task_env_mode: Option<EnvMode>,
    framework_inference: bool,
    is_nextjs_package: bool,
    exclude_next_public_globally: bool,
}

fn task_env_case_strategy() -> impl Strategy<Value = TaskEnvCase> {
    (
        (
            env_pairs_strategy(),
            permutation_strategy(ENV_KEYS.len()),
            unique_subset_strategy(ENV_PATTERNS, 3),
            prop::option::of(unique_subset_strategy(PASS_THROUGH_PATTERNS, 3)),
            unique_subset_strategy(ENV_PATTERNS, 5),
        ),
        (
            prop::option::of(unique_subset_strategy(PASS_THROUGH_PATTERNS, 3)),
            env_mode_strategy(),
            prop::option::of(env_mode_strategy()),
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
        ),
    )
        .prop_map(
            |(
                (env_pairs, env_order, global_env, global_pass_through_env, task_env),
                (
                    pass_through_env,
                    config_env_mode,
                    task_env_mode,
                    framework_inference,
                    is_nextjs_package,
                    exclude_next_public_globally,
                ),
            )| TaskEnvCase {
                env_pairs,
                env_order,
                global_env,
                global_pass_through_env,
                task_env,
                pass_through_env,
                config_env_mode,
                task_env_mode,
                framework_inference,
                is_nextjs_package,
                exclude_next_public_globally,
            },
        )
}

fn check_task_env_invariants(
    case: &TaskEnvCase,
    repo_root: &AbsoluteSystemPathBuf,
    graph: &PackageGraph,
) -> Result<(), TestCaseError> {
    let package = if case.is_nextjs_package { "web" } else { "app" };
    let task_id = TaskId::new(package, "build").into_owned();
    let package_ctx = graph
        .package_task_context(&PackageName::from(package))
        .unwrap();
    let mut global_env_patterns = case.global_env.clone();
    if case.exclude_next_public_globally {
        global_env_patterns.push("!NEXT_PUBLIC_*".to_string());
    }
    let empty_file_hash = FileHashes::<OidHash>(Vec::new()).hash();
    let external_hashes = HashMap::from([
        ("web".to_string(), "1111111111111111".to_string()),
        ("app".to_string(), "2222222222222222".to_string()),
    ]);

    let run_once = |env_pairs: &[(String, String)],
                    config_env_mode: EnvMode,
                    task_env_mode: Option<EnvMode>,
                    global_env_mode: EnvMode,
                    pass_through_env: Option<Vec<String>>| {
        let env_map = env_map_from_pairs(env_pairs);
        let resolved_global =
            turborepo_env::get_global_hashable_env_vars(&env_map, &global_env_patterns).unwrap();
        let global_inputs = GlobalInputs::collect(
            GlobalFileHashInputs {
                global_file_hash_map: HashMap::new(),
                global_hashable_env_vars: resolved_global,
            },
            None,
            None,
            GLOBAL_CACHE_KEY.to_string(),
            GlobalConfig {
                root_engines: &BTreeMap::new(),
                env: &global_env_patterns,
                pass_through_env: case.global_pass_through_env.as_deref(),
                env_mode: global_env_mode,
                framework_inference: case.framework_inference,
                global_configuration: false,
            },
        );
        let global_task_env = global_inputs.task_env(&env_map).unwrap();
        let definition = TaskDefinition {
            env: case.task_env.clone(),
            pass_through_env,
            env_mode: task_env_mode,
            ..TaskDefinition::default()
        };
        let mut hasher = TaskHasher::new(
            PackageInputsHashes {
                hashes: HashMap::from([(task_id.clone(), empty_file_hash.clone())]),
                expanded_hashes: HashMap::new(),
            },
            HashConfig {
                framework_inference: case.framework_inference,
                single_package: false,
                env_mode: config_env_mode,
                pass_through_args: Vec::new(),
            },
            &env_map,
            &crate::global_hash::TEST_GLOBAL_HASHES,
            repo_root,
            global_task_env,
            &global_env_patterns,
        );
        hasher.set_external_deps_hash_cache(external_hashes.clone());
        let facts = hasher
            .calculate_task_hash(
                &task_id,
                &definition,
                &package_ctx,
                &[],
                PackageTaskEventBuilder::new(
                    package,
                    "build",
                    turborepo_telemetry::Telemetry::disabled(),
                ),
            )
            .unwrap();
        let tracked = hasher.task_hash_tracker().env_vars(&task_id).unwrap();
        (facts, tracked)
    };

    let (base_facts, base_tracked) = run_once(
        &case.env_pairs,
        case.config_env_mode,
        case.task_env_mode,
        case.config_env_mode,
        case.pass_through_env.clone(),
    );
    assert_valid_cache_key("task_env.base", &base_facts.hash)?;

    let shuffled_env = apply_permutation(&case.env_pairs, &case.env_order);
    let (perm_facts, perm_tracked) = run_once(
        &shuffled_env,
        case.config_env_mode,
        case.task_env_mode,
        case.config_env_mode,
        case.pass_through_env.clone(),
    );
    prop_assert_eq!(
        &base_facts,
        &perm_facts,
        "task hash and execution env must be invariant to env insertion order"
    );
    prop_assert_eq!(
        base_tracked.all.to_hashable(),
        perm_tracked.all.to_hashable(),
        "tracked hashed env must be invariant to insertion order"
    );

    let effective_mode = case.task_env_mode.unwrap_or(case.config_env_mode);
    let (resolved_mode_facts, _) = run_once(
        &case.env_pairs,
        effective_mode,
        None,
        case.config_env_mode,
        case.pass_through_env.clone(),
    );
    prop_assert_eq!(
        &base_facts,
        &resolved_mode_facts,
        "task env_mode override must match equivalent config env_mode"
    );

    let env_btree: BTreeMap<String, String> = case.env_pairs.iter().cloned().collect();
    let user_matched = oracle_match_env(&env_btree, &case.task_env);
    let user_exclusions: Vec<&str> = case
        .task_env
        .iter()
        .filter_map(|p| p.strip_prefix('!'))
        .collect();
    let global_exclusions: Vec<&str> = global_env_patterns
        .iter()
        .filter_map(|p| p.strip_prefix('!'))
        .collect();
    let mut expected_hashed = BTreeMap::new();
    if case.framework_inference && case.is_nextjs_package {
        let mut inferred_patterns = vec!["NEXT_PUBLIC_*".to_string()];
        for exc in &global_exclusions {
            inferred_patterns.push(format!("!{exc}"));
        }
        for (k, v) in oracle_match_env(&env_btree, &inferred_patterns) {
            if !user_exclusions.iter().any(|exc| wildcard_matches(exc, &k)) {
                expected_hashed.insert(k, v);
            }
        }
    }
    expected_hashed.extend(user_matched);

    let actual_hashed: BTreeMap<String, String> = base_tracked
        .all
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    prop_assert_eq!(
        &actual_hashed,
        &expected_hashed,
        "hashed task env must match independent oracle"
    );

    if let Some((rel_key, rel_val)) = expected_hashed.iter().next() {
        let mut mutated = case.env_pairs.clone();
        for (k, v) in &mut mutated {
            if k == rel_key {
                *v = format!("{rel_val}_changed");
            }
        }
        let (mutated_facts, _) = run_once(
            &mutated,
            case.config_env_mode,
            case.task_env_mode,
            case.config_env_mode,
            case.pass_through_env.clone(),
        );
        prop_assert_ne!(
            &base_facts.hash,
            &mutated_facts.hash,
            "mutating relevant task env var `{}` must change task hash",
            rel_key
        );
    }

    let mut non_hashed_mutated = case.env_pairs.clone();
    for (k, v) in &mut non_hashed_mutated {
        if !expected_hashed.contains_key(k) {
            *v = format!("{v}_unhashed");
        }
    }
    non_hashed_mutated.push(("UNRELATED_ADDED".to_string(), "never_hashed".to_string()));
    let (unhashed_facts, _) = run_once(
        &non_hashed_mutated,
        case.config_env_mode,
        case.task_env_mode,
        case.config_env_mode,
        case.pass_through_env.clone(),
    );
    prop_assert_eq!(
        &base_facts.hash,
        &unhashed_facts.hash,
        "changing unrelated, excluded, or pass-through-only env values must not change task hash"
    );

    let mutated_btree: BTreeMap<String, String> = non_hashed_mutated.iter().cloned().collect();
    match effective_mode {
        EnvMode::Strict => {
            prop_assert!(
                unhashed_facts.env.get("UNRELATED_ADDED").is_none(),
                "strict mode must not expose unrelated env vars in task execution env"
            );
            let builtin_patterns: Vec<String> = turborepo_env::BUILTIN_PASS_THROUGH_ENV
                .iter()
                .map(|p| (*p).to_string())
                .collect();
            let mut expected_exposed = oracle_match_env(&mutated_btree, &builtin_patterns);
            expected_exposed.extend(oracle_global_env(&mutated_btree, &global_env_patterns));
            if case.config_env_mode == EnvMode::Strict
                && let Some(global_pt) = &case.global_pass_through_env
            {
                expected_exposed.extend(oracle_match_env(&mutated_btree, global_pt));
            }
            if let Some(pt) = &case.pass_through_env {
                expected_exposed.extend(oracle_match_env(&mutated_btree, pt));
                let pt_exclusions: Vec<&str> =
                    pt.iter().filter_map(|p| p.strip_prefix('!')).collect();
                expected_exposed
                    .retain(|k, _| !pt_exclusions.iter().any(|exc| wildcard_matches(exc, k)));
            }
            for (k, v) in &expected_hashed {
                expected_exposed.insert(k.clone(), v.clone());
            }
            for (k, v) in &expected_exposed {
                prop_assert_eq!(
                    unhashed_facts.env.get(k),
                    Some(v),
                    "strict mode must expose `{}` in task execution env",
                    k
                );
            }
            for k in mutated_btree.keys() {
                if !expected_exposed.contains_key(k) {
                    prop_assert!(
                        unhashed_facts.env.get(k).is_none(),
                        "strict mode must not expose undeclared env var `{}`",
                        k
                    );
                }
            }
        }
        EnvMode::Loose => {
            prop_assert_eq!(
                unhashed_facts
                    .env
                    .get("UNRELATED_ADDED")
                    .map(String::as_str),
                Some("never_hashed"),
                "loose mode must expose full execution environment to tasks"
            );
        }
    }

    Ok(())
}

fn run_task_env_property(cases: u32) {
    let tmp = tempdir().unwrap();
    let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
    let rt = single_thread_runtime();
    let graph = build_static_graph(&rt, &repo_root);

    let mut runner = TestRunner::new(proptest_config(cases));
    runner
        .run(&task_env_case_strategy(), |case| {
            check_task_env_invariants(&case, &repo_root, &graph)
        })
        .unwrap();
}

#[derive(Debug, Clone)]
struct DependencyCase {
    upstream_hashes: Vec<String>,
    dep_indices: Vec<usize>,
    dep_order: Vec<usize>,
    producer_mask: Vec<bool>,
    ext_hashes: Vec<(String, String)>,
    ext_order: Vec<usize>,
    output_inclusions: Vec<String>,
    output_inc_order: Vec<usize>,
    output_exclusions: Vec<String>,
    output_exc_order: Vec<usize>,
    single_package: bool,
}

fn dependency_case_strategy() -> impl Strategy<Value = DependencyCase> {
    let hash_pool = prop::sample::select(vec![
        "aaaaaaaaaaaaaaaa".to_string(),
        "bbbbbbbbbbbbbbbb".to_string(),
        "cccccccccccccccc".to_string(),
        "dddddddddddddddd".to_string(),
    ]);
    let packages = ["app", "web", "lib-a", "lib-b", "other"];
    let ext_hashes = prop::collection::vec("[0-9a-f]{16}", packages.len()).prop_map(move |vals| {
        packages
            .iter()
            .zip(vals)
            .map(|(&p, h)| (p.to_string(), h))
            .collect::<Vec<_>>()
    });

    (
        prop::collection::vec(hash_pool, UPSTREAM_TASKS.len()),
        prop::collection::btree_set(0..UPSTREAM_TASKS.len(), 0..=UPSTREAM_TASKS.len())
            .prop_map(|s| s.into_iter().collect::<Vec<_>>()),
        permutation_strategy(UPSTREAM_TASKS.len()),
        prop::collection::vec(any::<bool>(), UPSTREAM_TASKS.len()),
        ext_hashes,
        permutation_strategy(packages.len()),
        unique_subset_strategy(OUTPUT_INCLUSIONS, OUTPUT_INCLUSIONS.len()),
        permutation_strategy(OUTPUT_INCLUSIONS.len()),
        unique_subset_strategy(OUTPUT_EXCLUSIONS, OUTPUT_EXCLUSIONS.len()),
        permutation_strategy(OUTPUT_EXCLUSIONS.len()),
        any::<bool>(),
    )
        .prop_map(
            |(
                upstream_hashes,
                dep_indices,
                dep_order,
                producer_mask,
                ext_hashes,
                ext_order,
                output_inclusions,
                output_inc_order,
                output_exclusions,
                output_exc_order,
                single_package,
            )| DependencyCase {
                upstream_hashes,
                dep_indices,
                dep_order,
                producer_mask,
                ext_hashes,
                ext_order,
                output_inclusions,
                output_inc_order,
                output_exclusions,
                output_exc_order,
                single_package,
            },
        )
}

fn check_dependency_invariants(
    case: &DependencyCase,
    repo_root: &AbsoluteSystemPathBuf,
    graph: &PackageGraph,
) -> Result<(), TestCaseError> {
    let consumer = TaskId::new("app", "build").into_owned();
    let app_ctx = graph
        .package_task_context(&PackageName::from("app"))
        .unwrap();
    let env = EnvironmentVariableMap::default();
    let empty_files = Arc::new(FileHashes::<OidHash>(Vec::new()));
    let empty_file_hash = empty_files.as_ref().hash();
    let scm = SCM::Manual(FileHashMode::ContentOnly);

    let upstream_ids: Vec<TaskId<'static>> = UPSTREAM_TASKS
        .iter()
        .map(|&(pkg, task)| TaskId::new(pkg, task).into_owned())
        .collect();

    let hash_consumer =
        |upstream_hashes: &[String],
         dep_nodes: &[TaskNode],
         ext_pairs: &[(String, String)],
         out_inc: &[String],
         out_exc: &[String],
         deferred: Option<(Arc<FileHashes<OidHash>>, &HashSet<TaskId<'static>>)>|
         -> String {
            let mut ext_map = HashMap::with_capacity(ext_pairs.len());
            for (k, v) in ext_pairs {
                ext_map.insert(k.clone(), v.clone());
            }
            let mut hasher = TaskHasher::new(
                PackageInputsHashes {
                    hashes: HashMap::from([(consumer.clone(), empty_file_hash.clone())]),
                    expanded_hashes: HashMap::from([(consumer.clone(), Arc::clone(&empty_files))]),
                },
                HashConfig {
                    single_package: case.single_package,
                    ..HashConfig::default()
                },
                &env,
                &crate::global_hash::TEST_GLOBAL_HASHES,
                repo_root,
                EnvironmentVariableMap::default(),
                &[],
            );
            hasher.set_external_deps_hash_cache(ext_map);
            let tracker = hasher.task_hash_tracker();
            for (id, h) in upstream_ids.iter().zip(upstream_hashes.iter()) {
                tracker.insert_hash(
                    id.clone(),
                    DetailedMap::default(),
                    Arc::from(h.as_str()),
                    None,
                );
            }
            let dep_refs: Vec<&TaskNode> = dep_nodes.iter().collect();
            let def = TaskDefinition {
                outputs: TaskOutputs {
                    inclusions: out_inc.to_vec(),
                    exclusions: out_exc.to_vec(),
                },
                ..TaskDefinition::default()
            };
            let telemetry = PackageTaskEventBuilder::new(
                "app",
                "build",
                turborepo_telemetry::Telemetry::disabled(),
            );
            match deferred {
                None => {
                    hasher
                        .calculate_task_hash(&consumer, &def, &app_ctx, &dep_refs, telemetry)
                        .unwrap()
                        .hash
                }
                Some((dep_outputs, producers)) => {
                    hasher
                        .calculate_task_hash_with_deferred_inputs(
                            TaskHashRequest {
                                task_id: &consumer,
                                task_definition: &def,
                                package_context: &app_ctx,
                                dependency_set: &dep_refs,
                                telemetry,
                            },
                            DeferredHashInputs {
                                scm: &scm,
                                repo_root,
                                dependency_output_hashes: Some(dep_outputs),
                                dependency_output_producers: producers,
                            },
                        )
                        .unwrap()
                        .hash
                }
            }
        };

    let base_dep_nodes: Vec<TaskNode> = case
        .dep_indices
        .iter()
        .map(|&i| TaskNode::Task(upstream_ids[i].clone()))
        .collect();
    let base_hash = hash_consumer(
        &case.upstream_hashes,
        &base_dep_nodes,
        &case.ext_hashes,
        &case.output_inclusions,
        &case.output_exclusions,
        None,
    );
    assert_valid_cache_key("dep.base", &base_hash)?;

    let mut augmented_deps = apply_permutation(&base_dep_nodes, &case.dep_order);
    if let Some(first) = base_dep_nodes.first().cloned() {
        augmented_deps.push(first);
    }
    augmented_deps.push(TaskNode::Root);
    let perm_ext = apply_permutation(&case.ext_hashes, &case.ext_order);
    let perm_out_inc = apply_permutation(&case.output_inclusions, &case.output_inc_order);
    let perm_out_exc = apply_permutation(&case.output_exclusions, &case.output_exc_order);

    let perm_hash = hash_consumer(
        &case.upstream_hashes,
        &augmented_deps,
        &perm_ext,
        &perm_out_inc,
        &perm_out_exc,
        None,
    );
    prop_assert_eq!(
        &base_hash,
        &perm_hash,
        "task hash must be invariant to dep order, duplicates, Root node, output order, and ext \
         cache order"
    );

    let base_dep_set: BTreeSet<&str> = case
        .dep_indices
        .iter()
        .map(|&i| case.upstream_hashes[i].as_str())
        .collect();
    for &dep_idx in &case.dep_indices {
        let mut changed = case.upstream_hashes.clone();
        changed[dep_idx] = format!("99999999999999{dep_idx:02x}");
        let new_dep_set: BTreeSet<&str> = case
            .dep_indices
            .iter()
            .map(|&i| changed[i].as_str())
            .collect();
        let changed_hash = hash_consumer(
            &changed,
            &base_dep_nodes,
            &case.ext_hashes,
            &case.output_inclusions,
            &case.output_exclusions,
            None,
        );
        if new_dep_set != base_dep_set {
            prop_assert_ne!(
                &base_hash,
                &changed_hash,
                "changing a relevant dependency's hash must invalidate consumer"
            );
        }
    }

    for idx in 0..UPSTREAM_TASKS.len() {
        if case.dep_indices.contains(&idx) {
            continue;
        }
        let mut changed = case.upstream_hashes.clone();
        changed[idx] = format!("eeeeeeeeeeeeee{idx:02x}");
        let unchanged_hash = hash_consumer(
            &changed,
            &base_dep_nodes,
            &case.ext_hashes,
            &case.output_inclusions,
            &case.output_exclusions,
            None,
        );
        prop_assert_eq!(
            &base_hash,
            &unchanged_hash,
            "changing an unrelated upstream task must not change consumer hash"
        );
    }

    let mut app_ext_changed = case.ext_hashes.clone();
    app_ext_changed[0].1 = format!("{}z", app_ext_changed[0].1);
    let app_ext_hash = hash_consumer(
        &case.upstream_hashes,
        &base_dep_nodes,
        &app_ext_changed,
        &case.output_inclusions,
        &case.output_exclusions,
        None,
    );
    let mut other_ext_changed = case.ext_hashes.clone();
    other_ext_changed[4].1 = format!("{}z", other_ext_changed[4].1);
    let other_ext_hash = hash_consumer(
        &case.upstream_hashes,
        &base_dep_nodes,
        &other_ext_changed,
        &case.output_inclusions,
        &case.output_exclusions,
        None,
    );
    prop_assert_eq!(
        &base_hash,
        &other_ext_hash,
        "changing another package's external deps hash must not change app's task hash"
    );
    if case.single_package {
        prop_assert_eq!(
            &base_hash,
            &app_ext_hash,
            "single-package mode must not hash external_deps_hash"
        );
    } else {
        prop_assert_ne!(
            &base_hash,
            &app_ext_hash,
            "monorepo mode must invalidate task when package external_deps_hash changes"
        );
    }

    let producers: HashSet<TaskId<'static>> = case
        .dep_indices
        .iter()
        .filter(|&&i| case.producer_mask[i])
        .map(|&i| upstream_ids[i].clone())
        .collect();
    if !producers.is_empty() {
        let out_v1 = Arc::new(FileHashes(vec![(
            RelativeUnixPathBuf::new("packages/lib-a/dist/out.js").unwrap(),
            make_oid(1),
        )]));
        let out_v2 = Arc::new(FileHashes(vec![(
            RelativeUnixPathBuf::new("packages/lib-a/dist/out.js").unwrap(),
            make_oid(2),
        )]));
        let deferred_base = hash_consumer(
            &case.upstream_hashes,
            &base_dep_nodes,
            &case.ext_hashes,
            &case.output_inclusions,
            &case.output_exclusions,
            Some((Arc::clone(&out_v1), &producers)),
        );
        assert_valid_cache_key("dep.deferred", &deferred_base)?;

        let mut producer_hashes_changed = case.upstream_hashes.clone();
        for &i in &case.dep_indices {
            if producers.contains(&upstream_ids[i]) {
                producer_hashes_changed[i] = format!("ffffffffffffff{i:02x}");
            }
        }
        let deferred_same = hash_consumer(
            &producer_hashes_changed,
            &base_dep_nodes,
            &case.ext_hashes,
            &case.output_inclusions,
            &case.output_exclusions,
            Some((Arc::clone(&out_v1), &producers)),
        );
        prop_assert_eq!(
            &deferred_base,
            &deferred_same,
            "selected output producers' task hashes must not affect deferred consumer hash"
        );

        let deferred_output_changed = hash_consumer(
            &case.upstream_hashes,
            &base_dep_nodes,
            &case.ext_hashes,
            &case.output_inclusions,
            &case.output_exclusions,
            Some((out_v2, &producers)),
        );
        prop_assert_ne!(
            &deferred_base,
            &deferred_output_changed,
            "changed dependency output files must invalidate deferred consumer"
        );
    }

    Ok(())
}

fn run_dependency_property(cases: u32) {
    let tmp = tempdir().unwrap();
    let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
    let rt = single_thread_runtime();
    let graph = build_static_graph(&rt, &repo_root);

    let mut runner = TestRunner::new(proptest_config(cases));
    runner
        .run(&dependency_case_strategy(), |case| {
            check_dependency_invariants(&case, &repo_root, &graph)
        })
        .unwrap();
}

#[derive(Debug, Clone)]
struct ArgsCase {
    pass_through_args: Vec<String>,
    added_args: Vec<String>,
    command_args: Vec<String>,
    swap_idx: usize,
}

fn distinct_args_strategy() -> impl Strategy<Value = Vec<String>> {
    prop::collection::vec(0..ARG_TOKENS.len(), 2..=5)
        .prop_filter("needs at least two distinct tokens to test ordering", |v| {
            v.iter().any(|&x| x != v[0])
        })
        .prop_map(|indices| {
            indices
                .into_iter()
                .map(|i| ARG_TOKENS[i].to_string())
                .collect()
        })
}

fn args_case_strategy() -> impl Strategy<Value = ArgsCase> {
    (
        distinct_args_strategy(),
        distinct_args_strategy(),
        distinct_args_strategy(),
        0..16usize,
    )
        .prop_map(
            |(pass_through_args, added_args, command_args, swap_idx)| ArgsCase {
                pass_through_args,
                added_args,
                command_args,
                swap_idx,
            },
        )
}

fn reorder_differently(tokens: &[String], seed: usize) -> Vec<String> {
    let mut reordered = tokens.to_vec();
    let first = &reordered[0];
    let other_pos = reordered
        .iter()
        .enumerate()
        .skip(1)
        .filter(|(_, t)| *t != first)
        .map(|(i, _)| i)
        .collect::<Vec<_>>();
    let swap_pos = other_pos[seed % other_pos.len()];
    reordered.swap(0, swap_pos);
    reordered
}

fn check_order_sensitive_args_invariants(
    case: &ArgsCase,
    repo_root: &AbsoluteSystemPathBuf,
    graph: &PackageGraph,
) -> Result<(), TestCaseError> {
    let task_id = TaskId::new("app", "build").into_owned();
    let app_ctx = graph
        .package_task_context(&PackageName::from("app"))
        .unwrap();
    let env = EnvironmentVariableMap::default();
    let empty_file_hash = FileHashes::<OidHash>(Vec::new()).hash();

    let hash_with = |pass_through: Vec<String>,
                     added: Vec<String>,
                     command: Option<TaskCommandOverride>|
     -> String {
        let hasher = TaskHasher::new(
            PackageInputsHashes {
                hashes: HashMap::from([(task_id.clone(), empty_file_hash.clone())]),
                expanded_hashes: HashMap::new(),
            },
            HashConfig {
                single_package: true,
                pass_through_args: pass_through,
                ..HashConfig::default()
            },
            &env,
            &crate::global_hash::TEST_GLOBAL_HASHES,
            repo_root,
            EnvironmentVariableMap::default(),
            &[],
        );
        let def = TaskDefinition {
            added_args: added,
            command,
            ..TaskDefinition::default()
        };
        hasher
            .calculate_task_hash(
                &task_id,
                &def,
                &app_ctx,
                &[],
                PackageTaskEventBuilder::new(
                    "app",
                    "build",
                    turborepo_telemetry::Telemetry::disabled(),
                ),
            )
            .unwrap()
            .hash
    };

    let base = hash_with(
        case.pass_through_args.clone(),
        case.added_args.clone(),
        Some(TaskCommandOverride::Argv(case.command_args.clone())),
    );
    assert_valid_cache_key("args.base", &base)?;

    let reordered_pt = reorder_differently(&case.pass_through_args, case.swap_idx);
    prop_assert_ne!(
        &base,
        &hash_with(
            reordered_pt,
            case.added_args.clone(),
            Some(TaskCommandOverride::Argv(case.command_args.clone())),
        ),
        "reordering pass_through_args must change task hash"
    );

    let reordered_added = reorder_differently(&case.added_args, case.swap_idx);
    prop_assert_ne!(
        &base,
        &hash_with(
            case.pass_through_args.clone(),
            reordered_added,
            Some(TaskCommandOverride::Argv(case.command_args.clone())),
        ),
        "reordering added_args must change task hash"
    );

    let reordered_cmd = reorder_differently(&case.command_args, case.swap_idx);
    prop_assert_ne!(
        &base,
        &hash_with(
            case.pass_through_args.clone(),
            case.added_args.clone(),
            Some(TaskCommandOverride::Argv(reordered_cmd)),
        ),
        "reordering command override argv must change task hash"
    );

    let mut dup_pt = case.pass_through_args.clone();
    dup_pt.push(case.pass_through_args[0].clone());
    prop_assert_ne!(
        &base,
        &hash_with(
            dup_pt,
            case.added_args.clone(),
            Some(TaskCommandOverride::Argv(case.command_args.clone())),
        ),
        "duplicating pass_through_args token must change task hash"
    );

    let mut dup_added = case.added_args.clone();
    dup_added.push(case.added_args[0].clone());
    prop_assert_ne!(
        &base,
        &hash_with(
            case.pass_through_args.clone(),
            dup_added,
            Some(TaskCommandOverride::Argv(case.command_args.clone())),
        ),
        "duplicating added_args token must change task hash"
    );

    let mut dup_cmd = case.command_args.clone();
    dup_cmd.push(case.command_args[0].clone());
    prop_assert_ne!(
        &base,
        &hash_with(
            case.pass_through_args.clone(),
            case.added_args.clone(),
            Some(TaskCommandOverride::Argv(dup_cmd)),
        ),
        "duplicating command override token must change task hash"
    );

    let only_pt = hash_with(case.pass_through_args.clone(), Vec::new(), None);
    let only_added = hash_with(Vec::new(), case.pass_through_args.clone(), None);
    let only_cmd = hash_with(
        Vec::new(),
        Vec::new(),
        Some(TaskCommandOverride::Argv(case.pass_through_args.clone())),
    );
    prop_assert_ne!(&only_pt, &only_added);
    prop_assert_ne!(&only_pt, &only_cmd);
    prop_assert_ne!(&only_added, &only_cmd);

    let none_cmd = hash_with(Vec::new(), Vec::new(), None);
    let empty_argv = hash_with(
        Vec::new(),
        Vec::new(),
        Some(TaskCommandOverride::Argv(Vec::new())),
    );
    let opt_out = hash_with(Vec::new(), Vec::new(), Some(TaskCommandOverride::OptOut));
    let aggregate = hash_with(Vec::new(), Vec::new(), Some(TaskCommandOverride::Aggregate));
    prop_assert_eq!(&none_cmd, &empty_argv);
    prop_assert_ne!(&none_cmd, &opt_out);
    prop_assert_eq!(&opt_out, &aggregate);

    Ok(())
}

fn run_order_sensitive_args_property(cases: u32) {
    let tmp = tempdir().unwrap();
    let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
    let rt = single_thread_runtime();
    let graph = build_static_graph(&rt, &repo_root);

    let mut runner = TestRunner::new(proptest_config(cases));
    runner
        .run(&args_case_strategy(), |case| {
            check_order_sensitive_args_invariants(&case, &repo_root, &graph)
        })
        .unwrap();
}

#[derive(Debug, Clone)]
struct CombineFilesCase {
    eager: Vec<(String, u8)>,
    eager_order: Vec<usize>,
    override_set: Vec<(String, u8)>,
    override_order: Vec<usize>,
}

fn combine_files_case_strategy() -> impl Strategy<Value = CombineFilesCase> {
    let entries = prop::collection::btree_map(0..APP_FILES.len(), any::<u8>(), 0..=APP_FILES.len())
        .prop_map(|m| {
            m.into_iter()
                .map(|(i, b)| (APP_FILES[i].to_string(), b))
                .collect::<Vec<_>>()
        });
    (
        entries.clone(),
        permutation_strategy(APP_FILES.len()),
        entries,
        permutation_strategy(APP_FILES.len()),
    )
        .prop_map(
            |(eager, eager_order, override_set, override_order)| CombineFilesCase {
                eager,
                eager_order,
                override_set,
                override_order,
            },
        )
}

fn to_file_hashes(entries: &[(String, u8)]) -> FileHashes<OidHash> {
    FileHashes(
        entries
            .iter()
            .map(|(p, b)| (RelativeUnixPathBuf::new(p).unwrap(), make_oid(*b)))
            .collect(),
    )
}

fn check_combine_file_hashes_invariants(case: &CombineFilesCase) -> Result<(), TestCaseError> {
    let eager = to_file_hashes(&case.eager);
    let override_set = to_file_hashes(&case.override_set);
    let merged = combine_file_hashes(&eager, &override_set);
    assert_valid_cache_key("combine.merged", &merged.as_ref().hash())?;

    let mut expected: BTreeMap<RelativeUnixPathBuf, OidHash> = BTreeMap::new();
    for (p, b) in &case.eager {
        expected.insert(RelativeUnixPathBuf::new(p).unwrap(), make_oid(*b));
    }
    for (p, b) in &case.override_set {
        expected.insert(RelativeUnixPathBuf::new(p).unwrap(), make_oid(*b));
    }
    let expected_vec: Vec<_> = expected.into_iter().collect();
    prop_assert_eq!(
        &merged.0,
        &expected_vec,
        "combine_file_hashes must produce sorted map with second-argument precedence"
    );

    let eager_perm = to_file_hashes(&apply_permutation(&case.eager, &case.eager_order));
    let override_perm =
        to_file_hashes(&apply_permutation(&case.override_set, &case.override_order));
    let merged_perm = combine_file_hashes(&eager_perm, &override_perm);
    prop_assert_eq!(
        &merged.0,
        &merged_perm.0,
        "combine_file_hashes must be invariant to input entry order"
    );
    prop_assert_eq!(merged.as_ref().hash(), merged_perm.as_ref().hash());

    let eager_keys: BTreeSet<&str> = case.eager.iter().map(|(p, _)| p.as_str()).collect();
    let override_keys: BTreeSet<&str> = case.override_set.iter().map(|(p, _)| p.as_str()).collect();
    if eager_keys.is_disjoint(&override_keys) {
        let reversed = combine_file_hashes(&override_set, &eager);
        prop_assert_eq!(
            merged.as_ref().hash(),
            reversed.as_ref().hash(),
            "combine_file_hashes must commute on disjoint file sets"
        );
    } else {
        let mut eager_shadowed = case.eager.clone();
        for (p, b) in &mut eager_shadowed {
            if override_keys.contains(p.as_str()) {
                *b = b.wrapping_add(1);
            }
        }
        let merged_shadowed = combine_file_hashes(&to_file_hashes(&eager_shadowed), &override_set);
        prop_assert_eq!(
            merged.as_ref().hash(),
            merged_shadowed.as_ref().hash(),
            "shadowed eager entries must not affect combined file hash"
        );
    }

    Ok(())
}

fn run_combine_file_hashes_property(cases: u32) {
    let mut runner = TestRunner::new(proptest_config(cases));
    runner
        .run(&combine_files_case_strategy(), |case| {
            check_combine_file_hashes_invariants(&case)
        })
        .unwrap();
}

#[derive(Debug, Clone)]
struct FileInputsCase {
    default: bool,
    inclusions: Vec<String>,
    exclusions: Vec<String>,
    jit_mode: bool,
    glob_order: Vec<usize>,
    task_order: Vec<usize>,
}

fn file_inputs_case_strategy() -> impl Strategy<Value = FileInputsCase> {
    (
        any::<bool>(),
        unique_subset_strategy(APP_INCLUSION_GLOBS, 4),
        unique_subset_strategy(APP_EXCLUSION_GLOBS, 4),
        any::<bool>(),
        permutation_strategy(8),
        permutation_strategy(3),
    )
        .prop_map(
            |(default, inclusions, exclusions, jit_mode, glob_order, task_order)| FileInputsCase {
                default,
                inclusions,
                exclusions,
                jit_mode,
                glob_order,
                task_order,
            },
        )
}

fn populate_app_fixture(repo_root: &AbsoluteSystemPathBuf) {
    for &file in APP_FILES {
        let body = if file == "package.json" {
            r#"{"name":"app","version":"1.0.0"}"#.to_string()
        } else {
            format!("baseline:{file}\n")
        };
        write_repo_file(repo_root, &format!("packages/app/{file}"), &body);
    }
    write_repo_file(repo_root, "packages/other/src/index.ts", "other:v1\n");
    for &(_, repo_rel) in ROOT_APP_FILES {
        write_repo_file(repo_root, repo_rel, &format!("baseline:{repo_rel}:v1\n"));
    }
}

fn check_declared_vs_excluded_files_invariants(
    case: &FileInputsCase,
    rt: &tokio::runtime::Runtime,
) -> Result<(), TestCaseError> {
    let tmp = tempdir().unwrap();
    let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
    populate_app_fixture(&repo_root);
    let graph = build_static_graph(rt, &repo_root);
    let scm = SCM::Manual(FileHashMode::ContentOnly);
    let env = EnvironmentVariableMap::default();
    let app_ctx = graph
        .package_task_context(&PackageName::from("app"))
        .unwrap();

    let app_task = TaskId::new("app", "build").into_owned();
    let other_task = TaskId::new("other", "build").into_owned();

    let make_definition = |globs: Vec<String>| {
        let inputs = if case.jit_mode {
            TaskInputs {
                jit_globs: globs,
                jit_default: case.default,
                eager: false,
                ..TaskInputs::default()
            }
        } else {
            TaskInputs {
                globs,
                default: case.default,
                eager: true,
                ..TaskInputs::default()
            }
        };
        TaskDefinition {
            inputs,
            ..TaskDefinition::default()
        }
    };

    let compute = |globs: Vec<String>, task_nodes: &[TaskNode]| -> (String, BTreeSet<String>) {
        let app_def = make_definition(globs);
        let defs = HashMap::from([
            (app_task.clone(), app_def.clone()),
            (other_task.clone(), TaskDefinition::default()),
        ]);
        let pkg_inputs = PackageInputsHashes::calculate_file_hashes(
            &scm,
            task_nodes.iter(),
            &graph,
            &defs,
            &repo_root,
            true,
        )
        .unwrap();
        let hasher = TaskHasher::new(
            pkg_inputs,
            HashConfig {
                single_package: true,
                ..HashConfig::default()
            },
            &env,
            &crate::global_hash::TEST_GLOBAL_HASHES,
            &repo_root,
            EnvironmentVariableMap::default(),
            &[],
        );
        let telemetry = PackageTaskEventBuilder::new(
            "app",
            "build",
            turborepo_telemetry::Telemetry::disabled(),
        );
        let facts = if case.jit_mode {
            hasher
                .calculate_task_hash_with_deferred_inputs(
                    TaskHashRequest {
                        task_id: &app_task,
                        task_definition: &app_def,
                        package_context: &app_ctx,
                        dependency_set: &[],
                        telemetry,
                    },
                    DeferredHashInputs {
                        scm: &scm,
                        repo_root: &repo_root,
                        dependency_output_hashes: None,
                        dependency_output_producers: &HashSet::new(),
                    },
                )
                .unwrap()
        } else {
            hasher
                .calculate_task_hash(&app_task, &app_def, &app_ctx, &[], telemetry)
                .unwrap()
        };
        let expanded = hasher
            .task_hash_tracker()
            .get_expanded_inputs(&app_task)
            .unwrap();
        let paths: BTreeSet<String> = expanded
            .0
            .iter()
            .map(|(p, _)| p.as_str().to_string())
            .collect();
        (facts.hash, paths)
    };

    let mut raw_globs: Vec<String> = case
        .inclusions
        .iter()
        .chain(case.exclusions.iter())
        .cloned()
        .collect();
    let base_nodes = vec![
        TaskNode::Task(app_task.clone()),
        TaskNode::Task(other_task.clone()),
    ];
    let (base_hash, actual_paths) = compute(raw_globs.clone(), &base_nodes);
    assert_valid_cache_key("files.base", &base_hash)?;

    let expected_paths = oracle_selected_app_files(
        case.default,
        &case.inclusions,
        &case.exclusions,
        case.jit_mode,
    );
    prop_assert_eq!(
        &actual_paths,
        &expected_paths,
        "selected package input files must match independent glob oracle (default={}, inc={:?}, \
         exc={:?}, jit={})",
        case.default,
        case.inclusions,
        case.exclusions,
        case.jit_mode
    );

    raw_globs = apply_permutation(&raw_globs, &case.glob_order);
    let perm_nodes = apply_permutation(&base_nodes, &case.task_order);
    let (perm_hash, perm_paths) = compute(raw_globs.clone(), &perm_nodes);
    prop_assert_eq!(
        &base_hash,
        &perm_hash,
        "glob order and task iteration order must not affect file-based task hash"
    );
    prop_assert_eq!(&actual_paths, &perm_paths);

    for &file in APP_FILES {
        if !expected_paths.contains(file) {
            let body = if file == "package.json" {
                r#"{"name":"app","version":"2.0.0"}"#.to_string()
            } else {
                format!("mutated-excluded:{file}\n")
            };
            write_repo_file(&repo_root, &format!("packages/app/{file}"), &body);
        }
    }
    for &(pkg_rel, repo_rel) in ROOT_APP_FILES {
        if !expected_paths.contains(pkg_rel) {
            write_repo_file(
                &repo_root,
                repo_rel,
                &format!("mutated-excluded:{repo_rel}\n"),
            );
        }
    }
    write_repo_file(&repo_root, "packages/other/src/index.ts", "other:v2\n");

    let (after_excluded_hash, _) = compute(raw_globs.clone(), &base_nodes);
    prop_assert_eq!(
        &base_hash,
        &after_excluded_hash,
        "mutating excluded, undeclared, or sibling-package files must not change task hash"
    );

    if let Some(relevant) = expected_paths.iter().next() {
        let root_file = ROOT_APP_FILES
            .iter()
            .find(|&&(pkg_rel, _)| pkg_rel == relevant)
            .map(|&(_, repo_rel)| repo_rel);
        let repo_rel = match root_file {
            Some(repo_rel) => repo_rel.to_string(),
            None => format!("packages/app/{relevant}"),
        };
        let original = if relevant == "package.json" {
            r#"{"name":"app","version":"1.0.0"}"#.to_string()
        } else if let Some(repo_rel) = root_file {
            format!("baseline:{repo_rel}:v1\n")
        } else {
            format!("baseline:{relevant}\n")
        };
        let mutated = if relevant == "package.json" {
            r#"{"name":"app","version":"9.9.9"}"#.to_string()
        } else {
            format!("mutated-relevant:{relevant}\n")
        };

        write_repo_file(&repo_root, &repo_rel, &mutated);
        let (after_relevant_hash, _) = compute(raw_globs.clone(), &base_nodes);
        prop_assert_ne!(
            &base_hash,
            &after_relevant_hash,
            "mutating declared input `{}` must change task hash",
            relevant
        );

        write_repo_file(&repo_root, &repo_rel, &original);
        let (restored_hash, _) = compute(raw_globs, &base_nodes);
        prop_assert_eq!(
            &base_hash,
            &restored_hash,
            "restoring declared input `{}` must reproduce baseline task hash",
            relevant
        );
    }

    Ok(())
}

fn run_declared_vs_excluded_files_property(cases: u32) {
    let rt = single_thread_runtime();
    let mut runner = TestRunner::new(proptest_config(cases));
    runner
        .run(&file_inputs_case_strategy(), |case| {
            check_declared_vs_excluded_files_invariants(&case, &rt)
        })
        .unwrap();
}

#[derive(Debug, Clone)]
struct GlobalAndInternalFilesCase {
    root_inclusions: Vec<String>,
    root_exclusions: Vec<String>,
    selected_pkgs: Vec<usize>,
    pkg_order: Vec<usize>,
}

const INTERNAL_PKGS: &[&str] = &[
    "packages/app",
    "packages/lib-a",
    "packages/lib-b",
    "packages/other",
];

fn global_and_internal_files_case_strategy() -> impl Strategy<Value = GlobalAndInternalFilesCase> {
    (
        unique_subset_strategy(ROOT_INCLUSION_GLOBS, 3),
        unique_subset_strategy(ROOT_EXCLUSION_GLOBS, 3),
        prop::collection::btree_set(0..INTERNAL_PKGS.len(), 0..=INTERNAL_PKGS.len())
            .prop_map(|s| s.into_iter().collect::<Vec<_>>()),
        permutation_strategy(INTERNAL_PKGS.len()),
    )
        .prop_map(
            |(root_inclusions, root_exclusions, selected_pkgs, pkg_order)| {
                GlobalAndInternalFilesCase {
                    root_inclusions,
                    root_exclusions,
                    selected_pkgs,
                    pkg_order,
                }
            },
        )
}

fn check_global_and_internal_files_invariants(
    case: &GlobalAndInternalFilesCase,
) -> Result<(), TestCaseError> {
    let tmp = tempdir().unwrap();
    let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
    let scm = SCM::Manual(FileHashMode::ContentOnly);
    let env = EnvironmentVariableMap::default();
    let repo_files = RepoFiles::new();

    for &file in ROOT_FILES {
        write_repo_file(&repo_root, file, &format!("root:{file}:v1\n"));
    }
    for &pkg in INTERNAL_PKGS {
        write_repo_file(
            &repo_root,
            &format!("{pkg}/src/index.ts"),
            &format!("{pkg}:v1\n"),
        );
    }

    let global_deps: Vec<String> = case
        .root_inclusions
        .iter()
        .chain(case.root_exclusions.iter())
        .cloned()
        .collect();
    let expected_root = oracle_selected_root_files(&case.root_inclusions, &case.root_exclusions);

    let collect_global_hash = || {
        let file_inputs = collect_global_file_hash_inputs(
            &repo_root,
            None,
            &[],
            &global_deps,
            &env,
            &[],
            &scm,
            &repo_files,
        )
        .unwrap();
        let keys: BTreeSet<String> = file_inputs
            .global_file_hash_map
            .keys()
            .map(|p| p.as_str().to_string())
            .collect();
        let hashes = GlobalInputs::collect(
            file_inputs,
            None,
            None,
            GLOBAL_CACHE_KEY.to_string(),
            GlobalConfig {
                root_engines: &BTreeMap::new(),
                env: &[],
                pass_through_env: None,
                env_mode: EnvMode::Strict,
                framework_inference: false,
                global_configuration: false,
            },
        )
        .calculate_global_hashes();
        (hashes, keys)
    };

    let (base_global, actual_root) = collect_global_hash();
    prop_assert_eq!(
        &actual_root,
        &expected_root,
        "global file deps must match independent oracle"
    );

    for &file in ROOT_FILES {
        if !expected_root.contains(file) {
            write_repo_file(&repo_root, file, &format!("root:{file}:unmatched\n"));
        }
    }
    let (after_unmatched_global, _) = collect_global_hash();
    prop_assert_eq!(
        &base_global,
        &after_unmatched_global,
        "mutating excluded/unmatched root files must not change global hash"
    );

    if let Some(matched) = expected_root.iter().next() {
        write_repo_file(&repo_root, matched, &format!("root:{matched}:v2\n"));
        let (after_matched_global, _) = collect_global_hash();
        prop_assert_ne!(
            &base_global,
            &after_matched_global,
            "mutating matched global dependency `{}` must change global hash",
            matched
        );
    }

    let dirs_owned: Vec<AnchoredSystemPathBuf> = case
        .selected_pkgs
        .iter()
        .map(|&i| AnchoredSystemPathBuf::try_from(INTERNAL_PKGS[i]).unwrap())
        .collect();
    let dir_refs: Vec<&AnchoredSystemPath> = dirs_owned.iter().map(|d| &**d).collect();
    let base_internal = get_internal_deps_hash(&scm, &repo_root, dir_refs.clone()).unwrap();

    if dirs_owned.is_empty() {
        prop_assert_eq!(base_internal, "");
    } else {
        assert_valid_cache_key("internal_deps.base", &base_internal)?;
        let perm_dirs = apply_permutation(&dirs_owned, &case.pkg_order);
        let perm_refs: Vec<&AnchoredSystemPath> = perm_dirs.iter().map(|d| &**d).collect();
        let perm_internal = get_internal_deps_hash(&scm, &repo_root, perm_refs).unwrap();
        prop_assert_eq!(
            &base_internal,
            &perm_internal,
            "get_internal_deps_hash must be invariant to package directory order"
        );

        for (idx, &pkg) in INTERNAL_PKGS.iter().enumerate() {
            if !case.selected_pkgs.contains(&idx) {
                write_repo_file(
                    &repo_root,
                    &format!("{pkg}/src/index.ts"),
                    &format!("{pkg}:unrelated\n"),
                );
            }
        }
        let after_unrelated_internal =
            get_internal_deps_hash(&scm, &repo_root, dir_refs.clone()).unwrap();
        prop_assert_eq!(
            &base_internal,
            &after_unrelated_internal,
            "mutating unselected package must not change internal deps hash"
        );

        let target_pkg = INTERNAL_PKGS[case.selected_pkgs[0]];
        write_repo_file(
            &repo_root,
            &format!("{target_pkg}/src/index.ts"),
            &format!("{target_pkg}:v2\n"),
        );
        let after_relevant_internal = get_internal_deps_hash(&scm, &repo_root, dir_refs).unwrap();
        prop_assert_ne!(
            &base_internal,
            &after_relevant_internal,
            "mutating selected internal dependency package must change internal deps hash"
        );
    }

    Ok(())
}

fn run_global_and_internal_files_property(cases: u32) {
    let mut runner = TestRunner::new(proptest_config(cases));
    runner
        .run(&global_and_internal_files_case_strategy(), |case| {
            check_global_and_internal_files_invariants(&case)
        })
        .unwrap();
}

const DAG_TASKS: &[(&str, &str)] = &[
    ("lib-a", "build"),
    ("lib-b", "build"),
    ("app", "codegen"),
    ("app", "build"),
    ("other", "build"),
];

#[derive(Debug, Clone)]
struct DagCase {
    node_count: usize,
    edges: Vec<(usize, usize)>,
    node_order: Vec<usize>,
    edge_order: Vec<usize>,
    mutated_node: usize,
}

fn dag_case_strategy() -> impl Strategy<Value = DagCase> {
    (2..=DAG_TASKS.len()).prop_flat_map(|node_count| {
        // Strict upper-triangular edges (dependent > dependency) guarantee a DAG.
        let mut possible_edges = Vec::new();
        for dependent in 0..node_count {
            for dependency in 0..dependent {
                possible_edges.push((dependent, dependency));
            }
        }
        let max_edges = possible_edges.len();
        let edge_strategy = prop::collection::vec(any::<bool>(), max_edges).prop_map(move |mask| {
            possible_edges
                .iter()
                .zip(mask)
                .filter_map(|(&edge, keep)| keep.then_some(edge))
                .collect::<Vec<_>>()
        });
        (
            Just(node_count),
            edge_strategy,
            permutation_strategy(node_count),
            permutation_strategy(max_edges),
            0..node_count,
        )
            .prop_map(
                |(node_count, edges, node_order, edge_order, mutated_node)| DagCase {
                    node_count,
                    edges,
                    node_order,
                    edge_order,
                    mutated_node,
                },
            )
    })
}

fn oracle_transitive_dependents(
    node_count: usize,
    edges: &[(usize, usize)],
    source: usize,
) -> BTreeSet<usize> {
    let mut dependents = BTreeSet::from([source]);
    let mut changed = true;
    while changed {
        changed = false;
        for &(dependent, dependency) in edges {
            if dependent < node_count
                && dependency < node_count
                && dependents.contains(&dependency)
                && dependents.insert(dependent)
            {
                changed = true;
            }
        }
    }
    dependents
}

fn check_hash_plan_dag_invariants(
    case: &DagCase,
    repo_root: &AbsoluteSystemPathBuf,
    graph: &PackageGraph,
) -> Result<(), TestCaseError> {
    let task_ids: Vec<TaskId<'static>> = DAG_TASKS[..case.node_count]
        .iter()
        .map(|&(pkg, task)| TaskId::new(pkg, task).into_owned())
        .collect();
    let env = EnvironmentVariableMap::default();
    let scm = SCM::Manual(FileHashMode::ContentOnly);
    let telemetry = GenericEventBuilder::new(turborepo_telemetry::Telemetry::disabled());

    let run_plan = |node_indices: &[usize],
                    edges: &[(usize, usize)],
                    file_seeds: &[u8]|
     -> (BTreeMap<usize, String>, Vec<TaskId<'static>>) {
        let mut engine: TaskGraph<Building, TaskDefinition> = TaskGraph::new();
        let mut idx_map = HashMap::new();
        for &i in node_indices {
            let idx = engine.get_index(&task_ids[i]);
            engine.add_definition(task_ids[i].clone(), TaskDefinition::default());
            idx_map.insert(i, idx);
        }
        for &(dependent, dependency) in edges {
            engine
                .task_graph_mut()
                .add_edge(idx_map[&dependent], idx_map[&dependency], ());
        }
        let engine = engine.seal();

        let mut hashes = HashMap::new();
        for (i, id) in task_ids.iter().enumerate() {
            let fh = FileHashes(vec![(
                RelativeUnixPathBuf::new("src/index.ts").unwrap(),
                make_oid(file_seeds[i]),
            )]);
            hashes.insert(id.clone(), fh.hash());
        }
        let hasher = TaskHasher::new(
            PackageInputsHashes {
                hashes,
                expanded_hashes: HashMap::new(),
            },
            HashConfig {
                single_package: true,
                ..HashConfig::default()
            },
            &env,
            &crate::global_hash::TEST_GLOBAL_HASHES,
            repo_root,
            EnvironmentVariableMap::default(),
            &[],
        );
        let plan = HashPlan::new(hasher, graph, &scm, EnvMode::Strict);
        let computed = plan.compute(&engine, &telemetry, false).unwrap();
        let order = computed.order().to_vec();
        let mut out = BTreeMap::new();
        for (i, id) in task_ids.iter().enumerate() {
            let PrecomputedTask::Ready(facts) = computed.get(id).unwrap() else {
                panic!("eager DAG task must be Ready");
            };
            out.insert(i, facts.hash.clone());
        }
        (out, order)
    };

    let base_nodes: Vec<usize> = (0..case.node_count).collect();
    let base_seeds: Vec<u8> = (0..case.node_count).map(|i| (i as u8) + 1).collect();
    let (base_hashes, base_order) = run_plan(&base_nodes, &case.edges, &base_seeds);

    prop_assert_eq!(base_order.len(), case.node_count);
    for (i, hash) in &base_hashes {
        assert_valid_cache_key(&format!("dag.node.{i}"), hash)?;
    }

    let pos: HashMap<&TaskId<'static>, usize> = base_order
        .iter()
        .enumerate()
        .map(|(idx, id)| (id, idx))
        .collect();
    for &(dependent, dependency) in &case.edges {
        prop_assert!(
            pos[&task_ids[dependency]] < pos[&task_ids[dependent]],
            "HashPlan must hash dependency before dependent"
        );
    }

    let perm_nodes = apply_permutation(&base_nodes, &case.node_order);
    let perm_edges = apply_permutation(&case.edges, &case.edge_order);
    let (perm_hashes, _) = run_plan(&perm_nodes, &perm_edges, &base_seeds);
    prop_assert_eq!(
        &base_hashes,
        &perm_hashes,
        "HashPlan hashes must be invariant to DAG node/edge insertion order"
    );

    let mut mutated_seeds = base_seeds.clone();
    mutated_seeds[case.mutated_node] = mutated_seeds[case.mutated_node].wrapping_add(100);
    let (mutated_hashes, _) = run_plan(&base_nodes, &case.edges, &mutated_seeds);
    let affected = oracle_transitive_dependents(case.node_count, &case.edges, case.mutated_node);

    for i in 0..case.node_count {
        if affected.contains(&i) {
            prop_assert_ne!(
                &base_hashes[&i],
                &mutated_hashes[&i],
                "transitive dependent task {} must invalidate when node {} changes",
                i,
                case.mutated_node
            );
        } else {
            prop_assert_eq!(
                &base_hashes[&i],
                &mutated_hashes[&i],
                "unrelated task {} must not invalidate when node {} changes",
                i,
                case.mutated_node
            );
        }
    }

    Ok(())
}

fn run_hash_plan_dag_property(cases: u32) {
    let tmp = tempdir().unwrap();
    let repo_root = AbsoluteSystemPathBuf::try_from(tmp.path()).unwrap();
    let rt = single_thread_runtime();
    let graph = build_static_graph(&rt, &repo_root);

    let mut runner = TestRunner::new(proptest_config(cases));
    runner
        .run(&dag_case_strategy(), |case| {
            check_hash_plan_dag_invariants(&case, &repo_root, &graph)
        })
        .unwrap();
}

#[test]
fn prop_global_hash_map_order_and_relevance() {
    run_global_hash_property(DEFAULT_IN_MEMORY_CASES);
}

#[test]
fn prop_task_env_map_order_and_relevance() {
    run_task_env_property(DEFAULT_IN_MEMORY_CASES);
}

#[test]
fn prop_task_dependencies_and_external_deps() {
    run_dependency_property(DEFAULT_IN_MEMORY_CASES);
}

#[test]
fn prop_order_sensitive_arguments() {
    run_order_sensitive_args_property(DEFAULT_IN_MEMORY_CASES);
}

#[test]
fn prop_combine_file_hashes_order_and_precedence() {
    run_combine_file_hashes_property(DEFAULT_IN_MEMORY_CASES);
}

#[test]
fn prop_declared_vs_excluded_file_changes() {
    run_declared_vs_excluded_files_property(DEFAULT_FS_CASES);
}

#[test]
fn prop_global_file_deps_and_internal_deps() {
    run_global_and_internal_files_property(DEFAULT_FS_CASES);
}

#[test]
fn prop_hash_plan_dag_order_and_propagation() {
    run_hash_plan_dag_property(DEFAULT_IN_MEMORY_CASES);
}

#[test]
#[ignore = "extended generated exploration; run with --ignored"]
fn prop_global_hash_map_order_and_relevance_extended() {
    run_global_hash_property(EXTENDED_IN_MEMORY_CASES);
}

#[test]
#[ignore = "extended generated exploration; run with --ignored"]
fn prop_task_env_map_order_and_relevance_extended() {
    run_task_env_property(EXTENDED_IN_MEMORY_CASES);
}

#[test]
#[ignore = "extended generated exploration; run with --ignored"]
fn prop_task_dependencies_and_external_deps_extended() {
    run_dependency_property(EXTENDED_IN_MEMORY_CASES);
}

#[test]
#[ignore = "extended generated exploration; run with --ignored"]
fn prop_order_sensitive_arguments_extended() {
    run_order_sensitive_args_property(EXTENDED_IN_MEMORY_CASES);
}

#[test]
#[ignore = "extended generated exploration; run with --ignored"]
fn prop_combine_file_hashes_order_and_precedence_extended() {
    run_combine_file_hashes_property(EXTENDED_IN_MEMORY_CASES);
}

#[test]
#[ignore = "extended generated exploration; run with --ignored"]
fn prop_declared_vs_excluded_file_changes_extended() {
    run_declared_vs_excluded_files_property(EXTENDED_FS_CASES);
}

#[test]
#[ignore = "extended generated exploration; run with --ignored"]
fn prop_global_file_deps_and_internal_deps_extended() {
    run_global_and_internal_files_property(EXTENDED_FS_CASES);
}

#[test]
#[ignore = "extended generated exploration; run with --ignored"]
fn prop_hash_plan_dag_order_and_propagation_extended() {
    run_hash_plan_dag_property(EXTENDED_IN_MEMORY_CASES);
}
