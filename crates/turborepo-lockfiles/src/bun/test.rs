use std::str::FromStr;

use pretty_assertions::assert_eq;
use serde_json::json;

use super::*;
use crate::Lockfile;

#[test]
fn test_global_change_version_mismatch() {
    let v0_contents = serde_json::to_string(&json!({
        "lockfileVersion": 0,
        "workspaces": {
            "": {
                "name": "test",
            }
        },
        "packages": {}
    }))
    .unwrap();

    let v1_contents = serde_json::to_string(&json!({
        "lockfileVersion": 1,
        "workspaces": {
            "": {
                "name": "test",
            }
        },
        "packages": {}
    }))
    .unwrap();

    let v0_lockfile = BunLockfile::from_str(&v0_contents).unwrap();
    let v1_lockfile = BunLockfile::from_str(&v1_contents).unwrap();

    // Version change should be detected
    assert!(v0_lockfile.global_change(&v1_lockfile));

    // Same version should not be a global change
    assert!(!v0_lockfile.global_change(&v0_lockfile));
    assert!(!v1_lockfile.global_change(&v1_lockfile));
}

#[test]
fn test_bun_global_change_parses_contents() {
    let v0_contents = serde_json::to_string(&json!({
        "lockfileVersion": 0,
        "workspaces": {
            "": {
                "name": "test",
            }
        },
        "packages": {}
    }))
    .unwrap();

    let v1_contents = serde_json::to_string(&json!({
        "lockfileVersion": 1,
        "workspaces": {
            "": {
                "name": "test",
            }
        },
        "packages": {}
    }))
    .unwrap();

    let v0 = BunLockfile::from_bytes(v0_contents.as_bytes()).unwrap();
    let v1 = BunLockfile::from_bytes(v1_contents.as_bytes()).unwrap();
    assert!(v0.global_change(&v1));
    assert!(!v0.global_change(&v0));
    assert!(!v1.global_change(&v1));
}

#[test]
fn test_new_fields_parsing() {
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 1,
        "workspaces": {
            "": {
                "name": "test",
                "dependencies": {
                    "foo": "^1.0.0"
                }
            }
        },
        "packages": {
            "foo": ["foo@1.0.0", {}, "sha512-hello"]
        },
        "overrides": {
            "foo": "1.0.0"
        },
        "catalog": {
            "react": "^18.0.0"
        },
        "catalogs": {
            "frontend": {
                "react": "^18.0.0",
                "next": "^14.0.0"
            }
        }
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();

    // Check that new fields are parsed
    assert_eq!(lockfile.data.overrides.len(), 1);
    assert_eq!(
        lockfile.data.overrides.get("foo"),
        Some(&OverrideValue::Version("1.0.0".to_string()))
    );

    assert_eq!(lockfile.data.catalog.len(), 1);
    assert_eq!(
        lockfile.data.catalog.get("react"),
        Some(&"^18.0.0".to_string())
    );

    assert_eq!(lockfile.data.catalogs.len(), 1);
    let frontend_catalog = lockfile.data.catalogs.get("frontend").unwrap();
    assert_eq!(frontend_catalog.len(), 2);
    assert_eq!(frontend_catalog.get("react"), Some(&"^18.0.0".to_string()));
    assert_eq!(frontend_catalog.get("next"), Some(&"^14.0.0".to_string()));
}

#[test]
fn test_failure_if_mismatched_keys() {
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 0,
        "workspaces": {
            "": {
                "name": "test",
                "dependencies": {
                    "foo": "^1.0.0",
                    "bar": "^1.0.0",
                }
            }
        },
        "packages": {
            "bar": ["bar@1.0.0", { "dependencies": { "shared": "^1.0.0" } }, "sha512-goodbye"],
            "bar/shared": ["shared@1.0.0", {}, "sha512-bar"],
            "foo": ["foo@1.0.0", { "dependencies": { "shared": "^1.0.0" } }, "sha512-hello"],
            "foo/shared": ["shared@1.0.0", { }, "sha512-foo"],
        }
    }))
    .unwrap();
    let lockfile = BunLockfile::from_str(&contents);
    assert!(lockfile.is_err(), "matching packages have differing shas");
}

#[test]
fn test_override_functionality_no_override() {
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 0,
        "workspaces": {
            "": {
                "name": "test",
                "dependencies": {
                    "bar": "^1.0.0"
                }
            }
        },
        "packages": {
            "bar": ["bar@1.0.0", {}, "sha512-original"]
        },
        "overrides": {
            "foo": "2.0.0"
        }
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();

    // Resolve bar - should get original version since no override exists for bar
    let result = lockfile
        .resolve_package("", "bar", "^1.0.0")
        .unwrap()
        .unwrap();

    // Should resolve to original version (no override)
    assert_eq!(result.key, "bar@1.0.0");
    assert_eq!(result.version, "1.0.0");
}

#[test]
fn test_override_resolves_lower_version() {
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 0,
        "workspaces": {
            "": {
                "name": "test",
                "dependencies": {
                    "parent": "^1.0.0"
                }
            }
        },
        "packages": {
            "parent": ["parent@1.0.0", "", {
                "dependencies": {
                    "dep": "1.5.0"
                }
            }, "sha512-parent"],
            "dep": ["dep@1.4.0", "", {}, "sha512-dep"]
        },
        "overrides": {
            "dep": "1.4.0"
        }
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();

    let result = lockfile.resolve_package("", "dep", "1.5.0").unwrap();

    assert!(
        result.is_some(),
        "Override to lower version (1.4.0) must still resolve even though 1.4.0 does not satisfy \
         ^1.5.0"
    );
    let pkg = result.unwrap();
    assert_eq!(pkg.key, "dep@1.4.0");
    assert_eq!(pkg.version, "1.4.0");
}

#[test]
fn test_override_lower_version_in_transitive_closure() {
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 0,
        "workspaces": {
            "": {
                "name": "test",
                "dependencies": {
                    "parent": "^1.0.0"
                }
            }
        },
        "packages": {
            "parent": ["parent@1.0.0", "", {
                "dependencies": {
                    "dep": "1.5.0"
                }
            }, "sha512-parent"],
            "dep": ["dep@1.4.0", "", {}, "sha512-dep"]
        },
        "overrides": {
            "dep": "1.4.0"
        }
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();

    let unresolved_deps: std::collections::BTreeMap<String, String> =
        [("parent".to_string(), "^1.0.0".to_string())]
            .into_iter()
            .collect();
    let closure = crate::transitive_closure(&lockfile, "", unresolved_deps, false).unwrap();

    let dep_keys: Vec<String> = closure.iter().map(|p| p.key.clone()).collect();
    assert!(
        dep_keys.contains(&"dep@1.4.0".to_string()),
        "Overridden dep@1.4.0 must be in transitive closure even though parent declares \
         dep@1.5.0. Got: {:?}",
        dep_keys
    );
}

#[test]
fn test_subgraph_filters_overrides() {
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 0,
        "workspaces": {
            "": {
                "name": "test",
                "dependencies": {
                    "foo": "^1.0.0",
                    "bar": "^1.0.0"
                }
            },
            "apps/web": {
                "name": "web",
                "dependencies": {
                    "foo": "^1.0.0"
                }
            }
        },
        "packages": {
            "foo": ["foo@1.0.0", {}, "sha512-foo"],
            "bar": ["bar@1.0.0", {}, "sha512-bar"]
        },
        "overrides": {
            "foo": "2.0.0",
            "bar": "2.0.0",
            "unused": "1.0.0"
        }
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();

    // Create subgraph with only foo package
    let subgraph = lockfile
        .subgraph(&["apps/web".into()], &["foo@1.0.0".into()])
        .unwrap();
    let subgraph_data = subgraph.lockfile().unwrap();

    // All overrides are preserved to stay in sync with the root
    // package.json that turbo prune copies as-is
    assert_eq!(subgraph_data.overrides.len(), 3);
    assert!(subgraph_data.overrides.contains_key("foo"));
    assert!(subgraph_data.overrides.contains_key("bar"));
    assert!(subgraph_data.overrides.contains_key("unused"));

    // Check that workspaces are correct
    assert_eq!(subgraph_data.workspaces.len(), 2);
    assert!(subgraph_data.workspaces.contains_key(""));
    assert!(subgraph_data.workspaces.contains_key("apps/web"));

    // Check that packages are correct
    assert_eq!(subgraph_data.packages.len(), 1);
    assert!(subgraph_data.packages.contains_key("foo"));
    assert!(!subgraph_data.packages.contains_key("bar"));
}

#[test]
fn test_override_with_patches() {
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 0,
        "workspaces": {
            "": {
                "name": "test",
                "dependencies": {
                    "lodash": "^4.17.20"
                }
            }
        },
        "packages": {
            "lodash": ["lodash@4.17.20", {}, "sha512-original"],
            "lodash-override": ["lodash@4.17.21", {}, "sha512-override"]
        },
        "overrides": {
            "lodash": "4.17.21"
        },
        "patchedDependencies": {
            "lodash@4.17.21": "patches/lodash@4.17.21.patch"
        }
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();

    // Resolve lodash - should get override version with patch
    let result = lockfile
        .resolve_package("", "lodash", "^4.17.20")
        .unwrap()
        .unwrap();

    // Should resolve to overridden version with patch
    assert_eq!(result.key, "lodash@4.17.21");
    assert_eq!(result.version, "4.17.21+patches/lodash@4.17.21.patch");
}

#[test]
fn test_catalog_with_overrides() {
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 0,
        "workspaces": {
            "": {
                "name": "test",
                "dependencies": {
                    "react": "catalog:"
                }
            }
        },
        "packages": {
            "react": ["react@18.2.0", {}, "sha512-react18"],
            "react-override": ["react@19.0.0", {}, "sha512-react19"]
        },
        "catalog": {
            "react": "^18.2.0"
        },
        "overrides": {
            "react": "19.0.0"
        }
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();

    // Resolve react - should get override version instead of catalog version
    let result = lockfile
        .resolve_package("", "react", "catalog:")
        .unwrap()
        .unwrap();

    // Should resolve to overridden version
    assert_eq!(result.key, "react@19.0.0");
    assert_eq!(result.version, "19.0.0");
}

#[test]
fn test_optional_dependencies_not_in_lockfile() {
    // Test that optional dependencies that are not present in the lockfile
    // don't cause errors when calculating transitive closures
    let lockfile_content = r#"{
            "lockfileVersion": 1,
            "workspaces": {
                "": {
                    "name": "test-app",
                    "dependencies": {
                        "@emnapi/runtime": "^1.0.0"
                    }
                }
            },
            "packages": {
                "@emnapi/runtime": [
                    "@emnapi/runtime@1.5.0",
                    "",
                    {
                        "dependencies": {
                            "tslib": "^2.4.0"
                        },
                        "optionalDependencies": {
                            "@emnapi/wasi-threads": "^1.0.0"
                        }
                    },
                    "sha512"
                ],
                "tslib": [
                    "tslib@2.8.1",
                    "",
                    {},
                    "sha512"
                ]
            }
        }"#;

    let lockfile = BunLockfile::from_str(lockfile_content).unwrap();

    // This should not error even though @emnapi/wasi-threads is not in the packages
    let deps = lockfile
        .all_dependencies("@emnapi/runtime@1.5.0")
        .unwrap()
        .unwrap();

    // Should only contain tslib, not @emnapi/wasi-threads
    assert_eq!(deps.len(), 1);
    let keys: Vec<_> = deps.keys().collect();
    assert_eq!(keys.len(), 1);
    assert!(keys[0].contains("tslib"));
    assert!(!deps.values().any(|v| v.contains("@emnapi/wasi-threads")));
}

#[test]
fn test_integration_v1_catalog_override_patch_combined() {
    // Test combining V1 format, catalogs, overrides, and patches
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 1,
        "workspaces": {
            "": {
                "name": "integration-test",
                "dependencies": {
                    "react": "catalog:ui",
                    "lodash": "catalog:"
                }
            },
            "packages/ui": {
                "name": "@repo/ui",
                "version": "1.0.0",
                "dependencies": {
                    "@repo/utils": "packages/utils",
                    "react": "catalog:ui"
                }
            },
            "packages/utils": {
                "name": "@repo/utils",
                "version": "2.0.0",
                "dependencies": {
                    "lodash": "catalog:"
                }
            }
        },
        "packages": {
            "react": ["react@18.0.0", {}, "sha512-react18"],
            "react-19": ["react@19.0.0", {}, "sha512-react19"],
            "lodash": ["lodash@4.17.20", {}, "sha512-lodash420"],
            "lodash-patched": ["lodash@4.17.21", {}, "sha512-lodash421"]
        },
        "catalog": {
            "lodash": "^4.17.20"
        },
        "catalogs": {
            "ui": {
                "react": "^18.0.0"
            }
        },
        "overrides": {
            "lodash": "4.17.21"
        },
        "patchedDependencies": {
            "lodash@4.17.21": "patches/lodash-security.patch"
        }
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();

    // Test catalog resolution with override
    let lodash_result = lockfile
        .resolve_package("", "lodash", "catalog:")
        .unwrap()
        .unwrap();
    // Should resolve catalog to 4.17.20, then override to 4.17.21, then apply patch
    assert_eq!(lodash_result.key, "lodash@4.17.21");
    assert_eq!(
        lodash_result.version,
        "4.17.21+patches/lodash-security.patch"
    );

    // Test V1 workspace dependency from packages/ui to packages/utils
    let utils_result = lockfile
        .resolve_package("packages/ui", "@repo/utils", "packages/utils")
        .unwrap()
        .unwrap();
    assert_eq!(utils_result.key, "@repo/utils@2.0.0");
    assert_eq!(utils_result.version, "2.0.0");

    // Test catalog resolution from named catalog
    let react_result = lockfile
        .resolve_package("packages/ui", "react", "catalog:ui")
        .unwrap()
        .unwrap();
    assert_eq!(react_result.key, "react@18.0.0");
    assert_eq!(react_result.version, "18.0.0");

    // Verify all fields are preserved
    assert_eq!(lockfile.data.lockfile_version, 1);
    assert_eq!(lockfile.data.overrides.len(), 1);
    assert_eq!(lockfile.data.catalog.len(), 1);
    assert_eq!(lockfile.data.catalogs.len(), 1);
    assert_eq!(lockfile.data.patched_dependencies.len(), 1);
}

#[test]
fn test_integration_complex_subgraph_filtering() {
    // Test subgraph filtering with all features enabled
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 1,
        "workspaces": {
            "": {
                "name": "complex-monorepo"
            },
            "apps/web": {
                "name": "web",
                "version": "1.0.0",
                "dependencies": {
                    "@repo/ui": "packages/ui",
                    "react": "catalog:frontend"
                }
            },
            "apps/api": {
                "name": "api",
                "version": "1.0.0",
                "dependencies": {
                    "@repo/shared": "packages/shared",
                    "express": "^4.18.0"
                }
            },
            "packages/ui": {
                "name": "@repo/ui",
                "version": "0.1.0",
                "dependencies": {
                    "@repo/shared": "packages/shared",
                    "react": "catalog:frontend"
                }
            },
            "packages/shared": {
                "name": "@repo/shared",
                "version": "0.2.0",
                "dependencies": {
                    "lodash": "catalog:"
                }
            }
        },
        "packages": {
            "react": ["react@18.0.0", {}, "sha512-react"],
            "react-19": ["react@19.0.0", {}, "sha512-react19"],
            "lodash": ["lodash@4.17.20", {}, "sha512-lodash"],
            "lodash-override": ["lodash@4.17.21", {}, "sha512-lodash21"],
            "express": ["express@4.18.0", {}, "sha512-express"]
        },
        "catalog": {
            "lodash": "^4.17.20"
        },
        "catalogs": {
            "frontend": {
                "react": "^18.0.0"
            }
        },
        "overrides": {
            "lodash": "4.17.21",
            "react": "19.0.0",
            "express": "4.18.0"
        },
        "patchedDependencies": {
            "lodash@4.17.21": "patches/lodash.patch",
            "express@4.18.0": "patches/express.patch"
        }
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();

    // Create subgraph for web app only
    let subgraph = lockfile
        .subgraph(
            &[
                "apps/web".into(),
                "packages/ui".into(),
                "packages/shared".into(),
            ],
            &["react@19.0.0".into(), "lodash@4.17.21".into()],
        )
        .unwrap();
    let subgraph_data = subgraph.lockfile().unwrap();

    // Verify workspace filtering
    assert_eq!(subgraph_data.workspaces.len(), 4); // root + 3 specified
    assert!(subgraph_data.workspaces.contains_key(""));
    assert!(subgraph_data.workspaces.contains_key("apps/web"));
    assert!(subgraph_data.workspaces.contains_key("packages/ui"));
    assert!(subgraph_data.workspaces.contains_key("packages/shared"));
    assert!(!subgraph_data.workspaces.contains_key("apps/api"));

    // Verify package filtering. The requested react@19.0.0 and lodash@4.17.21
    // resolutions only exist under alias-style keys ("react-19",
    // "lodash-override") that no surviving package references by name, so the
    // final sweep drops them the same way bun's clean pass would. In a real
    // bun lockfile, overridden dependencies are keyed under the dependency
    // name and survive pruning.
    assert_eq!(subgraph_data.packages.len(), 0);
    assert!(!subgraph_data.packages.contains_key("express"));

    // All overrides are preserved to stay in sync with root package.json
    assert_eq!(subgraph_data.overrides.len(), 3);
    assert!(subgraph_data.overrides.contains_key("react"));
    assert!(subgraph_data.overrides.contains_key("lodash"));
    assert!(subgraph_data.overrides.contains_key("express"));

    // Verify patches filtering
    assert_eq!(subgraph_data.patched_dependencies.len(), 1);
    assert!(
        subgraph_data
            .patched_dependencies
            .contains_key("lodash@4.17.21")
    );
    assert!(
        !subgraph_data
            .patched_dependencies
            .contains_key("express@4.18.0")
    );

    // Verify catalogs are preserved (they're kept for potential references)
    assert_eq!(subgraph_data.catalog.len(), 1);
    assert_eq!(subgraph_data.catalogs.len(), 1);
}

#[test]
fn test_subgraph_includes_transitive_dependencies() {
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 1,
        "workspaces": {
            "": {
                "name": "test-root"
            },
            "apps/acme-client": {
                "name": "acme-client",
                "version": "0.0.1",
                "dependencies": {
                    "@hookform/resolvers": "^5.0.1"
                }
            }
        },
        "packages": {
            "@hookform/resolvers": ["@hookform/resolvers@5.2.2", "", {
                "dependencies": {
                    "@standard-schema/utils": "^0.3.0"
                },
                "peerDependencies": {
                    "react-hook-form": "^7.55.0"
                }
            }, "sha512-test"],
            "@standard-schema/utils": ["@standard-schema/utils@0.3.0", "", {}, "sha512-test2"],
            "react-hook-form": ["react-hook-form@7.62.0", "", {}, "sha512-test3"]
        }
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();

    // Simulate what turbo prune would call: Get transitive closure first
    let unresolved_deps: std::collections::BTreeMap<String, String> =
        [("@hookform/resolvers".to_string(), "^5.0.1".to_string())]
            .into_iter()
            .collect();
    let closure =
        crate::transitive_closure(&lockfile, "apps/acme-client", unresolved_deps, false).unwrap();

    // Convert closure to idents
    let package_idents: Vec<String> = closure.iter().map(|pkg| pkg.key.clone()).collect();

    // Create subgraph with the transitive closure
    let subgraph = lockfile
        .subgraph(&["apps/acme-client".into()], &package_idents)
        .unwrap();
    let subgraph_data = subgraph.lockfile().unwrap();

    // Verify @hookform/resolvers is included
    assert!(
        subgraph_data
            .packages
            .values()
            .any(|entry| entry.ident == "@hookform/resolvers@5.2.2"),
        "@hookform/resolvers should be in subgraph"
    );

    // Verify @standard-schema/utils is included (transitive dependency)
    assert!(
        subgraph_data
            .packages
            .values()
            .any(|entry| entry.ident == "@standard-schema/utils@0.3.0"),
        "@standard-schema/utils should be in subgraph as transitive dependency"
    );

    // Verify peer dependency is also included
    assert!(
        subgraph_data
            .packages
            .values()
            .any(|entry| entry.ident == "react-hook-form@7.62.0"),
        "react-hook-form should be in subgraph as peer dependency"
    );
}

/// Test that pruning a lockfile with GitHub dependencies doesn't corrupt
/// the format. GitHub packages should have 3 elements: [ident, info,
/// checksum] NOT 4 elements with an empty registry: [ident, "", info,
/// checksum]
#[test]
fn test_prune_github_package_format() {
    let lockfile_json = json!({
        "lockfileVersion": 1,
        "workspaces": {
            "": {
                "name": "root",
            },
            "packages/a": {
                "name": "pkg-a",
                "dependencies": {
                    "some-lib": "github:user/repo#abc123",
                },
            },
        },
        "packages": {
            "some-lib": [
                "some-lib@github:user/repo#abc123",
                { "dependencies": {} },
                "abc123"
            ],
        },
    });

    let lockfile = BunLockfile::from_str(&lockfile_json.to_string()).unwrap();
    let subgraph = lockfile
        .subgraph(
            &["packages/a".into()],
            &["some-lib@github:user/repo#abc123".into()],
        )
        .unwrap();

    let encoded = String::from_utf8(subgraph.encode().unwrap()).unwrap();

    // Verify the GitHub package has exactly 3 elements (no empty string registry)
    // The output should contain the ident followed directly by the info object
    assert!(
        !encoded.contains(r#"["some-lib@github:user/repo#abc123", "", {"#),
        "GitHub package should NOT have empty string registry field"
    );
    assert!(
        encoded.contains(r#""some-lib": ["some-lib@github:user/repo#abc123", {"#),
        "GitHub package should have ident followed directly by info object"
    );
}

/// Test that metadata sections are preserved through encode round-trip.
/// Bun expects configVersion, trustedDependencies, overrides, and catalogs.
#[test]
fn test_encode_preserves_metadata_sections() {
    let lockfile_json = json!({
        "lockfileVersion": 1,
        "configVersion": 1,
        "workspaces": {
            "": {
                "name": "test",
            },
        },
        "trustedDependencies": ["esbuild", "sharp"],
        "overrides": {
            "lodash": "4.17.21",
        },
        "catalog": {
            "react": "^18.0.0",
        },
        "packages": {},
    });

    let lockfile = BunLockfile::from_str(&lockfile_json.to_string()).unwrap();
    let encoded = String::from_utf8(lockfile.encode().unwrap()).unwrap();

    // Verify configVersion is present
    assert!(
        encoded.contains(r#""configVersion": 1"#),
        "configVersion should be preserved in encoded output"
    );

    // Verify trustedDependencies section is present with its contents
    assert!(
        encoded.contains(r#""trustedDependencies""#),
        "trustedDependencies section should be present"
    );
    assert!(
        encoded.contains(r#""esbuild""#),
        "trustedDependencies should contain esbuild"
    );
    assert!(
        encoded.contains(r#""sharp""#),
        "trustedDependencies should contain sharp"
    );

    // Verify overrides section is present with its contents
    assert!(
        encoded.contains(r#""overrides""#),
        "overrides section should be present"
    );
    assert!(
        encoded.contains(r#""lodash""#),
        "overrides should contain lodash"
    );

    // Verify catalog section is present with its contents
    assert!(
        encoded.contains(r#""catalog""#),
        "catalog section should be present"
    );
    assert!(
        encoded.contains(r#""react""#),
        "catalog should contain react"
    );
}

/// Test that optionalPeers arrays use compact format without trailing
/// commas. Bun expects: ["react", "vue"] NOT [ "react", "vue", ]
#[test]
fn test_optional_peers_compact_format() {
    let lockfile_json = json!({
        "lockfileVersion": 1,
        "workspaces": {
            "": {
                "name": "test",
            },
        },
        "packages": {
            "some-pkg": [
                "some-pkg@1.0.0",
                "",
                {
                    "peerDependencies": {
                        "react": "^18.0.0",
                        "vue": "^3.0.0",
                    },
                    "optionalPeers": ["react", "vue"],
                },
                "sha512-abc"
            ],
        },
    });

    let lockfile = BunLockfile::from_str(&lockfile_json.to_string()).unwrap();
    let encoded = String::from_utf8(lockfile.encode().unwrap()).unwrap();

    // Verify optionalPeers uses compact format without leading/trailing spaces or
    // commas The array should be formatted as ["react", "vue"] or ["vue",
    // "react"] NOT as [ "react", "vue", ] or similar
    assert!(
        !encoded.contains(r#"[ ""#),
        "optionalPeers array should NOT have leading space after opening bracket"
    );
    assert!(
        !encoded.contains(r#", ]"#),
        "optionalPeers array should NOT have trailing comma before closing bracket"
    );

    // Verify the optionalPeers field exists and has content
    assert!(
        encoded.contains(r#""optionalPeers""#),
        "optionalPeers field should be present"
    );
}

/// Test that named catalogs (catalogs field) are preserved through encode.
/// This tests the plural "catalogs" field, not the singular "catalog"
/// field.
#[test]
fn test_encode_preserves_named_catalogs() {
    let lockfile_json = json!({
        "lockfileVersion": 1,
        "workspaces": {
            "": {
                "name": "test",
            },
        },
        "catalog": {
            "lodash": "^4.17.0",
        },
        "catalogs": {
            "frontend": {
                "react": "^18.0.0",
                "vue": "^3.0.0",
            },
            "backend": {
                "express": "^4.18.0",
            },
        },
        "packages": {},
    });

    let lockfile = BunLockfile::from_str(&lockfile_json.to_string()).unwrap();
    let encoded = String::from_utf8(lockfile.encode().unwrap()).unwrap();

    // Verify default catalog is present
    assert!(
        encoded.contains(r#""catalog""#),
        "default catalog section should be present"
    );
    assert!(
        encoded.contains(r#""lodash""#),
        "default catalog should contain lodash"
    );

    // Verify named catalogs section is present
    assert!(
        encoded.contains(r#""catalogs""#),
        "named catalogs section should be present"
    );

    // Verify frontend catalog entries
    assert!(
        encoded.contains(r#""frontend""#),
        "frontend catalog should be present"
    );
    assert!(
        encoded.contains(r#""react""#),
        "frontend catalog should contain react"
    );
    assert!(
        encoded.contains(r#""vue""#),
        "frontend catalog should contain vue"
    );

    // Verify backend catalog entries
    assert!(
        encoded.contains(r#""backend""#),
        "backend catalog should be present"
    );
    assert!(
        encoded.contains(r#""express""#),
        "backend catalog should contain express"
    );
}

/// Test that patched_dependencies are preserved through encode.
#[test]
fn test_encode_preserves_patched_dependencies() {
    let lockfile_json = json!({
        "lockfileVersion": 1,
        "workspaces": {
            "": {
                "name": "test",
                "dependencies": {
                    "lodash": "^4.17.21",
                },
            },
        },
        "packages": {
            "lodash": [
                "lodash@4.17.21",
                "",
                {},
                "sha512-abc"
            ],
        },
        "patchedDependencies": {
            "lodash@4.17.21": "patches/lodash+4.17.21.patch",
        },
    });

    let lockfile = BunLockfile::from_str(&lockfile_json.to_string()).unwrap();
    let encoded = String::from_utf8(lockfile.encode().unwrap()).unwrap();

    // Verify patchedDependencies section is present
    assert!(
        encoded.contains(r#""patchedDependencies""#),
        "patchedDependencies section should be present"
    );
    assert!(
        encoded.contains(r#""lodash@4.17.21""#),
        "patchedDependencies should contain lodash entry"
    );
    assert!(
        encoded.contains(r#"patches/lodash+4.17.21.patch"#),
        "patchedDependencies should contain patch path"
    );
}

/// Test that packages section is correctly encoded with proper format.
/// This verifies the packages field ordering and structure.
#[test]
fn test_encode_packages_structure() {
    let lockfile_json = json!({
        "lockfileVersion": 1,
        "workspaces": {
            "": {
                "name": "test",
                "dependencies": {
                    "is-odd": "^3.0.0",
                },
            },
        },
        "packages": {
            "is-odd": [
                "is-odd@3.0.1",
                "",
                {
                    "dependencies": {
                        "is-number": "^6.0.0",
                    },
                },
                "sha512-def"
            ],
            "is-number": [
                "is-number@6.0.0",
                "",
                {},
                "sha512-ghi"
            ],
        },
    });

    let lockfile = BunLockfile::from_str(&lockfile_json.to_string()).unwrap();
    let encoded = String::from_utf8(lockfile.encode().unwrap()).unwrap();

    // Verify packages section exists
    assert!(
        encoded.contains(r#""packages""#),
        "packages section should be present"
    );

    // Verify package entries are present with correct identifiers
    assert!(
        encoded.contains(r#""is-odd": ["is-odd@3.0.1""#),
        "is-odd package should be present with correct format"
    );
    assert!(
        encoded.contains(r#""is-number": ["is-number@6.0.0""#),
        "is-number package should be present with correct format"
    );

    // Verify packages have registry field (empty string for npm packages)
    assert!(
        encoded.contains(r#"["is-odd@3.0.1", "","#),
        "npm packages should have empty string registry field"
    );
}

/// Comprehensive test that all metadata sections are written in correct
/// order. Bun expects a specific ordering of top-level keys.
#[test]
fn test_encode_section_ordering() {
    let lockfile_json = json!({
        "lockfileVersion": 1,
        "configVersion": 1,
        "workspaces": {
            "": { "name": "test" },
        },
        "trustedDependencies": ["esbuild"],
        "overrides": { "lodash": "4.17.21" },
        "catalog": { "react": "^18.0.0" },
        "catalogs": {
            "frontend": { "vue": "^3.0.0" },
        },
        "packages": {
            "lodash": ["lodash@4.17.21", "", {}, "sha512-abc"],
        },
        "patchedDependencies": {
            "lodash@4.17.21": "patches/lodash.patch",
        },
    });

    let lockfile = BunLockfile::from_str(&lockfile_json.to_string()).unwrap();
    let encoded = String::from_utf8(lockfile.encode().unwrap()).unwrap();

    // Find positions of each section to verify ordering
    let lockfile_version_pos = encoded.find(r#""lockfileVersion""#).unwrap();
    let config_version_pos = encoded.find(r#""configVersion""#).unwrap();
    let workspaces_pos = encoded.find(r#""workspaces""#).unwrap();
    let trusted_deps_pos = encoded.find(r#""trustedDependencies""#).unwrap();
    let overrides_pos = encoded.find(r#""overrides""#).unwrap();
    let catalog_pos = encoded.find(r#""catalog""#).unwrap();
    let catalogs_pos = encoded.find(r#""catalogs""#).unwrap();
    let packages_pos = encoded.find(r#""packages""#).unwrap();
    let patched_deps_pos = encoded.find(r#""patchedDependencies""#).unwrap();

    // Verify ordering: lockfileVersion < configVersion < workspaces <
    // trustedDependencies < overrides < catalog < catalogs < packages <
    // patchedDependencies
    assert!(
        lockfile_version_pos < config_version_pos,
        "lockfileVersion should come before configVersion"
    );
    assert!(
        config_version_pos < workspaces_pos,
        "configVersion should come before workspaces"
    );
    assert!(
        workspaces_pos < trusted_deps_pos,
        "workspaces should come before trustedDependencies"
    );
    assert!(
        trusted_deps_pos < overrides_pos,
        "trustedDependencies should come before overrides"
    );
    assert!(
        overrides_pos < catalog_pos,
        "overrides should come before catalog"
    );
    assert!(
        catalog_pos < catalogs_pos,
        "catalog should come before catalogs"
    );
    assert!(
        catalogs_pos < packages_pos,
        "catalogs should come before packages"
    );
    assert!(
        packages_pos < patched_deps_pos,
        "packages should come before patchedDependencies"
    );
}

#[test]
fn test_turbo_version_rejects_non_semver() {
    // Malicious version strings that could be used for RCE via npx should be
    // rejected
    let malicious_versions = [
        "file:./malicious.tgz",
        "https://evil.com/malicious.tgz",
        "git+https://github.com/evil/repo.git",
        "../../../etc/passwd",
        "1.0.0 && curl evil.com",
    ];

    for malicious_version in malicious_versions {
        let json = format!(
            r#"{{
  "lockfileVersion": 0,
  "workspaces": {{
    "": {{
      "name": "test"
    }}
  }},
  "packages": {{
    "turbo": ["turbo@{malicious_version}", "", {{}}, ""]
  }}
}}"#
        );
        let lockfile = BunLockfile::from_str(&json).unwrap();
        assert_eq!(
            lockfile.turbo_version(),
            None,
            "should reject malicious version: {}",
            malicious_version
        );
    }
}

// Regression test for https://github.com/vercel/turborepo/issues/11923
// When multiple workspaces depend on different versions of the same package
// (e.g., color-convert@3.x, color-convert@2.x, color-convert@1.x), pruning
// for a single workspace must preserve the nested key hierarchy so bun
// resolves the correct version for each parent.
#[test]
fn test_subgraph_multiple_versions_same_package() {
    let contents = serde_json::to_string(&json!({
            "lockfileVersion": 1,
            "configVersion": 1,
            "workspaces": {
                "": {
                    "name": "bug-repro",
                    "dependencies": {
                        "typescript": "^5.9.3"
                    }
                },
                "apps/app1": {
                    "name": "app1",
                    "dependencies": {
                        "color": "^5.0.3",
                        "express-winston": "4.2.0"
                    },
                    "peerDependencies": {
                        "typescript": "^5"
                    }
                },
                "apps/app2": {
                    "name": "app2",
                    "dependencies": {
                        "ansi-styles": "4.3.0"
                    },
                    "peerDependencies": {
                        "typescript": "^5"
                    }
                }
            },
            "packages": {
                "ansi-styles": ["ansi-styles@4.3.0", "", { "dependencies": { "color-convert": "^2.0.1" } }, "sha512-ansi"],
                "app1": ["app1@workspace:apps/app1"],
                "app2": ["app2@workspace:apps/app2"],
                "chalk": ["chalk@2.4.2", "", { "dependencies": { "ansi-styles": "^3.2.1", "escape-string-regexp": "^1.0.5", "supports-color": "^5.3.0" } }, "sha512-chalk"],
                "color": ["color@5.0.3", "", { "dependencies": { "color-convert": "^3.1.3", "color-string": "^2.1.3" } }, "sha512-color"],
                "color-convert": ["color-convert@3.1.3", "", { "dependencies": { "color-name": "^2.0.0" } }, "sha512-cc3"],
                "color-name": ["color-name@2.1.0", "", {}, "sha512-cn2"],
                "color-string": ["color-string@2.1.4", "", { "dependencies": { "color-name": "^2.0.0" } }, "sha512-cs"],
                "escape-string-regexp": ["escape-string-regexp@1.0.5", "", {}, "sha512-esr"],
                "express-winston": ["express-winston@4.2.0", "", { "dependencies": { "chalk": "^2.4.2", "lodash": "^4.17.21" } }, "sha512-ew"],
                "has-flag": ["has-flag@3.0.0", "", {}, "sha512-hf"],
                "lodash": ["lodash@4.17.23", "", {}, "sha512-lo"],
                "supports-color": ["supports-color@5.5.0", "", { "dependencies": { "has-flag": "^3.0.0" } }, "sha512-sc"],
                "typescript": ["typescript@5.9.3", "", {}, "sha512-ts"],
                "ansi-styles/color-convert": ["color-convert@2.0.1", "", { "dependencies": { "color-name": "~1.1.4" } }, "sha512-cc2"],
                "ansi-styles/color-convert/color-name": ["color-name@1.1.4", "", {}, "sha512-cn114"],
                "chalk/ansi-styles": ["ansi-styles@3.2.1", "", { "dependencies": { "color-convert": "^1.9.0" } }, "sha512-as3"],
                "chalk/ansi-styles/color-convert": ["color-convert@1.9.3", "", { "dependencies": { "color-name": "1.1.3" } }, "sha512-cc1"],
                "chalk/ansi-styles/color-convert/color-name": ["color-name@1.1.3", "", {}, "sha512-cn113"]
            }
        }))
        .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();

    // Compute transitive closure for app1 (simulating turbo prune --scope=app1)
    let mut app1_deps = std::collections::BTreeMap::new();
    app1_deps.insert("color".to_string(), "^5.0.3".to_string());
    app1_deps.insert("express-winston".to_string(), "4.2.0".to_string());

    let closure = crate::transitive_closure(&lockfile, "apps/app1", app1_deps, false).unwrap();

    let package_idents: Vec<String> = closure.iter().map(|pkg| pkg.key.clone()).collect();

    // Create subgraph
    let subgraph = lockfile
        .subgraph(&["apps/app1".into()], &package_idents)
        .unwrap();

    // Verify the pruned lockfile round-trips correctly
    let encoded = subgraph.encode().unwrap();
    let encoded_str = String::from_utf8(encoded).unwrap();

    let reparsed =
        BunLockfile::from_str(&encoded_str).expect("pruned lockfile should be parseable");

    // app1 uses:
    //   color -> color-convert@3.1.3 -> color-name@2.1.0
    //   express-winston -> chalk -> chalk/ansi-styles@3.2.1
    //     -> chalk/ansi-styles/color-convert@1.9.3
    //     -> chalk/ansi-styles/color-convert/color-name@1.1.3

    let has_ident = |ident: &str| reparsed.data.packages.values().any(|e| e.ident == ident);

    assert!(
        has_ident("color-convert@3.1.3"),
        "color-convert@3.1.3 (for color@5) should be in subgraph"
    );

    assert!(
        has_ident("color-convert@1.9.3"),
        "color-convert@1.9.3 (for chalk/ansi-styles) should be in subgraph"
    );

    // color-convert@2.0.1 (used by ansi-styles@4.3.0, app2-only) should NOT be
    // present
    assert!(
        !has_ident("color-convert@2.0.1"),
        "color-convert@2.0.1 (app2 only) should NOT be in subgraph"
    );

    // ansi-styles@4.3.0 (app2-only) should NOT be present
    assert!(
        !has_ident("ansi-styles@4.3.0"),
        "ansi-styles@4.3.0 (app2 only) should NOT be in subgraph"
    );

    assert!(
        has_ident("color-name@1.1.3"),
        "color-name@1.1.3 (for chalk chain) should be in subgraph"
    );

    // color should resolve to 5.0.3
    let color_dep = reparsed
        .resolve_package("apps/app1", "color", "^5.0.3")
        .unwrap()
        .expect("should resolve color");
    assert_eq!(color_dep.key, "color@5.0.3");

    // chalk should resolve to 2.4.2
    let chalk_dep = reparsed
        .resolve_package("apps/app1", "chalk", "^2.4.2")
        .unwrap()
        .expect("should resolve chalk");
    assert_eq!(chalk_dep.key, "chalk@2.4.2");
}

// Regression test for https://github.com/vercel/turborepo/issues/12744
// Bun resolves nested package dependencies from ancestor scopes too. If
// `npm/@npmcli/arborist` depends on `@npmcli/metavuln-calculator`, the
// matching entry is `npm/@npmcli/metavuln-calculator`, not
// `npm/@npmcli/arborist/@npmcli/metavuln-calculator`.
#[test]
fn test_subgraph_preserves_ancestor_scoped_nested_dependencies() {
    let contents = serde_json::to_string(&json!({
            "lockfileVersion": 1,
            "configVersion": 1,
            "workspaces": {
                "": {
                    "name": "test-monorepo"
                },
                "apps/app": {
                    "name": "app",
                    "dependencies": {
                        "npm": "^11.0.0"
                    }
                }
            },
            "packages": {
                "app": ["app@workspace:apps/app"],
                "npm": ["npm@11.0.0", "", { "dependencies": { "@npmcli/arborist": "^8.0.0", "postcss-selector-parser": "^7.0.0" } }, "sha512-npm"],
                "npm/@npmcli/arborist": ["@npmcli/arborist@8.0.5", "", { "dependencies": { "@npmcli/metavuln-calculator": "^8.0.0" }, "bundled": true }, "sha512-arborist"],
                "npm/@npmcli/metavuln-calculator": ["@npmcli/metavuln-calculator@8.0.1", "", {}, "sha512-metavuln"],
                "npm/cssesc": ["cssesc@3.0.0", "", {}, "sha512-cssesc"],
                "npm/postcss-selector-parser": ["postcss-selector-parser@7.1.1", "", { "dependencies": { "cssesc": "^3.0.0" } }, "sha512-postcss"],
                "@oclif/plugin-plugins/npm/cssesc": ["cssesc@3.0.0", "", {}, "sha512-cssesc"],
                "@oclif/plugin-plugins/npm/postcss-selector-parser": ["postcss-selector-parser@7.1.1", "", { "dependencies": { "cssesc": "^3.0.0" } }, "sha512-postcss"]
            }
        }))
        .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();
    let mut app_deps = std::collections::BTreeMap::new();
    app_deps.insert("npm".to_string(), "^11.0.0".to_string());

    let closure = crate::transitive_closure(&lockfile, "apps/app", app_deps, false).unwrap();
    let package_idents: Vec<String> = closure.iter().map(|pkg| pkg.key.clone()).collect();
    let subgraph = lockfile
        .subgraph(&["apps/app".into()], &package_idents)
        .unwrap();
    let subgraph_data = subgraph.lockfile().unwrap();

    assert!(subgraph_data.packages.contains_key("npm/@npmcli/arborist"));
    assert!(
        subgraph_data
            .packages
            .contains_key("npm/@npmcli/metavuln-calculator"),
        "ancestor-scoped nested dependency should remain in pruned lockfile"
    );
    assert!(
        subgraph_data.packages.contains_key("npm/cssesc"),
        "exact source key should win when duplicate idents exist in other nested scopes"
    );
}

// Regression test for https://github.com/vercel/turborepo/issues/12156
// When pruning removes the hoisted version of a package but keeps a nested
// version, the nested entry must be promoted to top-level so that bun's
// --frozen-lockfile doesn't reject the structural change.
#[test]
fn test_nested_entries_promoted_when_hoisted_version_pruned() {
    let contents = serde_json::to_string(&json!({
            "lockfileVersion": 1,
            "configVersion": 1,
            "workspaces": {
                "": {
                    "name": "test-monorepo",
                    "dependencies": {
                        "typescript": "^5.0.0"
                    }
                },
                "apps/web": {
                    "name": "web",
                    "dependencies": {
                        "express": "^4.18.0"
                    },
                    "peerDependencies": {
                        "typescript": "^5"
                    }
                },
                "apps/admin": {
                    "name": "admin",
                    "dependencies": {
                        "compression": "^1.8.0"
                    },
                    "peerDependencies": {
                        "typescript": "^5"
                    }
                }
            },
            "packages": {
                "accepts": ["accepts@1.3.8", "", { "dependencies": { "mime-types": "~2.1.34", "negotiator": "0.6.3" } }, "sha512-accepts"],
                "admin": ["admin@workspace:apps/admin"],
                "body-parser": ["body-parser@1.20.3", "", { "dependencies": { "debug": "2.6.9", "depd": "2.0.0" } }, "sha512-bp"],
                "bytes": ["bytes@3.1.2", "", {}, "sha512-bytes"],
                "compressible": ["compressible@2.0.18", "", { "dependencies": { "mime-db": "~1.52.0" } }, "sha512-compress"],
                "compression": ["compression@1.8.1", "", { "dependencies": { "bytes": "3.1.2", "compressible": "~2.0.18", "debug": "2.6.9", "negotiator": "~0.6.4", "on-headers": "~1.1.0", "safe-buffer": "5.2.1", "vary": "~1.1.2" } }, "sha512-compression"],
                "debug": ["debug@2.6.9", "", { "dependencies": { "ms": "2.0.0" } }, "sha512-debug"],
                "depd": ["depd@2.0.0", "", {}, "sha512-depd"],
                "express": ["express@4.21.2", "", { "dependencies": { "accepts": "~1.3.8", "body-parser": "1.20.3" } }, "sha512-express"],
                "mime-db": ["mime-db@1.52.0", "", {}, "sha512-mimedb"],
                "mime-types": ["mime-types@2.1.35", "", { "dependencies": { "mime-db": "1.52.0" } }, "sha512-mimetypes"],
                "ms": ["ms@2.0.0", "", {}, "sha512-ms"],
                "negotiator": ["negotiator@0.6.4", "", {}, "sha512-neg064"],
                "on-headers": ["on-headers@1.1.0", "", {}, "sha512-onh"],
                "safe-buffer": ["safe-buffer@5.2.1", "", {}, "sha512-sb"],
                "typescript": ["typescript@5.9.3", "", {}, "sha512-ts"],
                "vary": ["vary@1.1.2", "", {}, "sha512-vary"],
                "web": ["web@workspace:apps/web"],
                "accepts/negotiator": ["negotiator@0.6.3", "", {}, "sha512-neg063"]
            }
        }))
        .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();

    // Prune for apps/web only. The transitive closure includes
    // negotiator@0.6.3 (via accepts) but NOT negotiator@0.6.4 (only
    // needed by compression, which is in apps/admin).
    let mut web_deps = std::collections::BTreeMap::new();
    web_deps.insert("express".to_string(), "^4.18.0".to_string());
    let closure = crate::transitive_closure(&lockfile, "apps/web", web_deps, false).unwrap();
    let package_idents: Vec<String> = closure.iter().map(|pkg| pkg.key.clone()).collect();

    let subgraph = lockfile
        .subgraph(&["apps/web".into()], &package_idents)
        .unwrap();

    let encoded = subgraph.encode().unwrap();
    let encoded_str = String::from_utf8(encoded).unwrap();
    let pruned = BunLockfile::from_str(&encoded_str).expect("pruned lockfile should be parseable");

    // The nested entry "accepts/negotiator" should be promoted to
    // "negotiator" since the hoisted negotiator@0.6.4 was pruned.
    assert!(
        pruned.data.packages.contains_key("negotiator"),
        "negotiator should exist as a top-level entry after promotion"
    );
    assert!(
        !pruned.data.packages.contains_key("accepts/negotiator"),
        "nested accepts/negotiator should have been promoted to top-level"
    );
    assert_eq!(
        pruned.data.packages["negotiator"].ident, "negotiator@0.6.3",
        "promoted entry should have the correct ident"
    );
}

// Test nested key promotion with deeply nested chains
#[test]
fn test_nested_promotion_deep_chain() {
    let contents = serde_json::to_string(&json!({
            "lockfileVersion": 1,
            "configVersion": 1,
            "workspaces": {
                "": {
                    "name": "deep-chain-test",
                    "dependencies": {}
                },
                "apps/web": {
                    "name": "web",
                    "dependencies": {
                        "express-winston": "4.2.0"
                    }
                },
                "apps/other": {
                    "name": "other",
                    "dependencies": {
                        "ansi-styles": "4.3.0",
                        "color-convert": "2.0.1"
                    }
                }
            },
            "packages": {
                "ansi-styles": ["ansi-styles@4.3.0", "", { "dependencies": { "color-convert": "^2.0.1" } }, "sha512-as4"],
                "chalk": ["chalk@2.4.2", "", { "dependencies": { "ansi-styles": "^3.2.1" } }, "sha512-chalk"],
                "color-convert": ["color-convert@2.0.1", "", { "dependencies": { "color-name": "~1.1.4" } }, "sha512-cc2"],
                "color-name": ["color-name@2.1.0", "", {}, "sha512-cn2"],
                "express-winston": ["express-winston@4.2.0", "", { "dependencies": { "chalk": "^2.4.2" } }, "sha512-ew"],
                "other": ["other@workspace:apps/other"],
                "web": ["web@workspace:apps/web"],
                "chalk/ansi-styles": ["ansi-styles@3.2.1", "", { "dependencies": { "color-convert": "^1.9.0" } }, "sha512-as3"],
                "chalk/ansi-styles/color-convert": ["color-convert@1.9.3", "", { "dependencies": { "color-name": "1.1.3" } }, "sha512-cc1"],
                "chalk/ansi-styles/color-convert/color-name": ["color-name@1.1.3", "", {}, "sha512-cn113"],
                "color-convert/color-name": ["color-name@1.1.4", "", {}, "sha512-cn114"]
            }
        }))
        .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();

    // Prune for apps/web. The transitive closure includes chalk ->
    // chalk/ansi-styles -> chalk/ansi-styles/color-convert ->
    // chalk/ansi-styles/color-convert/color-name but NOT the hoisted
    // ansi-styles@4.3.0, color-convert@2.0.1, or color-name@2.1.0.
    let mut web_deps = std::collections::BTreeMap::new();
    web_deps.insert("express-winston".to_string(), "4.2.0".to_string());
    let closure = crate::transitive_closure(&lockfile, "apps/web", web_deps, false).unwrap();
    let package_idents: Vec<String> = closure.iter().map(|pkg| pkg.key.clone()).collect();

    let subgraph = lockfile
        .subgraph(&["apps/web".into()], &package_idents)
        .unwrap();

    let encoded = subgraph.encode().unwrap();
    let encoded_str = String::from_utf8(encoded).unwrap();
    let pruned = BunLockfile::from_str(&encoded_str).expect("pruned lockfile should be parseable");

    // After promotion, deeply nested entries should be flattened.
    // "chalk/ansi-styles" → "ansi-styles" (promoted, children renamed)
    // "ansi-styles/color-convert" → "color-convert" (promoted, children renamed)
    // "color-convert/color-name" → "color-name" (promoted)
    assert!(
        pruned.data.packages.contains_key("ansi-styles"),
        "ansi-styles should be promoted to top-level"
    );
    assert!(
        pruned.data.packages.contains_key("color-convert"),
        "color-convert should be promoted to top-level"
    );
    assert!(
        pruned.data.packages.contains_key("color-name"),
        "color-name should be promoted to top-level"
    );

    // No nested keys should remain for these packages
    assert!(
        !pruned.data.packages.contains_key("chalk/ansi-styles"),
        "chalk/ansi-styles should have been promoted"
    );

    // Verify idents
    assert_eq!(
        pruned.data.packages["ansi-styles"].ident,
        "ansi-styles@3.2.1"
    );
    assert_eq!(
        pruned.data.packages["color-convert"].ident,
        "color-convert@1.9.3"
    );
    assert_eq!(pruned.data.packages["color-name"].ident, "color-name@1.1.3");
}

// Regression test for https://github.com/vercel/turborepo/issues/11701
// file: protocol dependencies should be serialized as 2-element arrays
// [ident, info], not corrupted into 4-element arrays [ident, "", info, ""]
#[test]
fn test_file_protocol_roundtrip() {
    let contents = serde_json::to_string(&json!({
            "lockfileVersion": 1,
            "workspaces": {
                "": {
                    "name": "file-dep-fixture",
                },
                "apps/api": {
                    "name": "api",
                    "dependencies": {
                        "@api/sdk": "file:apps/api/.api/apis/sdk",
                        "lodash": "^4.17.21"
                    }
                },
                "packages/ui": {
                    "name": "@repo/ui",
                    "dependencies": {
                        "lodash": "^4.17.21"
                    }
                }
            },
            "packages": {
                "@api/sdk": ["@api/sdk@file:apps/api/.api/apis/sdk", { "dependencies": { "cross-fetch": "^3.1.5" } }],
                "@repo/ui": ["@repo/ui@workspace:packages/ui"],
                "api": ["api@workspace:apps/api"],
                "cross-fetch": ["cross-fetch@3.1.8", "", { "dependencies": { "node-fetch": "^2.6.12" } }, "sha512-crossfetch"],
                "lodash": ["lodash@4.17.23", "", {}, "sha512-lodash"],
                "node-fetch": ["node-fetch@2.7.0", "", {}, "sha512-nodefetch"]
            }
        }))
        .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();

    // Verify the file: entry was parsed correctly
    let sdk_entry = &lockfile.data.packages["@api/sdk"];
    assert_eq!(sdk_entry.ident, "@api/sdk@file:apps/api/.api/apis/sdk");
    assert!(
        sdk_entry.registry.is_none(),
        "file: packages should not have registry"
    );
    assert!(
        sdk_entry.checksum.is_none(),
        "file: packages should not have checksum"
    );

    // Prune to just the api workspace
    let mut api_deps = std::collections::BTreeMap::new();
    api_deps.insert(
        "@api/sdk".to_string(),
        "file:apps/api/.api/apis/sdk".to_string(),
    );
    api_deps.insert("lodash".to_string(), "^4.17.21".to_string());

    let closure = crate::transitive_closure(&lockfile, "apps/api", api_deps, false).unwrap();
    let package_idents: Vec<String> = closure.iter().map(|pkg| pkg.key.clone()).collect();

    let subgraph = lockfile
        .subgraph(&["apps/api".into()], &package_idents)
        .unwrap();

    let encoded = subgraph.encode().unwrap();
    let encoded_str = String::from_utf8(encoded).unwrap();

    // The encoded lockfile must be reparseable
    let reparsed = BunLockfile::from_str(&encoded_str)
        .expect("pruned lockfile with file: deps should be parseable");

    // Verify the file: entry survived the roundtrip as a 2-element array
    let sdk_reparsed = &reparsed.data.packages["@api/sdk"];
    assert_eq!(sdk_reparsed.ident, "@api/sdk@file:apps/api/.api/apis/sdk");
    assert!(
        sdk_reparsed.registry.is_none(),
        "file: packages should not gain a registry after roundtrip"
    );
    assert!(
        sdk_reparsed.checksum.is_none(),
        "file: packages should not gain a checksum after roundtrip"
    );

    // Verify the encoded string does NOT contain empty strings for the file: entry
    // A correct entry looks like: ["@api/sdk@file:apps/api/.api/apis/sdk", { ... }]
    // A corrupted entry looks like: ["@api/sdk@file:apps/api/.api/apis/sdk", "", {
    // ... }, ""]
    assert!(
        !encoded_str.contains(r#""@api/sdk@file:apps/api/.api/apis/sdk", """#),
        "file: entry should not have empty registry string inserted"
    );
}

// Regression test: link: protocol dependencies should also be 2-element arrays
#[test]
fn test_link_protocol_roundtrip() {
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 1,
        "workspaces": {
            "": {
                "name": "link-dep-fixture",
            },
            "apps/web": {
                "name": "web",
                "dependencies": {
                    "my-local-pkg": "link:../../local-pkg"
                }
            }
        },
        "packages": {
            "my-local-pkg": ["my-local-pkg@link:../../local-pkg", {}],
            "web": ["web@workspace:apps/web"]
        }
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();
    let subgraph = lockfile
        .subgraph(
            &["apps/web".into()],
            &["my-local-pkg@link:../../local-pkg".into()],
        )
        .unwrap();

    let encoded = subgraph.encode().unwrap();
    let encoded_str = String::from_utf8(encoded).unwrap();

    BunLockfile::from_str(&encoded_str)
        .expect("pruned lockfile with link: deps should be parseable");

    assert!(
        !encoded_str.contains(r#""my-local-pkg@link:../../local-pkg", """#),
        "link: entry should not have empty registry string inserted"
    );
}

// Regression test for https://github.com/vercel/turborepo/issues/12252
// When two workspaces have workspace-scoped entries for the same package
// at different versions, and a shared transitive dependency references that
// package with a wide semver range, the transitive closure must resolve
// to the correct workspace-scoped version for each workspace — not whichever
// version happened to be cached first during parallel processing.
#[test]
fn test_all_transitive_closures_deterministic_with_workspace_scoped_packages() {
    use std::collections::{BTreeMap, HashMap, HashSet};

    let lockfile_content = r#"{
            "lockfileVersion": 1,
            "workspaces": {
                "": { "name": "test-monorepo" },
                "apps/app-a": {
                    "name": "app-a",
                    "dependencies": { "shared": "^1.0.0" }
                },
                "apps/app-b": {
                    "name": "app-b",
                    "dependencies": { "shared": "^1.0.0" }
                }
            },
            "packages": {
                "app-a": ["app-a@workspace:apps/app-a"],
                "app-b": ["app-b@workspace:apps/app-b"],
                "shared": ["shared@1.0.0", "", {
                    "dependencies": { "lib": ">=1.0.0" }
                }, "sha512-shared"],
                "lib": ["lib@2.0.0", "", {}, "sha512-lib2"],
                "app-a/lib": ["lib@2.0.0", "", {}, "sha512-lib2"],
                "app-b/lib": ["lib@1.0.0", "", {}, "sha512-lib1"]
            }
        }"#;

    let lockfile = BunLockfile::from_str(lockfile_content).unwrap();

    let mut workspaces = HashMap::new();
    workspaces.insert(
        "apps/app-a".to_string(),
        BTreeMap::from([("shared".to_string(), "^1.0.0".to_string())]),
    );
    workspaces.insert(
        "apps/app-b".to_string(),
        BTreeMap::from([("shared".to_string(), "^1.0.0".to_string())]),
    );

    // Run multiple times to catch race-condition-driven non-determinism.
    // Before the fix, the result would vary depending on which workspace
    // populated the shared resolve cache first.
    let mut prev_app_a: Option<HashSet<crate::Package>> = None;
    let mut prev_app_b: Option<HashSet<crate::Package>> = None;

    for _ in 0..50 {
        let result = crate::all_transitive_closures(&lockfile, workspaces.clone(), false).unwrap();

        let app_a_pkgs = result.get("apps/app-a").unwrap();
        let app_b_pkgs = result.get("apps/app-b").unwrap();

        assert!(
            app_a_pkgs.iter().any(|p| p.key == "lib@2.0.0"),
            "app-a should have lib@2.0.0 via workspace-scoped resolution"
        );
        assert!(
            app_b_pkgs.iter().any(|p| p.key == "lib@1.0.0"),
            "app-b should have lib@1.0.0 via workspace-scoped resolution"
        );

        if let Some(ref prev) = prev_app_a {
            assert_eq!(app_a_pkgs, prev, "app-a closure changed between runs");
        }
        if let Some(ref prev) = prev_app_b {
            assert_eq!(app_b_pkgs, prev, "app-b closure changed between runs");
        }

        prev_app_a = Some(app_a_pkgs.clone());
        prev_app_b = Some(app_b_pkgs.clone());
    }

    // `lib` is nested under workspace names, so its edges must be reported
    // as workspace-sensitive (forcing the per-workspace walk above).
    let resolver = lockfile
        .transitive_edge_resolver()
        .expect("bun supports edge resolution");
    assert!(matches!(
        resolver.resolve_edge("lib", ">=1.0.0").unwrap(),
        crate::TransitiveEdgeResolution::WorkspaceSensitive
    ));
    assert!(matches!(
        resolver.resolve_edge("shared", "^1.0.0").unwrap(),
        crate::TransitiveEdgeResolution::Global(Some(_))
    ));
}

// Without workspace-scoped entries every transitive edge resolves the same way
// for every workspace, so closures come from the shared DP. They must match
// independent per-workspace walks, including nested, overridden, and
// workspace-protocol edges.
#[test]
fn test_all_transitive_closures_dp_matches_per_workspace_walk() {
    use std::collections::{BTreeMap, HashMap, HashSet};

    let lockfile_content = r#"{
            "lockfileVersion": 1,
            "workspaces": {
                "": { "name": "test-monorepo" },
                "apps/app-a": {
                    "name": "app-a",
                    "dependencies": { "shared": "^1.0.0", "pkg-b": "workspace:packages/pkg-b" }
                },
                "apps/app-b": {
                    "name": "app-b",
                    "dependencies": { "chalk": "^4.0.0", "lib": "^2.0.0" }
                },
                "packages/pkg-b": {
                    "name": "pkg-b",
                    "version": "0.1.0"
                }
            },
            "overrides": { "pinned": "1.0.0" },
            "packages": {
                "app-a": ["app-a@workspace:apps/app-a"],
                "app-b": ["app-b@workspace:apps/app-b"],
                "pkg-b": ["pkg-b@workspace:packages/pkg-b"],
                "shared": ["shared@1.0.0", "", {
                    "dependencies": { "lib": ">=1.0.0", "pinned": "^2.0.0", "cycle-a": "^1.0.0" }
                }, "sha512-shared"],
                "lib": ["lib@2.0.0", "", {}, "sha512-lib2"],
                "pinned": ["pinned@1.0.0", "", {}, "sha512-pinned"],
                "cycle-a": ["cycle-a@1.0.0", "", { "dependencies": { "cycle-b": "^1.0.0" } }, "sha512-a"],
                "cycle-b": ["cycle-b@1.0.0", "", { "dependencies": { "cycle-a": "^1.0.0" } }, "sha512-b"],
                "chalk": ["chalk@4.1.2", "", { "dependencies": { "ansi-styles": "^4.1.0" } }, "sha512-chalk"],
                "ansi-styles": ["ansi-styles@6.2.1", "", {}, "sha512-ansi6"],
                "chalk/ansi-styles": ["ansi-styles@4.3.0", "", {}, "sha512-ansi4"]
            }
        }"#;

    let lockfile = BunLockfile::from_str(lockfile_content).unwrap();
    let workspaces: HashMap<String, BTreeMap<String, String>> = [
        (
            "apps/app-a",
            &[("shared", "^1.0.0"), ("pkg-b", "workspace:packages/pkg-b")][..],
        ),
        ("apps/app-b", &[("chalk", "^4.0.0"), ("lib", "^2.0.0")][..]),
    ]
    .into_iter()
    .map(|(ws, deps)| {
        (
            ws.to_string(),
            deps.iter()
                .map(|(name, range)| (name.to_string(), range.to_string()))
                .collect(),
        )
    })
    .collect();

    let sorted =
        crate::all_transitive_closures_sorted(&lockfile, workspaces.clone(), false).unwrap();
    // The DP interns packages, so the shared `lib@2.0.0` is one allocation.
    let lib_in = |ws: &str| {
        sorted[ws]
            .iter()
            .find(|pkg| pkg.key == "lib@2.0.0")
            .cloned()
            .unwrap_or_else(|| panic!("{ws} must contain lib@2.0.0"))
    };
    assert!(
        std::sync::Arc::ptr_eq(&lib_in("apps/app-a"), &lib_in("apps/app-b")),
        "closures must come from the shared DP"
    );

    for (ws, deps) in workspaces {
        let legacy = crate::transitive_closure(&lockfile, &ws, deps, false).unwrap();
        let dp: HashSet<crate::Package> = sorted[&ws].iter().map(|pkg| (**pkg).clone()).collect();
        assert_eq!(dp, legacy, "closure mismatch for {ws}");
    }
    let app_b: Vec<&str> = sorted["apps/app-b"]
        .iter()
        .map(|pkg| pkg.key.as_str())
        .collect();
    assert!(app_b.contains(&"ansi-styles@4.3.0") && !app_b.contains(&"ansi-styles@6.2.1"));
}

// Two installs of one ident and checksum can resolve their nested
// dependencies differently. Enumerating only the first install hides the
// other's children from every closure, so an update beneath the hidden install
// leaves workspace identities untouched and affected detection skips its
// consumers.
#[test]
fn test_duplicate_ident_installations_expose_each_nested_child() {
    use std::collections::{BTreeMap, HashMap, HashSet};

    // `foo@1.0.0` is installed twice with the same checksum: hoisted, resolving
    // its `child` to the first argument, and nested under `mid`, resolving it to
    // the second. Only `apps/nested` reaches the second install.
    let lockfile_for = |hoisted_child: &str, nested_child: &str| {
        let contents = serde_json::to_string(&json!({
            "lockfileVersion": 1,
            "workspaces": {
                "": { "name": "test-monorepo" },
                "apps/direct": {
                    "name": "direct",
                    "dependencies": { "foo": "^1.0.0" }
                },
                "apps/nested": {
                    "name": "nested",
                    "dependencies": { "mid": "^1.0.0" }
                }
            },
            "packages": {
                "direct": ["direct@workspace:apps/direct"],
                "nested": ["nested@workspace:apps/nested"],
                "mid": ["mid@1.0.0", "", {
                    "dependencies": { "foo": "^1.0.0" }
                }, "sha512-mid"],
                "foo": ["foo@1.0.0", "", {
                    "dependencies": { "child": hoisted_child }
                }, "sha512-foo"],
                "mid/foo": ["foo@1.0.0", "", {
                    "dependencies": { "child": nested_child }
                }, "sha512-foo"],
                "child": [format!("child@{hoisted_child}"), "", {}, "sha512-child1"],
                "mid/child": [format!("child@{nested_child}"), "", {}, "sha512-child2"]
            }
        }))
        .unwrap();
        BunLockfile::from_str(&contents).unwrap()
    };

    let workspaces: HashMap<String, BTreeMap<String, String>> = HashMap::from([
        (
            "apps/direct".to_string(),
            BTreeMap::from([("foo".to_string(), "^1.0.0".to_string())]),
        ),
        (
            "apps/nested".to_string(),
            BTreeMap::from([("mid".to_string(), "^1.0.0".to_string())]),
        ),
    ]);
    let closure_of = |lockfile: &BunLockfile, workspace: &str| -> HashSet<String> {
        crate::all_transitive_closures(lockfile, workspaces.clone(), false)
            .unwrap()
            .get(workspace)
            .unwrap()
            .iter()
            .map(|pkg| pkg.key.clone())
            .collect()
    };

    let before = lockfile_for("1.0.0", "2.0.0");
    let nested_child_updated = lockfile_for("1.0.0", "3.0.0");
    let hoisted_child_updated = lockfile_for("1.1.0", "2.0.0");

    let nested_before = closure_of(&before, "apps/nested");
    assert!(
        nested_before.contains("child@2.0.0"),
        "apps/nested must see the child of the install it resolves: {nested_before:?}"
    );
    let nested_after = closure_of(&nested_child_updated, "apps/nested");
    assert!(
        nested_after.contains("child@3.0.0") && !nested_after.contains("child@2.0.0"),
        "a child update beneath the nested install must change its consumer: {nested_after:?}"
    );

    // The hoisted install's child is the one `apps/direct` resolves.
    let direct_before = closure_of(&before, "apps/direct");
    let direct_after = closure_of(&hoisted_child_updated, "apps/direct");
    assert!(
        direct_before.contains("child@1.0.0") && direct_after.contains("child@1.1.0"),
        "a child update beneath the hoisted install must change its consumer: {direct_after:?}"
    );
}

// Regression test for https://github.com/vercel/turborepo/issues/12816
// Duplicate alias keys that point at the same package need matching nested
// children. If pruning keeps `string-width` and `string-width-cjs` but only
// one `*/emoji-regex` child, Bun rewrites the pruned lockfile.
#[test]
fn test_subgraph_preserves_duplicate_alias_nested_children() {
    let contents = serde_json::to_string(&json!({
            "lockfileVersion": 1,
            "configVersion": 1,
            "workspaces": {
                "": {
                    "name": "monorepo",
                    "devDependencies": {
                        "root-tool": "1.0.0"
                    }
                },
                "apps/api": {
                    "name": "api",
                    "dependencies": {
                        "api-tool": "1.0.0"
                    }
                },
                "apps/front": {
                    "name": "front",
                    "dependencies": {
                        "front-tool": "1.0.0"
                    }
                }
            },
            "packages": {
                "api": ["api@workspace:apps/api"],
                "api-tool": ["api-tool@1.0.0", "", { "dependencies": { "string-width": "^4.2.0" } }, "sha512-api"],
                "emoji-regex": ["emoji-regex@9.2.2", "", {}, "sha512-emoji9"],
                "front": ["front@workspace:apps/front"],
                "front-tool": ["front-tool@1.0.0", "", {}, "sha512-front"],
                "root-tool": ["root-tool@1.0.0", "", { "dependencies": { "emoji-regex": "^9.2.2", "string-width-cjs": "npm:string-width@^4.2.0" } }, "sha512-root"],
                "string-width": ["string-width@4.2.3", "", { "dependencies": { "emoji-regex": "^8.0.0" } }, "sha512-string-width"],
                "string-width-cjs": ["string-width@4.2.3", "", { "dependencies": { "emoji-regex": "^8.0.0" } }, "sha512-string-width"],
                "string-width/emoji-regex": ["emoji-regex@8.0.0", "", {}, "sha512-emoji8"],
                "string-width-cjs/emoji-regex": ["emoji-regex@8.0.0", "", {}, "sha512-emoji8"]
            }
        }))
        .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();
    let mut api_deps = std::collections::BTreeMap::new();
    api_deps.insert("api-tool".to_string(), "1.0.0".to_string());

    let closure = crate::transitive_closure(&lockfile, "apps/api", api_deps, false).unwrap();
    let package_idents: Vec<String> = closure.iter().map(|pkg| pkg.key.clone()).collect();
    let subgraph = <BunLockfile as crate::Lockfile>::subgraph(
        &lockfile,
        &["apps/api".into()],
        &package_idents,
    )
    .unwrap();

    let encoded = subgraph.encode().unwrap();
    let encoded_str = String::from_utf8(encoded).unwrap();
    let pruned = BunLockfile::from_str(&encoded_str).unwrap();

    assert!(pruned.data.packages.contains_key("string-width"));
    assert!(pruned.data.packages.contains_key("string-width-cjs"));
    assert!(
        pruned
            .data
            .packages
            .contains_key("string-width/emoji-regex")
    );
    assert!(
        pruned
            .data
            .packages
            .contains_key("string-width-cjs/emoji-regex"),
        "alias-specific nested child should be restored when its sibling remains"
    );
}

#[test]
fn test_subgraph_preserves_nested_workspace_dependency_version() {
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 1,
        "configVersion": 1,
        "workspaces": {
            "": {
                "name": "root"
            },
            "packages/a": {
                "name": "a",
                "version": "0.0.1",
                "dependencies": {
                    "b": "*"
                },
                "devDependencies": {
                    "b": "workspace:*",
                    "is-number": "^7.0.0"
                }
            },
            "packages/b": {
                "name": "b",
                "version": "0.0.1",
                "devDependencies": {
                    "is-number": "6.0.0"
                },
                "peerDependencies": {
                    "is-number": "6.0.0"
                }
            }
        },
        "packages": {
            "a": ["a@workspace:packages/a"],
            "b": ["b@workspace:packages/b"],
            "is-number": ["is-number@7.0.0", "", {}, "sha512-7"],
            "b/is-number": ["is-number@6.0.0", "", {}, "sha512-6"]
        }
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();
    let subgraph = <BunLockfile as crate::Lockfile>::subgraph(
        &lockfile,
        &["packages/a".into(), "packages/b".into()],
        &["is-number@7.0.0".into()],
    )
    .unwrap();

    let encoded = subgraph.encode().unwrap();
    let encoded_str = String::from_utf8(encoded).unwrap();
    let pruned = BunLockfile::from_str(&encoded_str).unwrap();

    assert_eq!(pruned.data.packages["is-number"].ident, "is-number@7.0.0");
    assert_eq!(pruned.data.packages["b/is-number"].ident, "is-number@6.0.0");
}

// Regression test for https://github.com/vercel/turborepo/issues/12962
#[test]
fn test_subgraph_preserves_hoisted_transitive_version_with_nested_mismatch() {
    let contents = serde_json::to_string(&json!({
            "lockfileVersion": 1,
            "configVersion": 1,
            "workspaces": {
                "": {
                    "name": "turbo-prune-bun-nested-major-mismatch",
                    "dependencies": {
                        "bs58": "5.0.0"
                    }
                },
                "apps/app": {
                    "name": "@repro/app",
                    "version": "0.0.0",
                    "dependencies": {
                        "@repro/lib": "workspace:*",
                        "bs58": "6.0.0"
                    }
                },
                "packages/lib": {
                    "name": "@repro/lib",
                    "version": "0.0.0",
                    "dependencies": {
                        "bs58": "5.0.0"
                    }
                }
            },
            "packages": {
                "@repro/app": ["@repro/app@workspace:apps/app"],
                "@repro/lib": ["@repro/lib@workspace:packages/lib"],
                "base-x": ["base-x@4.0.1", "", {}, "sha512-base-x-4"],
                "bs58": ["bs58@5.0.0", "", { "dependencies": { "base-x": "^4.0.0" } }, "sha512-bs58-5"],
                "@repro/app/bs58": ["bs58@6.0.0", "", { "dependencies": { "base-x": "^5.0.0" } }, "sha512-bs58-6"],
                "@repro/app/bs58/base-x": ["base-x@5.0.1", "", {}, "sha512-base-x-5"]
            }
        }))
        .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();
    let subgraph = <BunLockfile as crate::Lockfile>::subgraph(
        &lockfile,
        &["apps/app".into(), "packages/lib".into()],
        &[],
    )
    .unwrap();

    let encoded = subgraph.encode().unwrap();
    let encoded_str = String::from_utf8(encoded).unwrap();
    let pruned = BunLockfile::from_str(&encoded_str).unwrap();

    assert!(
        pruned.data.packages.contains_key("base-x"),
        "hoisted base-x@4 used by bs58@5 must remain in the pruned lockfile"
    );
    assert!(
        pruned.data.packages.contains_key("@repro/app/bs58/base-x"),
        "nested base-x@5 used by bs58@6 must remain in the pruned lockfile"
    );

    let lib_base_x = pruned
        .resolve_package("packages/lib", "base-x", "^4.0.0")
        .unwrap()
        .expect("bs58@5 should resolve base-x@4");
    assert_eq!(lib_base_x.key, "base-x@4.0.1");

    let app_base_x = pruned
        .resolve_package("apps/app", "base-x", "=5.0.1")
        .unwrap()
        .expect("bs58@6 should resolve base-x@5");
    assert_eq!(app_base_x.key, "base-x@5.0.1");
}

// Regression test for https://github.com/vercel/turborepo/issues/13101
// When a patched package exists at two versions in the prune closure, the
// patched hoisted version must be preserved and patchedDependencies must not
// be dropped.
#[test]
fn test_subgraph_preserves_patched_dependency_when_two_versions_exist() {
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 1,
        "configVersion": 1,
        "workspaces": {
            "": {
                "name": "turbo-prune-patch-repro",
                "devDependencies": {
                    "turbo": "2.9.14"
                }
            },
            "apps/app-a": {
                "name": "app-a",
                "version": "0.0.0",
                "dependencies": {
                    "is-odd": "3.0.1",
                    "pkg-old": "workspace:*"
                }
            },
            "packages/pkg-old": {
                "name": "pkg-old",
                "version": "0.0.0",
                "dependencies": {
                    "is-odd": "2.0.0"
                }
            }
        },
        "patchedDependencies": {
            "is-odd@3.0.1": "patches/is-odd@3.0.1.patch"
        },
        "packages": {
            "app-a": ["app-a@workspace:apps/app-a"],
            "is-number": ["is-number@6.0.0", "", {}, "sha512-is-number-6"],
            "is-odd": ["is-odd@3.0.1", "", { "dependencies": { "is-number": "^6.0.0" } }, "sha512-is-odd-3"],
            "pkg-old": ["pkg-old@workspace:packages/pkg-old"],
            "pkg-old/is-odd": ["is-odd@2.0.0", "", { "dependencies": { "is-number": "^4.0.0" } }, "sha512-is-odd-2"],
            "pkg-old/is-odd/is-number": ["is-number@4.0.0", "", {}, "sha512-is-number-4"]
        }
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();

    // Simulate lockfile_keys from `turbo prune` (external transitive deps only).
    let lockfile_keys: Vec<String> = [
        "is-number@4.0.0",
        "is-number@6.0.0",
        "is-odd@2.0.0",
        "is-odd@3.0.1",
        "turbo@2.9.14",
    ]
    .into_iter()
    .map(String::from)
    .collect();

    let subgraph = Lockfile::subgraph(
        &lockfile,
        &["apps/app-a".into(), "packages/pkg-old".into()],
        &lockfile_keys,
    )
    .unwrap();

    let encoded = subgraph.encode().unwrap();
    let encoded_str = String::from_utf8(encoded).unwrap();
    let pruned = BunLockfile::from_str(&encoded_str).unwrap();

    assert!(
        pruned
            .data
            .patched_dependencies
            .contains_key("is-odd@3.0.1"),
        "patchedDependencies should retain is-odd@3.0.1, got {:?}",
        pruned.data.patched_dependencies
    );
    assert_eq!(
        pruned.data.packages.get("is-odd").map(|e| e.ident.as_str()),
        Some("is-odd@3.0.1"),
        "hoisted is-odd should remain the patched 3.0.1 version, got {:?}",
        pruned.data.packages.get("is-odd")
    );
    assert!(
        pruned.data.packages.contains_key("pkg-old/is-odd"),
        "nested is-odd@2.0.0 should remain under pkg-old, packages: {:?}",
        pruned
            .data
            .packages
            .iter()
            .filter(|(k, _)| k.contains("is-odd"))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        pruned
            .data
            .packages
            .get("pkg-old/is-odd")
            .map(|e| e.ident.as_str()),
        Some("is-odd@2.0.0")
    );
}

// When the patched hoisted version is missing from lockfile_keys but still
// required by a workspace importer, prune must retain the patch and the
// patched version instead of promoting the nested alternative.
#[test]
fn test_subgraph_preserves_patch_when_patched_version_missing_from_lockfile_keys() {
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 1,
        "configVersion": 1,
        "workspaces": {
            "": {
                "name": "turbo-prune-patch-repro",
                "devDependencies": {
                    "turbo": "2.9.14"
                }
            },
            "apps/app-a": {
                "name": "app-a",
                "version": "0.0.0",
                "dependencies": {
                    "is-odd": "^3.0.1",
                    "pkg-old": "workspace:*"
                }
            },
            "packages/pkg-old": {
                "name": "pkg-old",
                "version": "0.0.0",
                "dependencies": {
                    "is-odd": "2.0.0"
                }
            }
        },
        "patchedDependencies": {
            "is-odd@3.0.1": "patches/is-odd@3.0.1.patch"
        },
        "packages": {
            "app-a": ["app-a@workspace:apps/app-a"],
            "is-number": ["is-number@6.0.0", "", {}, "sha512-is-number-6"],
            "is-odd": ["is-odd@3.0.1", "", { "dependencies": { "is-number": "^6.0.0" } }, "sha512-is-odd-3"],
            "pkg-old": ["pkg-old@workspace:packages/pkg-old"],
            "pkg-old/is-odd": ["is-odd@2.0.0", "", { "dependencies": { "is-number": "^4.0.0" } }, "sha512-is-odd-2"],
            "pkg-old/is-odd/is-number": ["is-number@4.0.0", "", {}, "sha512-is-number-4"]
        }
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();

    // Omit is-odd@3.0.1 from lockfile_keys, as can happen when only the nested
    // version appears in the package graph's transitive external dependencies.
    let lockfile_keys: Vec<String> = ["is-number@4.0.0", "is-odd@2.0.0", "turbo@2.9.14"]
        .into_iter()
        .map(String::from)
        .collect();

    let subgraph = Lockfile::subgraph(
        &lockfile,
        &["apps/app-a".into(), "packages/pkg-old".into()],
        &lockfile_keys,
    )
    .unwrap();

    let encoded = subgraph.encode().unwrap();
    let encoded_str = String::from_utf8(encoded).unwrap();
    let pruned = BunLockfile::from_str(&encoded_str).unwrap();

    assert!(
        pruned
            .data
            .patched_dependencies
            .contains_key("is-odd@3.0.1"),
        "patchedDependencies should retain is-odd@3.0.1, got {:?}",
        pruned.data.patched_dependencies
    );
    assert_eq!(
        pruned.data.packages.get("is-odd").map(|e| e.ident.as_str()),
        Some("is-odd@3.0.1"),
        "hoisted is-odd should remain the patched 3.0.1 version, got {:?}",
        pruned.data.packages.get("is-odd")
    );
    assert!(
        pruned.data.packages.contains_key("pkg-old/is-odd"),
        "nested is-odd@2.0.0 should remain under pkg-old"
    );
}

// A patched entry carries `+<patch path>` in the version reported for
// cache identity. That suffix is not valid SemVer, so a range check run
// against it parsed nothing and accepted every range, letting a patched
// hoisted version shadow an incompatible nested one.
#[test]
fn test_patched_hoisted_does_not_match_incompatible_nested_range() {
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 1,
        "workspaces": {
            "": { "name": "repro" },
            "apps/api": {
                "name": "api",
                "dependencies": { "is-odd": "3.0.1" }
            },
            "apps/web": {
                "name": "web",
                "dependencies": { "is-even": "1.0.0" }
            }
        },
        "patchedDependencies": {
            "is-odd@3.0.1": "patches/is-odd@3.0.1.patch"
        },
        "packages": {
            "api": ["api@workspace:apps/api"],
            "web": ["web@workspace:apps/web"],
            "is-odd": ["is-odd@3.0.1", "", { "dependencies": { "is-number": "^6.0.0" } }, "sha512-v3=="],
            "is-number": ["is-number@6.0.0", "", {}, "sha512-n6=="],
            "is-even": ["is-even@1.0.0", "", { "dependencies": { "is-odd": "^0.1.2" } }, "sha512-even=="],
            "is-even/is-odd": ["is-odd@0.1.2", "", { "dependencies": { "is-number": "^3.0.0" } }, "sha512-v0=="],
            "is-even/is-odd/is-number": ["is-number@3.0.0", "", {}, "sha512-n3=="]
        }
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();

    let nested = lockfile
        .resolve_package("apps/web", "is-odd", "^0.1.2")
        .unwrap()
        .expect("is-even's is-odd@^0.1.2 must resolve to the nested 0.1.2");
    assert_eq!(nested.key, "is-odd@0.1.2");
    assert_eq!(nested.version, "0.1.2");

    // The patched hoisted entry still serves the range that selects it, and
    // keeps reporting its patch for cache identity.
    let patched = lockfile
        .resolve_package("apps/api", "is-odd", "3.0.1")
        .unwrap()
        .expect("is-odd@3.0.1 resolves for the workspace that depends on it");
    assert_eq!(patched.key, "is-odd@3.0.1");
    assert_eq!(patched.version, "3.0.1+patches/is-odd@3.0.1.patch");

    // Pruning the workspace that only reaches is-odd@0.1.2 must not drag in
    // the patched 3.0.1, and must keep the 0.1.2 subtree it needs.
    let pruned = prune_to_string(&lockfile, "apps/web", &[("is-even", "1.0.0")]);
    let pruned_lockfile = BunLockfile::from_str(&pruned).unwrap();
    assert_eq!(
        pruned_lockfile
            .data
            .packages
            .get("is-odd")
            .map(|e| e.ident.as_str()),
        Some("is-odd@0.1.2"),
        "pruned is-odd should be the nested 0.1.2, got:\n{pruned}"
    );
    assert_eq!(
        pruned_lockfile
            .data
            .packages
            .get("is-number")
            .map(|e| e.ident.as_str()),
        Some("is-number@3.0.0"),
        "is-odd@0.1.2's is-number@3.0.0 should be kept, got:\n{pruned}"
    );
    assert!(
        pruned_lockfile.data.patched_dependencies.is_empty(),
        "the patch for the pruned is-odd@3.0.1 should be dropped, got:\n{pruned}"
    );
}

#[test]
fn test_parses_v2_lockfile_and_resolves_workspace_and_external() {
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 2,
        "configVersion": 1,
        "workspaces": {
            "": {
                "name": "root",
                "devDependencies": { "is-odd": "3.0.1" },
            },
            "packages/a": {
                "name": "a",
                "version": "0.0.0",
                "dependencies": { "is-number": "^6.0.0" },
            },
        },
        "packages": {
            "a": ["a@workspace:packages/a"],
            "is-number": ["is-number@6.0.0", "", {}, "sha512-stub"],
            "is-odd": [
                "is-odd@3.0.1",
                "",
                { "dependencies": { "is-number": "^6.0.0" } },
                "sha512-stub",
            ],
        },
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).expect("Bun lockfileVersion 2 should parse");
    assert_eq!(lockfile.data.lockfile_version, 2);
    assert_eq!(lockfile.data.config_version, Some(1));

    // Workspace-direct resolution (the V1 optimization path) is gated on
    // `lockfile_version >= 1`, so it must keep firing for V2.
    // `VersionSpec::Workspace` is parsed from a bare workspace path; matches
    // how every other test exercises it.
    let workspace_dep = lockfile
        .resolve_package("", "a", "packages/a")
        .unwrap()
        .expect("workspace dep resolves on V2");
    assert_eq!(workspace_dep.key, "a@0.0.0");

    // Hoisted external resolution is shared with V1; spot-check one entry.
    let external = lockfile
        .resolve_package("packages/a", "is-number", "^6.0.0")
        .unwrap()
        .expect("hoisted external resolves on V2");
    assert_eq!(external.version, "6.0.0");
}

/// Regression for a 3-level nested version split that `turbo prune` drops.
///
/// `@vite-pwa/nuxt@1` depends on `pathe@^1` (direct) AND `@nuxt/kit@^3`, while
/// the workspace also depends on `@nuxt/kit@^4`. The hoisted `@nuxt/kit@4`
/// keeps `@nuxt/kit@3` nested under `@vite-pwa/nuxt`, and that nested
/// `@nuxt/kit@3` needs `pathe@^2` — recorded at the 3-level key
/// `@vite-pwa/nuxt/@nuxt/kit/pathe`. Prune must preserve that key, otherwise
/// bun resolves the nested `@nuxt/kit@3`'s pathe to the nearest ancestor
/// `@vite-pwa/nuxt/pathe@1.1.2` (wrong major).
#[test]
fn test_prune_preserves_three_level_nested_version() {
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 1,
        "workspaces": {
            "": { "name": "root" },
            "apps/web": {
                "name": "web",
                "dependencies": {
                    "@nuxt/kit": "^4.4.8",
                    "@vite-pwa/nuxt": "1.1.1"
                }
            }
        },
        "packages": {
            "@nuxt/kit": ["@nuxt/kit@4.4.8", "", { "dependencies": { "pathe": "^2.0.3" } }, "sha512-a"],
            "@vite-pwa/nuxt": ["@vite-pwa/nuxt@1.1.1", "", { "dependencies": { "@nuxt/kit": "^3.9.0", "pathe": "^1.1.1" } }, "sha512-b"],
            "pathe": ["pathe@2.0.3", "", {}, "sha512-c"],
            "@vite-pwa/nuxt/@nuxt/kit": ["@nuxt/kit@3.21.8", "", { "dependencies": { "pathe": "^2.0.3" } }, "sha512-d"],
            "@vite-pwa/nuxt/pathe": ["pathe@1.1.2", "", {}, "sha512-e"],
            "@vite-pwa/nuxt/@nuxt/kit/pathe": ["pathe@2.0.3", "", {}, "sha512-c"]
        }
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();

    let unresolved_deps: std::collections::BTreeMap<String, String> = [
        ("@nuxt/kit".to_string(), "^4.4.8".to_string()),
        ("@vite-pwa/nuxt".to_string(), "1.1.1".to_string()),
    ]
    .into_iter()
    .collect();
    let closure = crate::transitive_closure(&lockfile, "apps/web", unresolved_deps, false).unwrap();
    let package_idents: Vec<String> = closure.iter().map(|pkg| pkg.key.clone()).collect();

    let subgraph = lockfile
        .subgraph(&["apps/web".into()], &package_idents)
        .unwrap();
    let pruned = subgraph.lockfile().unwrap();

    assert!(
        pruned
            .packages
            .contains_key("@vite-pwa/nuxt/@nuxt/kit/pathe"),
        "3-level nested pathe@2.0.3 must be preserved so the nested @nuxt/kit@3 resolves pathe@2, \
         not the sibling @vite-pwa/nuxt/pathe@1.1.2. pruned pathe keys: {:?}",
        pruned
            .packages
            .keys()
            .filter(|k| k.ends_with("pathe"))
            .collect::<Vec<_>>()
    );
}

// https://github.com/vercel/turborepo/issues/13204
// A scoped package like "@types/webpack" whose unscoped name matches one of
// its own dependencies ("webpack") must not be treated as a nested entry for
// that dependency. The parent-chain walk previously split "@types/webpack" at
// the scope separator, found the "@types/webpack" entry under the bogus
// ancestor key "@types" + "/webpack", and pinned the webpack dependency to
// @types/webpack's version, dropping webpack from the pruned lockfile.
#[test]
fn test_scoped_package_name_not_mistaken_for_nested_entry() {
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 1,
        "workspaces": {
            "": {
                "name": "test-root"
            },
            "packages/app": {
                "name": "app",
                "version": "0.0.0",
                "dependencies": {
                    "@types/webpack": "5.28.5"
                }
            }
        },
        "packages": {
            "@types/webpack": ["@types/webpack@5.28.5", "", {
                "dependencies": {
                    "tapable": "^2.2.0",
                    "webpack": "^5"
                }
            }, "sha512-types-webpack"],
            "tapable": ["tapable@2.3.3", "", {}, "sha512-tapable"],
            "webpack": ["webpack@5.108.3", "", {
                "dependencies": {
                    "tapable": "^2.3.0"
                }
            }, "sha512-webpack"]
        }
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();

    // The webpack dependency of @types/webpack must keep its original spec
    // instead of being pinned to @types/webpack's own version.
    let deps = lockfile
        .all_dependencies("@types/webpack@5.28.5")
        .unwrap()
        .expect("@types/webpack should have dependencies");
    assert_eq!(deps.get("webpack"), Some(&"^5".to_string()));

    let unresolved_deps: std::collections::BTreeMap<String, String> =
        [("@types/webpack".to_string(), "5.28.5".to_string())]
            .into_iter()
            .collect();
    let closure =
        crate::transitive_closure(&lockfile, "packages/app", unresolved_deps, false).unwrap();

    assert!(
        closure.iter().any(|pkg| pkg.key == "webpack@5.108.3"),
        "webpack should be in the transitive closure of @types/webpack"
    );

    let subgraph = <BunLockfile as crate::Lockfile>::subgraph(
        &lockfile,
        &["packages/app".into()],
        &closure
            .iter()
            .map(|pkg| pkg.key.clone())
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let encoded = subgraph.encode().unwrap();
    let encoded_str = String::from_utf8(encoded).unwrap();
    let pruned = BunLockfile::from_str(&encoded_str).unwrap();

    assert!(
        pruned.data.packages.contains_key("webpack"),
        "webpack must remain in the pruned lockfile"
    );
}

// Regression test for https://github.com/vercel/turborepo/issues/13233
// When a dependency is resolved from an ancestor scope of its source key
// (e.g. `@headlessui/react/@floating-ui/react/@floating-ui/utils` providing
// `@floating-ui/utils` for a deeply nested `@floating-ui/dom`), the entry must
// not be copied into the pruned lockfile under that stale ancestor key once
// the dependent has been renamed by promotion/de-aliasing. Bun rejects the
// resulting lockfile because the dependent can no longer resolve the
// dependency.
#[test]
fn test_subgraph_relocates_ancestor_scoped_dep_for_renamed_dependent() {
    let contents = serde_json::to_string(&json!({
            "lockfileVersion": 1,
            "configVersion": 1,
            "workspaces": {
                "": {
                    "name": "test-monorepo"
                },
                "packages/app": {
                    "name": "app",
                    "dependencies": {
                        "@radix-ui/react-popper": "1.2.8"
                    }
                },
                "packages/other": {
                    "name": "other",
                    "dependencies": {
                        "@floating-ui/core": "1.7.5",
                        "@floating-ui/dom": "1.7.6",
                        "@floating-ui/react": "0.27.19",
                        "@floating-ui/react-dom": "2.1.8",
                        "@floating-ui/utils": "0.2.11",
                        "@headlessui/react": "2.2.0"
                    }
                }
            },
            "packages": {
                "@floating-ui/core": ["@floating-ui/core@1.7.5", "", { "dependencies": { "@floating-ui/utils": "^0.2.11" } }, "sha512-core175"],
                "@floating-ui/dom": ["@floating-ui/dom@1.7.6", "", { "dependencies": { "@floating-ui/core": "^1.7.5", "@floating-ui/utils": "^0.2.11" } }, "sha512-dom176"],
                "@floating-ui/react": ["@floating-ui/react@0.27.19", "", { "dependencies": { "@floating-ui/react-dom": "^2.1.8", "@floating-ui/utils": "^0.2.11" } }, "sha512-react02719"],
                "@floating-ui/react-dom": ["@floating-ui/react-dom@2.1.8", "", { "dependencies": { "@floating-ui/dom": "^1.7.6" } }, "sha512-reactdom218"],
                "@floating-ui/utils": ["@floating-ui/utils@0.2.11", "", {}, "sha512-utils0211"],
                "@headlessui/react": ["@headlessui/react@2.2.0", "", { "dependencies": { "@floating-ui/react": "^0.26.16" } }, "sha512-headlessui"],
                "@radix-ui/react-popper": ["@radix-ui/react-popper@1.2.8", "", { "dependencies": { "@floating-ui/react-dom": "^2.0.0" } }, "sha512-popper"],
                "app": ["app@workspace:packages/app"],
                "other": ["other@workspace:packages/other"],
                "@headlessui/react/@floating-ui/react": ["@floating-ui/react@0.26.16", "", { "dependencies": { "@floating-ui/react-dom": "^2.1.0", "@floating-ui/utils": "^0.2.0" } }, "sha512-react02616"],
                "@radix-ui/react-popper/@floating-ui/react-dom": ["@floating-ui/react-dom@2.1.7", "", { "dependencies": { "@floating-ui/dom": "^1.7.5" } }, "sha512-reactdom217"],
                "@headlessui/react/@floating-ui/react/@floating-ui/react-dom": ["@floating-ui/react-dom@2.1.7", "", { "dependencies": { "@floating-ui/dom": "^1.7.5" } }, "sha512-reactdom217"],
                "@headlessui/react/@floating-ui/react/@floating-ui/utils": ["@floating-ui/utils@0.2.10", "", {}, "sha512-utils0210"],
                "@radix-ui/react-popper/@floating-ui/react-dom/@floating-ui/dom": ["@floating-ui/dom@1.7.5", "", { "dependencies": { "@floating-ui/core": "^1.7.4", "@floating-ui/utils": "^0.2.10" } }, "sha512-dom175"],
                "@headlessui/react/@floating-ui/react/@floating-ui/react-dom/@floating-ui/dom": ["@floating-ui/dom@1.7.5", "", { "dependencies": { "@floating-ui/core": "^1.7.4", "@floating-ui/utils": "^0.2.10" } }, "sha512-dom175"],
                "@radix-ui/react-popper/@floating-ui/react-dom/@floating-ui/dom/@floating-ui/core": ["@floating-ui/core@1.7.4", "", { "dependencies": { "@floating-ui/utils": "^0.2.10" } }, "sha512-core174"],
                "@radix-ui/react-popper/@floating-ui/react-dom/@floating-ui/dom/@floating-ui/utils": ["@floating-ui/utils@0.2.10", "", {}, "sha512-utils0210"],
                "@headlessui/react/@floating-ui/react/@floating-ui/react-dom/@floating-ui/dom/@floating-ui/core": ["@floating-ui/core@1.7.4", "", { "dependencies": { "@floating-ui/utils": "^0.2.10" } }, "sha512-core174"]
            }
        }))
        .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();
    let mut app_deps = std::collections::BTreeMap::new();
    app_deps.insert("@radix-ui/react-popper".to_string(), "1.2.8".to_string());

    let closure = crate::transitive_closure(&lockfile, "packages/app", app_deps, false).unwrap();
    let package_idents: Vec<String> = closure.iter().map(|pkg| pkg.key.clone()).collect();
    let subgraph = lockfile
        .subgraph(&["packages/app".into()], &package_idents)
        .unwrap();
    let data = subgraph.lockfile().unwrap();

    // Every nested key must still have its parent chain in the lockfile.
    for key in data.packages.keys() {
        if let Some(parent) = PackageKey::parse(key).parent() {
            assert!(
                data.packages.contains_key(&parent),
                "nested key {key} is unreachable: parent {parent} is missing"
            );
        }
    }

    // Every declared dependency must resolve the way bun does: direct nested
    // entry, then ancestor scopes, then top-level.
    for (key, entry) in &data.packages {
        let Some(info) = &entry.info else { continue };
        for dep_name in info.dependencies.keys() {
            let mut resolved = data.packages.contains_key(&format!("{key}/{dep_name}"));
            let mut scope = PackageKey::parse(key).parent();
            while !resolved && let Some(parent) = scope {
                resolved = data.packages.contains_key(&format!("{parent}/{dep_name}"));
                scope = PackageKey::parse(&parent).parent();
            }
            resolved = resolved || data.packages.contains_key(dep_name.as_str());
            assert!(
                resolved,
                "package {key} cannot resolve dependency {dep_name}"
            );
        }
    }
}

// Regression test for https://github.com/vercel/turborepo/issues/15079
// Promoting a nested entry to the top level must keep its dependencies that
// were only resolvable from the entry's old parent scope. Otherwise bun
// resolves them from the top level, where a different version may sit outside
// the promoted package's declared range.
#[test]
fn test_promoted_nested_entry_keeps_its_dependency_version() {
    let contents = serde_json::to_string(&json!({
            "lockfileVersion": 1,
            "configVersion": 1,
            "workspaces": {
                "": {
                    "name": "test-monorepo"
                },
                "apps/cli": {
                    "name": "cli",
                    "dependencies": {
                        "chalk": "5.6.2",
                        "ora": "5.4.1"
                    }
                },
                "apps/web": {
                    "name": "web",
                    "dependencies": {
                        "log-symbols": "7.0.1"
                    }
                }
            },
            "packages": {
                "chalk": ["chalk@5.6.2", "", {}, "sha512-chalk5"],
                "cli": ["cli@workspace:apps/cli"],
                "log-symbols": ["log-symbols@7.0.1", "", {}, "sha512-ls7"],
                "ora": ["ora@5.4.1", "", { "dependencies": { "chalk": "^4.1.0", "log-symbols": "^4.1.0" } }, "sha512-ora5"],
                "ora/chalk": ["chalk@4.1.2", "", {}, "sha512-chalk4"],
                "ora/log-symbols": ["log-symbols@4.1.0", "", { "dependencies": { "chalk": "^4.1.0" } }, "sha512-ls4"],
                "web": ["web@workspace:apps/web"]
            }
        }))
        .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();
    let pruned = prune_to_string(
        &lockfile,
        "apps/cli",
        &[("chalk", "5.6.2"), ("ora", "5.4.1")],
    );
    let pruned = BunLockfile::from_str(&pruned).unwrap();

    assert_eq!(
        pruned.data.packages["log-symbols"].ident, "log-symbols@4.1.0",
        "the nested log-symbols@4 should be promoted to the top level"
    );

    // Bun resolves each dependency by walking up from the dependent's key and
    // taking the first entry with a matching name, so every declared range has
    // to be satisfied by the entry that walk lands on.
    for (key, entry) in &pruned.data.packages {
        let Some(info) = &entry.info else { continue };
        for (dep_name, dep_spec) in &info.dependencies {
            let mut scope = Some(key.clone());
            let mut resolved = None;
            while resolved.is_none()
                && let Some(scope_key) = scope
            {
                resolved = pruned.data.packages.get(&format!("{scope_key}/{dep_name}"));
                scope = PackageKey::parse(&scope_key).parent();
            }
            let resolved = resolved
                .or_else(|| pruned.data.packages.get(dep_name.as_str()))
                .unwrap_or_else(|| panic!("{key} cannot resolve dependency {dep_name}"));
            assert!(
                pruned.version_satisfies_spec(resolved.version(), dep_spec),
                "{key} resolves {dep_name} to {} for {dep_name}@{dep_spec}",
                resolved.version()
            );
        }
    }
}

/// Prunes `lockfile` down to `workspace` and the closure of `deps`, then
/// encodes the result the way `turbo prune` writes bun.lock.
fn prune_to_string(lockfile: &BunLockfile, workspace: &str, deps: &[(&str, &str)]) -> String {
    let deps: std::collections::BTreeMap<String, String> = deps
        .iter()
        .map(|(name, version)| (name.to_string(), version.to_string()))
        .collect();
    let closure = crate::transitive_closure(lockfile, workspace, deps, false).unwrap();
    let package_idents: Vec<String> = closure.iter().map(|pkg| pkg.key.clone()).collect();
    let subgraph =
        <BunLockfile as crate::Lockfile>::subgraph(lockfile, &[workspace.into()], &package_idents)
            .unwrap();
    String::from_utf8(subgraph.encode().unwrap()).unwrap()
}

// Bun writes lockfileVersion 3 when `overrides` contains nested rules, which
// are stored as object values. Bun's `--frozen-lockfile` compares the whole
// overrides set against the root package.json (which prune copies verbatim),
// so the section has to survive prune byte-for-byte, nested rules included.
#[test]
fn test_parses_v3_lockfile_with_nested_overrides() {
    let overrides = json!({
        "lodash": "4.17.21",
        "micromatch": {
            ".": "4.0.5",
            "picomatch": "2.3.2",
        },
        "webpack@^4": {
            "terser": "4.8.1",
        },
    });
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 3,
        "configVersion": 1,
        "workspaces": {
            "": {
                "name": "root",
                "dependencies": {
                    "picomatch": "2.2.0",
                },
            },
            "packages/app": {
                "name": "app",
                "dependencies": {
                    "lodash": "^4.0.0",
                    "micromatch": "^4.0.0",
                    "webpack": "^4.0.0",
                },
            },
            "packages/other": {
                "name": "other",
                "dependencies": {
                    "is-odd": "3.0.1",
                },
            },
        },
        "overrides": overrides,
        "packages": {
            "app": ["app@workspace:packages/app"],
            "is-odd": ["is-odd@3.0.1", "", {}, "sha512-is-odd"],
            "lodash": ["lodash@4.17.21", "", {}, "sha512-lodash"],
            "micromatch": ["micromatch@4.0.5", "", { "dependencies": { "picomatch": "^2.2.0" } }, "sha512-micromatch"],
            "micromatch/picomatch": ["picomatch@2.3.2", "", {}, "sha512-picomatch-232"],
            "other": ["other@workspace:packages/other"],
            "picomatch": ["picomatch@2.2.0", "", {}, "sha512-picomatch-220"],
            "terser": ["terser@4.8.1", "", {}, "sha512-terser"],
            "webpack": ["webpack@4.47.0", "", { "dependencies": { "terser": "^4.0.0" } }, "sha512-webpack"],
        },
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).expect("lockfileVersion 3 should parse");
    assert_eq!(lockfile.data.lockfile_version, 3);
    let expected_overrides: Map<String, OverrideValue> = serde_json::from_value(overrides).unwrap();
    assert_eq!(lockfile.data.overrides, expected_overrides);

    // Flat rules and the parent's own "." rule apply; a nested child rule and a
    // rule keyed by a parent range do not (Bun materializes those as nested
    // lockfile keys, which resolution follows on its own).
    assert_eq!(lockfile.apply_overrides("lodash", "^4.0.0"), "4.17.21");
    assert_eq!(lockfile.apply_overrides("micromatch", "^4.0.0"), "4.0.5");
    assert_eq!(lockfile.apply_overrides("picomatch", "^2.2.0"), "^2.2.0");
    assert_eq!(lockfile.apply_overrides("webpack", "^4.0.0"), "^4.0.0");
    assert_eq!(lockfile.apply_overrides("terser", "^4.0.0"), "^4.0.0");

    let micromatch = lockfile
        .resolve_package("packages/app", "micromatch", "^4.0.0")
        .unwrap()
        .unwrap();
    assert_eq!(micromatch.key, "micromatch@4.0.5");
    let deps = lockfile
        .all_dependencies("micromatch@4.0.5")
        .unwrap()
        .unwrap();
    assert_eq!(deps.len(), 1);
    let (dependency, spec) = deps.iter().next().expect("micromatch has a dependency");
    let resolved = lockfile
        .resolve_package("packages/app", dependency, spec)
        .unwrap()
        .expect("micromatch's dependency resolves");
    assert_eq!(
        resolved.key, "picomatch@2.3.2",
        "micromatch resolves picomatch to its nested entry"
    );

    let pruned = prune_to_string(
        &lockfile,
        "packages/app",
        &[
            ("lodash", "^4.0.0"),
            ("micromatch", "^4.0.0"),
            ("webpack", "^4.0.0"),
        ],
    );
    assert!(
        pruned.starts_with("{\n  \"lockfileVersion\": 3,\n"),
        "pruned lockfile should keep version 3:\n{pruned}"
    );
    assert!(
        pruned.contains(
            "  \"overrides\": {\n    \"lodash\": \"4.17.21\",\n    \"micromatch\": {\n      \".\": \
             \"4.0.5\",\n      \"picomatch\": \"2.3.2\",\n    },\n    \"webpack@^4\": {\n      \
             \"terser\": \"4.8.1\",\n    },\n  },\n"
        ),
        "nested overrides should be written in bun's format:\n{pruned}"
    );

    let reparsed = BunLockfile::from_str(&pruned).expect("pruned v3 lockfile should reparse");
    assert_eq!(reparsed.data.lockfile_version, 3);
    assert_eq!(reparsed.data.overrides, expected_overrides);
    assert_eq!(
        reparsed.data.packages["micromatch/picomatch"].ident,
        "picomatch@2.3.2"
    );
    assert_eq!(reparsed.data.packages["picomatch"].ident, "picomatch@2.2.0");
    assert!(!reparsed.data.packages.contains_key("is-odd"));
}

// Bun accepts object overrides at every lockfile version on read; a lockfile
// that fails the version 2 invariants but has nested rules is written as
// version 1 with objects in it.
#[test]
fn test_object_overrides_parse_at_older_lockfile_versions() {
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 1,
        "workspaces": { "": { "name": "root" } },
        "overrides": { "webpack": { "terser": "4.8.1" } },
        "packages": {},
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();
    assert_eq!(lockfile.apply_overrides("webpack", "^4"), "^4");
    assert_eq!(lockfile.apply_overrides("terser", "^4"), "^4");
    let encoded = String::from_utf8(lockfile.encode().unwrap()).unwrap();
    assert!(encoded.contains("\"webpack\": {\n      \"terser\": \"4.8.1\",\n    },"));
}

#[test]
fn test_newer_lockfile_versions_are_accepted_and_preserved() {
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 4,
        "workspaces": { "": { "name": "root" } },
        "packages": {},
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).expect("newer versions should parse");
    assert_eq!(lockfile.data.lockfile_version, 4);
    let encoded = String::from_utf8(lockfile.encode().unwrap()).unwrap();
    assert!(encoded.starts_with("{\n  \"lockfileVersion\": 4,\n"));

    let v3 =
        BunLockfile::from_str(&contents.replace("\"lockfileVersion\":4", "\"lockfileVersion\":3"))
            .unwrap();
    assert!(
        crate::Lockfile::global_change(&lockfile, &v3),
        "a version change is still a global change"
    );
}

#[test]
fn test_negative_lockfile_version_is_rejected() {
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": -1,
        "workspaces": { "": { "name": "root" } },
        "packages": {},
    }))
    .unwrap();

    assert!(matches!(
        BunLockfile::from_str(&contents),
        Err(crate::Error::UnsupportedBunVersion(-1))
    ));
}

// Bun diffs the lockfile's trustedDependencies against the ones declared in
// package.json on every install; prune copies the root package.json verbatim,
// so the lockfile section has to be copied verbatim too.
#[test]
fn test_prune_preserves_trusted_dependencies() {
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 1,
        "workspaces": {
            "": { "name": "root" },
            "packages/app": {
                "name": "app",
                "dependencies": { "esbuild": "0.25.0" },
            },
            "packages/other": {
                "name": "other",
                "dependencies": { "sharp": "0.34.0" },
            },
        },
        "trustedDependencies": ["esbuild", "sharp"],
        "packages": {
            "app": ["app@workspace:packages/app"],
            "esbuild": ["esbuild@0.25.0", "", {}, "sha512-esbuild"],
            "other": ["other@workspace:packages/other"],
            "sharp": ["sharp@0.34.0", "", {}, "sha512-sharp"],
        },
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();
    let pruned = prune_to_string(&lockfile, "packages/app", &[("esbuild", "0.25.0")]);

    assert!(
        pruned.contains("  \"trustedDependencies\": [\n    \"esbuild\",\n    \"sharp\",\n  ],\n"),
        "trustedDependencies should be copied verbatim:\n{pruned}"
    );
    let reparsed = BunLockfile::from_str(&pruned).unwrap();
    assert_eq!(reparsed.data.trusted_dependencies, ["esbuild", "sharp"]);
    assert!(!reparsed.data.packages.contains_key("sharp"));
}

// Bun links workspace bins from the `bin`/`binDir` fields of the workspace
// entries, so a pruned lockfile without them installs the workspaces with no
// bins.
#[test]
fn test_prune_preserves_workspace_bins() {
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 1,
        "workspaces": {
            "": {},
            "packages/cli": {
                "name": "cli",
                "version": "1.0.0",
                "bin": { "cli": "bin/cli.js", "cli-dev": "bin/dev.js" },
                "dependencies": { "scripts": "workspace:*", "tool": "workspace:*" },
            },
            "packages/scripts": {
                "name": "scripts",
                "version": "1.0.0",
                "binDir": "scripts",
            },
            "packages/tool": {
                "name": "tool",
                "version": "1.0.0",
                "bin": "tool.js",
            },
            "packages/unrelated": {
                "name": "unrelated",
                "bin": "unrelated.js",
            },
        },
        "packages": {
            "cli": ["cli@workspace:packages/cli"],
            "scripts": ["scripts@workspace:packages/scripts"],
            "tool": ["tool@workspace:packages/tool"],
            "unrelated": ["unrelated@workspace:packages/unrelated"],
        },
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();
    assert_eq!(lockfile.data.workspaces[""].name, "");
    assert_eq!(
        lockfile.data.workspaces["packages/tool"].bin,
        Some(json!("tool.js"))
    );

    let subgraph = <BunLockfile as crate::Lockfile>::subgraph(
        &lockfile,
        &[
            "packages/cli".into(),
            "packages/scripts".into(),
            "packages/tool".into(),
        ],
        &[],
    )
    .unwrap();
    let pruned = String::from_utf8(subgraph.encode().unwrap()).unwrap();

    assert!(
        pruned.contains(
            "    \"packages/cli\": {\n      \"name\": \"cli\",\n      \"version\": \"1.0.0\",\n      \
             \"bin\": {\n        \"cli\": \"bin/cli.js\",\n        \"cli-dev\": \"bin/dev.js\",\n      \
             },\n      \"dependencies\": {\n"
        ),
        "object bin should be preserved:\n{pruned}"
    );
    assert!(
        pruned.contains("      \"binDir\": \"scripts\",\n"),
        "binDir should be preserved:\n{pruned}"
    );
    assert!(
        pruned.contains("      \"bin\": \"tool.js\",\n"),
        "string bin should be preserved:\n{pruned}"
    );
    assert!(
        !pruned.contains("unrelated"),
        "unrelated workspace should be pruned:\n{pruned}"
    );

    let reparsed = BunLockfile::from_str(&pruned).unwrap();
    for path in ["", "packages/cli", "packages/scripts", "packages/tool"] {
        assert_eq!(
            reparsed.data.workspaces[path], lockfile.data.workspaces[path],
            "workspace entry for {path:?} should round-trip"
        );
    }
}

// Bun omits the root workspace's `name` when the root package.json has none.
#[test]
fn test_root_workspace_without_name_round_trips() {
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 1,
        "workspaces": {
            "": {
                "dependencies": { "is-odd": "3.0.1" },
            },
        },
        "packages": {
            "is-odd": ["is-odd@3.0.1", "", {}, "sha512-is-odd"],
        },
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).expect("root workspace name is optional");
    let resolved = lockfile
        .resolve_package("", "is-odd", "3.0.1")
        .unwrap()
        .unwrap();
    assert_eq!(resolved.key, "is-odd@3.0.1");

    let pruned = prune_to_string(&lockfile, "", &[("is-odd", "3.0.1")]);
    assert!(
        pruned.contains(
            "  \"workspaces\": {\n    \"\": {\n      \"dependencies\": {\n        \"is-odd\": \
             \"3.0.1\",\n      },\n    },\n  },\n"
        ),
        "root entry should be written without a name:\n{pruned}"
    );
    assert!(BunLockfile::from_str(&pruned).is_ok());
}

// git and github entries carry an optional 4th element pinning the packed
// checkout: [ident, INFO, bun-tag, integrity]. Dropping it silently removes
// the content pin from the pruned lockfile.
#[test]
fn test_prune_preserves_git_integrity() {
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 1,
        "workspaces": {
            "": { "name": "root" },
            "packages/app": {
                "name": "app",
                "dependencies": {
                    "from-git": "git+https://github.com/user/from-git.git#v1",
                    "from-github": "github:user/from-github#abc123",
                    "legacy": "github:user/legacy#def456",
                },
            },
        },
        "packages": {
            "app": ["app@workspace:packages/app"],
            "from-git": [
                "from-git@git+https://github.com/user/from-git.git#0123456789abcdef",
                { "dependencies": { "is-odd": "3.0.1" } },
                "0123456789abcdef",
                "sha512-from-git",
            ],
            "from-github": ["from-github@github:user/from-github#abc123", {}, "abc123", "sha512-from-github"],
            "is-odd": ["is-odd@3.0.1", "", {}, "sha512-is-odd"],
            "legacy": ["legacy@github:user/legacy#def456", {}, "def456"],
        },
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();
    let from_git = &lockfile.data.packages["from-git"];
    assert_eq!(from_git.checksum.as_deref(), Some("0123456789abcdef"));
    assert_eq!(from_git.integrity.as_deref(), Some("sha512-from-git"));
    assert_eq!(lockfile.data.packages["legacy"].integrity, None);

    let pruned = prune_to_string(
        &lockfile,
        "packages/app",
        &[
            ("from-git", "git+https://github.com/user/from-git.git#v1"),
            ("from-github", "github:user/from-github#abc123"),
            ("legacy", "github:user/legacy#def456"),
        ],
    );
    assert!(
        pruned.contains(
            "    \"from-git\": [\"from-git@git+https://github.com/user/from-git.git#0123456789abcdef\", \
             { \"dependencies\": { \"is-odd\": \"3.0.1\" } }, \"0123456789abcdef\", \
             \"sha512-from-git\"],"
        ),
        "git integrity should be preserved:\n{pruned}"
    );
    assert!(
        pruned.contains(
            "    \"from-github\": [\"from-github@github:user/from-github#abc123\", {}, \
             \"abc123\", \"sha512-from-github\"],"
        ),
        "github integrity should be preserved:\n{pruned}"
    );
    assert!(
        pruned.contains("    \"legacy\": [\"legacy@github:user/legacy#def456\", {}, \"def456\"],"),
        "entries without integrity should stay 3 elements:\n{pruned}"
    );

    let reparsed = BunLockfile::from_str(&pruned).unwrap();
    assert_eq!(reparsed.data.packages, lockfile.data.packages);
}

// Local tarballs are written as [ident, INFO, integrity?] and root
// dependencies as [ident, { bin, binDir }]; Bun rejects either of them in the
// registry 4-tuple shape with "Expected an object".
#[test]
fn test_prune_preserves_local_tarball_and_root_entry_shapes() {
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 1,
        "workspaces": {
            "": {
                "name": "mono",
                "dependencies": {
                    "bar": "./vendor/bar-0.0.2.tgz",
                    "baz": "file:./vendor/baz.tar.gz",
                    "mono-self": "npm:mono@root:",
                    "remote": "https://example.com/remote-1.0.0.tgz",
                    "@scope/self-dir": "*",
                    "self-plain": "*",
                },
            },
        },
        "packages": {
            "@scope/self-dir": ["@scope/self-dir@root:", { "binDir": "bin" }],
            "bar": ["bar@./vendor/bar-0.0.2.tgz", { "dependencies": { "is-odd": "3.0.1" } }, "sha512-bar"],
            "baz": ["baz@./vendor/baz.tar.gz", {}],
            "is-odd": ["is-odd@3.0.1", "", {}, "sha512-is-odd"],
            "mono-self": ["mono@root:", { "bin": { "mono": "cli.js" } }],
            "remote": ["remote@https://example.com/remote-1.0.0.tgz", {}, "sha512-remote"],
            "self-plain": ["self-plain@root:", {}],
        },
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();
    assert_eq!(
        lockfile.data.packages["mono-self"].root,
        Some(RootInfo {
            bin: Some(json!({ "mono": "cli.js" })),
            bin_dir: None,
        })
    );
    assert_eq!(
        lockfile.data.packages["self-plain"].root,
        Some(RootInfo {
            bin: None,
            bin_dir: None,
        })
    );

    let pruned = prune_to_string(
        &lockfile,
        "",
        &[
            ("bar", "./vendor/bar-0.0.2.tgz"),
            ("baz", "file:./vendor/baz.tar.gz"),
            ("mono-self", "npm:mono@root:"),
            ("remote", "https://example.com/remote-1.0.0.tgz"),
            ("@scope/self-dir", "*"),
            ("self-plain", "*"),
        ],
    );

    for expected in [
        "    \"@scope/self-dir\": [\"@scope/self-dir@root:\", { \"binDir\": \"bin\" }],",
        "    \"bar\": [\"bar@./vendor/bar-0.0.2.tgz\", { \"dependencies\": { \"is-odd\": \
         \"3.0.1\" } }, \"sha512-bar\"],",
        "    \"baz\": [\"baz@./vendor/baz.tar.gz\", {}],",
        "    \"is-odd\": [\"is-odd@3.0.1\", \"\", {}, \"sha512-is-odd\"],",
        "    \"mono-self\": [\"mono@root:\", { \"bin\": { \"mono\": \"cli.js\" } }],",
        "    \"remote\": [\"remote@https://example.com/remote-1.0.0.tgz\", {}, \"sha512-remote\"],",
        "    \"self-plain\": [\"self-plain@root:\", {}],",
    ] {
        assert!(
            pruned.contains(expected),
            "expected pruned lockfile to contain:\n{expected}\n\ngot:\n{pruned}"
        );
    }

    let reparsed = BunLockfile::from_str(&pruned).unwrap();
    assert_eq!(reparsed.data.packages, lockfile.data.packages);
}

// Bun copies a dependency's specifier verbatim into the package ident, so a git
// URL's userinfo and a scoped tarball URL both carry `@` after the package
// name. The name ends at the first `@` past an optional scope, not the last
// one: split from the right, the ident names a package nothing looks up.
#[test]
fn test_resolves_nested_entry_whose_url_contains_at() {
    let tar_url = "https://registry.npmjs.org/@scope/tar-pkg/-/tar-pkg-1.0.0.tgz";
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 1,
        "workspaces": {
            "": { "name": "monorepo" },
            "apps/web": {
                "name": "web",
                "dependencies": {
                    "my-pkg": "git+ssh://git@github.com/org/repo.git",
                    "@scope/tar-pkg": tar_url,
                },
            },
        },
        "packages": {
            "my-pkg": ["my-pkg@git+ssh://git@github.com/org/repo.git#abc123", {}, "abc123"],
            "other/@scope/tar-pkg": [
                format!("@scope/tar-pkg@{tar_url}"),
                {},
                "sha512-tar==",
            ],
        },
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();

    let git_resolved = lockfile
        .resolve_package(
            "apps/web",
            "my-pkg",
            "git+ssh://git@github.com/org/repo.git",
        )
        .unwrap()
        .expect("git dependency should resolve");
    assert_eq!(
        git_resolved.version,
        "git+ssh://git@github.com/org/repo.git#abc123"
    );

    let tar_resolved = lockfile
        .resolve_package("apps/web", "@scope/tar-pkg", tar_url)
        .unwrap()
        .expect("nested scoped tarball should resolve");
    assert_eq!(tar_resolved.version, tar_url);
}

// A nested entry whose name has no hoisted counterpart is promoted to the
// package name during prune. Naming it from the wrong `@` renames it to the URL
// prefix, so bun can no longer resolve it from its parent.
#[test]
fn test_prune_promotes_nested_entry_whose_url_contains_at() {
    let tar_url = "https://registry.npmjs.org/@scope/tar-pkg/-/tar-pkg-1.0.0.tgz";
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 1,
        "workspaces": {
            "": { "name": "monorepo" },
            "apps/web": {
                "name": "web",
                "dependencies": { "parent-pkg": "^1.0.0" },
            },
        },
        "packages": {
            "parent-pkg": [
                "parent-pkg@1.0.0",
                { "dependencies": { "@scope/tar-pkg": tar_url } },
                "sha512-parent",
            ],
            "parent-pkg/@scope/tar-pkg": [
                format!("@scope/tar-pkg@{tar_url}"),
                {},
                "sha512-tar==",
            ],
        },
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();
    let pruned = prune_to_string(&lockfile, "apps/web", &[("parent-pkg", "^1.0.0")]);

    assert!(
        pruned.contains(&format!(
            "    \"@scope/tar-pkg\": [\"@scope/tar-pkg@{tar_url}\", {{}}, \"sha512-tar==\"],"
        )),
        "nested entry should be promoted to its package name:\n{pruned}"
    );

    let reparsed = BunLockfile::from_str(&pruned).unwrap();
    assert_eq!(
        reparsed.data.packages["@scope/tar-pkg"].ident,
        format!("@scope/tar-pkg@{tar_url}")
    );
}

// https://github.com/vercel/turborepo/issues/15145
// npm and Bun read a bare version in a dependency entry (`"ms": "2.0.0"`) as an
// exact pin, while Cargo's `VersionReq` reads the same string as `^2.0.0`. With
// a workspace-scoped `ms@2.1.3` in the lockfile, the caret reading made
// `debug@2.6.9`'s pinned `ms` resolve to `2.1.3`, dropping `ms@2.0.0` from the
// pruned lockfile and breaking `bun install --frozen-lockfile` on the output.
#[test]
fn test_exact_dependency_version_is_not_a_caret_range() {
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 1,
        "workspaces": {
            "": { "name": "monorepo" },
            "apps/app-a": {
                "name": "app-a",
                "version": "0.0.0",
                "dependencies": { "ms": "2.0.0" }
            },
            "apps/web": {
                "name": "web",
                "version": "0.0.0",
                "dependencies": { "debug": "2.6.9", "ms": "2.1.3" }
            }
        },
        "packages": {
            "debug": ["debug@2.6.9", "", { "dependencies": { "ms": "2.0.0" } }, "sha512-debug"],
            "ms": ["ms@2.0.0", "", {}, "sha512-ms200"],
            "web/ms": ["ms@2.1.3", "", {}, "sha512-ms213"]
        }
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();

    let pinned = lockfile
        .resolve_package("apps/web", "ms", "2.0.0")
        .unwrap()
        .expect("ms@2.0.0 is in the lockfile");
    assert_eq!(pinned.version, "2.0.0");

    // The workspace's own `ms` range still resolves to the scoped entry.
    let scoped = lockfile
        .resolve_package("apps/web", "ms", "2.1.3")
        .unwrap()
        .expect("ms@2.1.3 is in the lockfile");
    assert_eq!(scoped.version, "2.1.3");

    let workspace_deps: std::collections::BTreeMap<String, String> = [
        ("debug".to_string(), "2.6.9".to_string()),
        ("ms".to_string(), "2.1.3".to_string()),
    ]
    .into_iter()
    .collect();
    let closure = crate::transitive_closure(&lockfile, "apps/web", workspace_deps, false).unwrap();
    let idents: Vec<String> = closure.iter().map(|pkg| pkg.key.clone()).collect();

    let subgraph = lockfile.subgraph(&["apps/web".into()], &idents).unwrap();
    let pruned = subgraph.lockfile().unwrap();

    assert!(
        pruned
            .packages
            .values()
            .any(|entry| entry.ident == "ms@2.0.0"),
        "pruned lockfile must keep ms@2.0.0 for debug@2.6.9's exact pin, got: {:?}",
        pruned
            .packages
            .iter()
            .map(|(key, entry)| (key, entry.ident.as_str()))
            .collect::<Vec<_>>()
    );
}

#[test]
fn test_many_bundled_dependencies_resolve_in_closure() {
    let n = 2_000usize;
    let mut parent_deps = serde_json::Map::with_capacity(n);
    let mut packages = serde_json::Map::with_capacity(n + 1);
    for i in 0..n {
        let dep = format!("dep-{i:05}");
        parent_deps.insert(dep.clone(), serde_json::json!("1.0.0"));
        packages.insert(
            format!("parent/{dep}"),
            serde_json::json!([
                format!("{dep}@1.0.0"),
                "",
                { "bundled": true },
                format!("sha512-{i}")
            ]),
        );
    }
    packages.insert(
        "parent".to_string(),
        serde_json::json!([
            "parent@1.0.0",
            "",
            { "dependencies": parent_deps },
            "sha512-parent"
        ]),
    );

    let contents = serde_json::to_string(&serde_json::json!({
        "lockfileVersion": 1,
        "workspaces": {
            "": { "name": "monorepo" },
            "apps/web": {
                "name": "web",
                "version": "0.0.0",
                "dependencies": { "parent": "1.0.0" }
            }
        },
        "packages": packages
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();
    let workspaces: std::collections::HashMap<String, std::collections::BTreeMap<String, String>> =
        [(
            "apps/web".to_string(),
            [("parent".to_string(), "1.0.0".to_string())]
                .into_iter()
                .collect(),
        )]
        .into_iter()
        .collect();

    let closures = crate::all_transitive_closures_indexed(&lockfile, workspaces, false).unwrap();
    let web_ids = &closures.closures["apps/web"];
    assert_eq!(web_ids.len(), n + 1);

    let resolved_keys: std::collections::HashSet<&str> = web_ids
        .iter()
        .map(|&id| closures.packages[id as usize].key.as_str())
        .collect();
    assert!(resolved_keys.contains("parent@1.0.0"));
    assert!(resolved_keys.contains("dep-00000@1.0.0"));
    assert!(resolved_keys.contains("dep-01999@1.0.0"));
}

#[test]
fn test_artifact_identity_tracks_the_registry_checksum_and_integrity() {
    fn artifact_for(
        contents: serde_json::Value,
        name: &str,
        version_spec: &str,
    ) -> (String, Option<String>) {
        let lockfile = BunLockfile::from_str(&serde_json::to_string(&contents).unwrap()).unwrap();
        let package = lockfile
            .resolve_package("", name, version_spec)
            .unwrap()
            .expect("package must resolve");
        let artifact = lockfile.artifact_identity(&package);
        (package.key, artifact)
    }

    let registry_package = |registry: &str, checksum: &str| {
        json!({
            "lockfileVersion": 1,
            "workspaces": { "": { "name": "root", "dependencies": { "foo": "1.0.0" } } },
            "packages": { "foo": ["foo@1.0.0", registry, {}, checksum] }
        })
    };

    let original = artifact_for(registry_package("", "sha512-first"), "foo", "1.0.0").1;
    assert!(original.is_some());
    assert_eq!(
        original,
        artifact_for(registry_package("", "sha512-first"), "foo", "1.0.0").1
    );
    assert_ne!(
        original,
        artifact_for(registry_package("", "sha512-second"), "foo", "1.0.0").1,
        "a swapped checksum must change the identity"
    );
    assert_ne!(
        original,
        artifact_for(
            registry_package("https://registry.example.com", "sha512-first"),
            "foo",
            "1.0.0"
        )
        .1,
        "a swapped registry must change the identity"
    );
    assert_eq!(
        artifact_for(registry_package("", ""), "foo", "1.0.0").1,
        None,
        "an entry that records no artifact contributes nothing"
    );

    // Git entries keep their packed-checkout integrity in a fourth element,
    // separate from the `.bun-tag` the checksum slot holds.
    let git_package = |integrity: &str| {
        json!({
            "lockfileVersion": 1,
            "workspaces": {
                "": { "name": "root", "dependencies": { "bar": "git+https://github.com/user/repo" } }
            },
            "packages": {
                "bar": ["bar@git+https://github.com/user/repo", {}, "abc123", integrity]
            }
        })
    };
    let git = artifact_for(
        git_package("sha512-first"),
        "bar",
        "git+https://github.com/user/repo",
    )
    .1;
    assert!(git.is_some());
    assert_ne!(
        git,
        artifact_for(
            git_package("sha512-second"),
            "bar",
            "git+https://github.com/user/repo"
        )
        .1
    );
}

#[test]
fn test_artifact_identity_follows_override_resolution() {
    let overridden = json!({
        "lockfileVersion": 1,
        "workspaces": { "": { "name": "root", "dependencies": { "dep": "1.5.0" } } },
        "packages": {
            "dep": ["dep@1.5.0", "", {}, "sha512-hoisted"],
            "parent/dep": ["dep@1.4.0", "", {}, "sha512-nested"]
        },
        "overrides": { "dep": "1.4.0" }
    });
    let mut plain = overridden.clone();
    plain.as_object_mut().unwrap().remove("overrides");

    let artifact = |contents: &serde_json::Value| {
        let lockfile = BunLockfile::from_str(&serde_json::to_string(contents).unwrap()).unwrap();
        let package = lockfile
            .resolve_package("", "dep", "1.5.0")
            .unwrap()
            .unwrap();
        let artifact = lockfile.artifact_identity(&package);
        (package.key, artifact)
    };

    let (hoisted_key, hoisted) = artifact(&plain);
    assert_eq!(hoisted_key, "dep@1.5.0");
    let (override_key, overridden_artifact) = artifact(&overridden);
    assert_eq!(override_key, "dep@1.4.0");
    assert_ne!(
        hoisted, overridden_artifact,
        "an override must report the bytes of the entry it resolves to"
    );
}

#[test]
fn test_prune_does_not_loop_on_malformed_nested_package_names() {
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 1,
        "workspaces": {
            "": {
                "name": "monorepo",
                "dependencies": {
                    "parent": "1.0.0",
                    "parent/child": "1.0.0",
                    "parent/other": "1.0.0",
                    "parent/@scope/a/b": "1.0.0",
                    "parent/@scope": "1.0.0"
                }
            },
            "apps/web": {
                "name": "web",
                "version": "0.0.0"
            }
        },
        "packages": {
            "parent": [
                "parent@1.0.0",
                "",
                { "dependencies": { "valid": "1.0.0" } },
                "sha512-parent"
            ],
            "parent/valid": ["valid@1.0.0", "", {}, "sha512-valid"],
            "parent/child": ["parent/child@1.0.0", "", {}, "sha512-child"],
            "parent/other": ["foo/bar@1.0.0", "", {}, "sha512-other"],
            "parent/@scope/a/b": ["@scope/a/b@1.0.0", "", {}, "sha512-scoped-nested"],
            "parent/@scope": ["@scope@1.0.0", "", {}, "sha512-bad-scope"]
        }
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();
    let subgraph = Lockfile::subgraph(&lockfile, &["apps/web".into()], &[]).unwrap();
    let encoded = String::from_utf8(subgraph.encode().unwrap()).unwrap();
    let reparsed = BunLockfile::from_str(&encoded).unwrap();

    assert!(reparsed.data.packages.contains_key("parent"));
    assert!(reparsed.data.packages.contains_key("valid"));
    assert!(!reparsed.data.packages.contains_key("parent/valid"));
    assert!(reparsed.data.packages.contains_key("parent/child"));
    assert!(reparsed.data.packages.contains_key("parent/other"));
    assert!(!reparsed.data.packages.contains_key("foo/bar"));
    assert!(!reparsed.data.packages.contains_key("parent/@scope/a/b"));
    assert!(reparsed.data.packages.contains_key("parent/@scope"));
    assert!(!reparsed.data.packages.contains_key("@scope"));
}

// A contributor-controlled lockfile can nest the same hoisted ident under
// many sibling scopes. Searching every package for each copy's nearest
// ancestor is quadratic in the number of copies; pruning this many nested
// copies must stay linear.
#[test]
fn test_prune_many_redundant_nested_copies_stays_linear() {
    const COUNT: usize = 20_000;
    let mut dependencies = serde_json::Map::new();
    let mut packages = serde_json::Map::new();
    packages.insert(
        "victim".to_string(),
        json!(["victim@1.0.0", "", {}, "sha512-victim"]),
    );
    let mut unresolved_deps = std::collections::BTreeMap::new();
    for index in 0..COUNT {
        let parent = format!("parent-{index}");
        dependencies.insert(parent.clone(), json!("1.0.0"));
        unresolved_deps.insert(parent.clone(), "1.0.0".to_string());
        packages.insert(
            parent.clone(),
            json!([
                format!("{parent}@1.0.0"),
                "",
                { "dependencies": { "victim": "1.0.0" } },
                "sha512-parent"
            ]),
        );
        packages.insert(
            format!("{parent}/victim"),
            json!(["victim@1.0.0", "", {}, "sha512-victim"]),
        );
    }
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 1,
        "workspaces": {
            "": { "name": "monorepo" },
            "apps/web": { "name": "web", "dependencies": dependencies }
        },
        "packages": packages
    }))
    .unwrap();

    let lockfile = BunLockfile::from_str(&contents).unwrap();
    let closure = crate::transitive_closure(&lockfile, "apps/web", unresolved_deps, false).unwrap();
    let package_idents: Vec<String> = closure.iter().map(|pkg| pkg.key.clone()).collect();

    let started = std::time::Instant::now();
    let subgraph = lockfile
        .subgraph(&["apps/web".into()], &package_idents)
        .unwrap();
    let elapsed = started.elapsed();
    let pruned = subgraph.lockfile().unwrap();

    assert_eq!(
        pruned
            .packages
            .keys()
            .filter(|key| key.ends_with("/victim"))
            .count(),
        0
    );
    assert!(pruned.packages.contains_key("victim"));
    assert_eq!(pruned.packages.len(), COUNT + 1);
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "pruning {COUNT} redundant nested copies took {elapsed:?}"
    );
}

#[test]
fn test_parse_rejects_install_keys_deeper_than_limit() {
    let deep_key = vec!["p"; MAX_INSTALL_DEPTH + 1].join("/");
    let mut packages = serde_json::Map::new();
    packages.insert(deep_key, json!(["pkg@1.0.0", "", {}, "sha512-pkg"]));
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 1,
        "workspaces": { "": { "name": "root" } },
        "packages": packages
    }))
    .unwrap();
    assert!(matches!(
        BunLockfile::from_str(&contents),
        Err(crate::Error::Bun(Error::InstallKeyDepth))
    ));

    let deep_workspace = vec!["w"; MAX_INSTALL_DEPTH + 1].join("/");
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 1,
        "workspaces": { "": { "name": deep_workspace } },
        "packages": {
            "dep": ["dep@1.0.0", "", {}, "sha512-dep"]
        }
    }))
    .unwrap();
    assert!(matches!(
        BunLockfile::from_str(&contents),
        Err(crate::Error::Bun(Error::InstallKeyDepth))
    ));
}

#[test]
fn test_view_bounds_ancestor_resolution_work() {
    let key = vec!["p"; MAX_INSTALL_DEPTH].join("/");
    let mut dependencies = serde_json::Map::new();
    for index in 0..(MAX_RESOLVE_STEPS / (MAX_INSTALL_DEPTH + 1) + 1) {
        dependencies.insert(format!("missing-{index}"), json!("1.0.0"));
    }
    let mut packages = serde_json::Map::new();
    packages.insert(
        key,
        json!(["pkg@1.0.0", "", { "dependencies": dependencies }, "sha512-pkg"]),
    );
    let contents = serde_json::to_string(&json!({
        "lockfileVersion": 1,
        "workspaces": { "": { "name": "root" } },
        "packages": packages
    }))
    .unwrap();
    let lockfile = BunLockfile::from_str(&contents).unwrap();

    let started = std::time::Instant::now();
    let result = crate::view(&lockfile);
    let elapsed = started.elapsed();
    assert!(matches!(
        result,
        Err(crate::Error::Bun(Error::ResolveBudget))
    ));
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "bounding resolution work took {elapsed:?}"
    );
}
