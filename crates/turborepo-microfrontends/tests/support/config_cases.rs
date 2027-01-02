//! Shared microfrontends configuration input cases and independent expected
//! outputs used by both `turborepo-microfrontends` (parsing and resolved
//! application accessors) and `turborepo-microfrontends-config` (derived tasks,
//! ports, package-graph missing-reference reporting, and proxy ownership).
//!
//! Expected auto-generated ports are pinned independent values rather than
//! computed from production port helpers.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SchemaMode {
    /// Accepted identically by both strict (`has_mfe_dependency = false`) and
    /// lenient (`has_mfe_dependency = true`) parsing.
    StrictAndLenient,
    /// Accepted only by lenient parsing (`has_mfe_dependency = true`) and
    /// rejected by strict parsing.
    LenientOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExpectedPathGroup {
    pub(crate) paths: &'static [&'static str],
    pub(crate) group: Option<&'static str>,
    pub(crate) flag: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExpectedApp {
    /// Key in the config's `applications` map.
    pub(crate) application_name: &'static str,
    /// Resolved workspace package name (`packageName` when set, otherwise
    /// `application_name`).
    pub(crate) package: &'static str,
    /// Whether `packageName` maps this application to a different package name
    /// than its config key.
    pub(crate) explicit_package_name: bool,
    /// Parsed `development.task` (`None` when omitted; derived tasks default
    /// `None` to `"dev"`).
    pub(crate) development_task: Option<&'static str>,
    /// Independent expected port (explicit override or pinned deterministic
    /// auto-generated port for `application_name`).
    pub(crate) expected_port: u16,
    pub(crate) fallback: Option<&'static str>,
    pub(crate) routing: Option<&'static [ExpectedPathGroup]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExpectedLookup {
    pub(crate) query: &'static str,
    pub(crate) expected_port: Option<u16>,
    pub(crate) expected_fallback: Option<&'static str>,
    pub(crate) expected_routing: Option<&'static [ExpectedPathGroup]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ConfigCase {
    pub(crate) name: &'static str,
    pub(crate) filename: &'static str,
    pub(crate) input: &'static str,
    pub(crate) schema: SchemaMode,
    pub(crate) local_proxy_port: Option<u16>,
    /// Sorted by `application_name` to match `BTreeMap` iteration order.
    pub(crate) apps: &'static [ExpectedApp],
    pub(crate) lookups: &'static [ExpectedLookup],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReferenceCase {
    pub(crate) name: &'static str,
    pub(crate) input: &'static str,
    pub(crate) expected_reference: &'static str,
}

const EXT_ROUTING: &[ExpectedPathGroup] = &[ExpectedPathGroup {
    paths: &["/ext", "/ext/:path*"],
    group: None,
    flag: None,
}];

const DOCS_SINGLE_ROUTING: &[ExpectedPathGroup] = &[ExpectedPathGroup {
    paths: &["/docs"],
    group: Some("docs"),
    flag: None,
}];

const DOCS_WILDCARD_ROUTING: &[ExpectedPathGroup] = &[ExpectedPathGroup {
    paths: &["/docs", "/docs/:path*"],
    group: Some("docs"),
    flag: None,
}];

const ALT_ROUTING: &[ExpectedPathGroup] = &[ExpectedPathGroup {
    paths: &["/alt"],
    group: None,
    flag: None,
}];

pub(crate) const CONFIG_CASES: &[ConfigCase] = &[
    ConfigCase {
        name: "default_and_explicit_package_names_with_tasks",
        filename: "microfrontends.json",
        input: r#"{
            "applications": {
                "web": {
                    "packageName": "@acme/web"
                },
                "docs": {
                    "development": {
                        "task": "serve"
                    }
                }
            }
        }"#,
        schema: SchemaMode::LenientOnly,
        local_proxy_port: None,
        apps: &[
            ExpectedApp {
                application_name: "docs",
                package: "docs",
                explicit_package_name: false,
                development_task: Some("serve"),
                expected_port: 6955,
                fallback: None,
                routing: None,
            },
            ExpectedApp {
                application_name: "web",
                package: "@acme/web",
                explicit_package_name: true,
                development_task: None,
                expected_port: 5588,
                fallback: None,
                routing: None,
            },
        ],
        lookups: &[
            ExpectedLookup {
                query: "@acme/web",
                expected_port: Some(5588),
                expected_fallback: None,
                expected_routing: None,
            },
            ExpectedLookup {
                query: "web",
                expected_port: Some(5588),
                expected_fallback: None,
                expected_routing: None,
            },
            ExpectedLookup {
                query: "docs",
                expected_port: Some(6955),
                expected_fallback: None,
                expected_routing: None,
            },
            ExpectedLookup {
                query: "nonexistent",
                expected_port: None,
                expected_fallback: None,
                expected_routing: None,
            },
        ],
    },
    ConfigCase {
        name: "version_1_explicit_tasks",
        filename: "microfrontends.json",
        input: r#"{
            "version": "1",
            "applications": {
                "web": {},
                "docs": {
                    "development": {
                        "task": "serve"
                    }
                }
            }
        }"#,
        schema: SchemaMode::LenientOnly,
        local_proxy_port: None,
        apps: &[
            ExpectedApp {
                application_name: "docs",
                package: "docs",
                explicit_package_name: false,
                development_task: Some("serve"),
                expected_port: 6955,
                fallback: None,
                routing: None,
            },
            ExpectedApp {
                application_name: "web",
                package: "web",
                explicit_package_name: false,
                development_task: None,
                expected_port: 5588,
                fallback: None,
                routing: None,
            },
        ],
        lookups: &[],
    },
    ConfigCase {
        name: "compatible_newer_version",
        filename: "microfrontends.json",
        input: r#"{
            "version": "2",
            "applications": {
                "web": {
                    "development": {
                        "local": 3000
                    }
                }
            }
        }"#,
        schema: SchemaMode::StrictAndLenient,
        local_proxy_port: None,
        apps: &[ExpectedApp {
            application_name: "web",
            package: "web",
            explicit_package_name: false,
            development_task: None,
            expected_port: 3000,
            fallback: None,
            routing: None,
        }],
        lookups: &[],
    },
    ConfigCase {
        name: "port_overrides_and_auto_ports",
        filename: "microfrontends.json",
        input: r#"{
            "version": "1",
            "applications": {
                "empty-obj": {
                    "development": {
                        "local": {}
                    }
                },
                "host-no-port": {
                    "development": {
                        "local": "localhost"
                    }
                },
                "host-port": {
                    "development": {
                        "local": "localhost:3002"
                    }
                },
                "obj-port": {
                    "development": {
                        "local": {
                            "port": 3030
                        }
                    }
                },
                "plain-num": {
                    "development": {
                        "local": 3000
                    }
                },
                "test-450": {},
                "url-port": {
                    "development": {
                        "local": "http://localhost:3003"
                    }
                }
            }
        }"#,
        schema: SchemaMode::StrictAndLenient,
        local_proxy_port: None,
        apps: &[
            ExpectedApp {
                application_name: "empty-obj",
                package: "empty-obj",
                explicit_package_name: false,
                development_task: None,
                expected_port: 6705,
                fallback: None,
                routing: None,
            },
            ExpectedApp {
                application_name: "host-no-port",
                package: "host-no-port",
                explicit_package_name: false,
                development_task: None,
                expected_port: 3824,
                fallback: None,
                routing: None,
            },
            ExpectedApp {
                application_name: "host-port",
                package: "host-port",
                explicit_package_name: false,
                development_task: None,
                expected_port: 3002,
                fallback: None,
                routing: None,
            },
            ExpectedApp {
                application_name: "obj-port",
                package: "obj-port",
                explicit_package_name: false,
                development_task: None,
                expected_port: 3030,
                fallback: None,
                routing: None,
            },
            ExpectedApp {
                application_name: "plain-num",
                package: "plain-num",
                explicit_package_name: false,
                development_task: None,
                expected_port: 3000,
                fallback: None,
                routing: None,
            },
            ExpectedApp {
                application_name: "test-450",
                package: "test-450",
                explicit_package_name: false,
                development_task: None,
                expected_port: 7724,
                fallback: None,
                routing: None,
            },
            ExpectedApp {
                application_name: "url-port",
                package: "url-port",
                explicit_package_name: false,
                development_task: None,
                expected_port: 3003,
                fallback: None,
                routing: None,
            },
        ],
        lookups: &[],
    },
    ConfigCase {
        name: "package_name_lookups_routing_fallback_and_auto_port",
        filename: "microfrontends.json",
        input: r#"{
            "applications": {
                "auto-project": {
                    "packageName": "auto-app"
                },
                "external-docs": {
                    "development": {
                        "local": 3004,
                        "fallback": "https://docs.example.com"
                    },
                    "routing": [
                        {
                            "paths": ["/ext", "/ext/:path*"]
                        }
                    ]
                },
                "my-vercel-project": {
                    "packageName": "my-app",
                    "development": {
                        "local": 3001,
                        "fallback": "example.com"
                    },
                    "routing": [
                        {
                            "group": "docs",
                            "paths": ["/docs"]
                        }
                    ]
                }
            }
        }"#,
        schema: SchemaMode::StrictAndLenient,
        local_proxy_port: None,
        apps: &[
            ExpectedApp {
                application_name: "auto-project",
                package: "auto-app",
                explicit_package_name: true,
                development_task: None,
                // Derived from config key "auto-project" (3827), not packageName "auto-app" (3971).
                expected_port: 3827,
                fallback: None,
                routing: None,
            },
            ExpectedApp {
                application_name: "external-docs",
                package: "external-docs",
                explicit_package_name: false,
                development_task: None,
                expected_port: 3004,
                fallback: Some("https://docs.example.com"),
                routing: Some(EXT_ROUTING),
            },
            ExpectedApp {
                application_name: "my-vercel-project",
                package: "my-app",
                explicit_package_name: true,
                development_task: None,
                expected_port: 3001,
                fallback: Some("example.com"),
                routing: Some(DOCS_SINGLE_ROUTING),
            },
        ],
        lookups: &[
            ExpectedLookup {
                query: "my-app",
                expected_port: Some(3001),
                expected_fallback: Some("example.com"),
                expected_routing: Some(DOCS_SINGLE_ROUTING),
            },
            ExpectedLookup {
                query: "my-vercel-project",
                expected_port: Some(3001),
                expected_fallback: Some("example.com"),
                expected_routing: Some(DOCS_SINGLE_ROUTING),
            },
            ExpectedLookup {
                query: "auto-app",
                expected_port: Some(3827),
                expected_fallback: None,
                expected_routing: None,
            },
            ExpectedLookup {
                query: "auto-project",
                expected_port: Some(3827),
                expected_fallback: None,
                expected_routing: None,
            },
            ExpectedLookup {
                query: "external-docs",
                expected_port: Some(3004),
                expected_fallback: Some("https://docs.example.com"),
                expected_routing: Some(EXT_ROUTING),
            },
            ExpectedLookup {
                query: "nonexistent",
                expected_port: None,
                expected_fallback: None,
                expected_routing: None,
            },
        ],
    },
    ConfigCase {
        name: "strict_schema_jsonc_with_comments_trailing_commas_and_options",
        filename: "microfrontends.jsonc",
        input: r#"{
            // JSONC comments and trailing commas are supported in both schemas
            "$schema": "https://turborepo.dev/microfrontends/schema.json",
            "version": "1",
            "options": {
                "localProxyPort": 3024,
            },
            "applications": {
                "web": {
                    "packageName": "@acme/web",
                    "development": {
                        "local": 3000,
                        "fallback": "web.example.com",
                    },
                },
                "docs": {
                    "development": {
                        "local": 3001,
                    },
                    "routing": [
                        {
                            "group": "docs",
                            "paths": ["/docs", "/docs/:path*",],
                        },
                    ],
                },
            },
        }"#,
        schema: SchemaMode::StrictAndLenient,
        local_proxy_port: Some(3024),
        apps: &[
            ExpectedApp {
                application_name: "docs",
                package: "docs",
                explicit_package_name: false,
                development_task: None,
                expected_port: 3001,
                fallback: None,
                routing: Some(DOCS_WILDCARD_ROUTING),
            },
            ExpectedApp {
                application_name: "web",
                package: "@acme/web",
                explicit_package_name: true,
                development_task: None,
                expected_port: 3000,
                fallback: Some("web.example.com"),
                routing: None,
            },
        ],
        lookups: &[
            ExpectedLookup {
                query: "@acme/web",
                expected_port: Some(3000),
                expected_fallback: Some("web.example.com"),
                expected_routing: None,
            },
            ExpectedLookup {
                query: "web",
                expected_port: Some(3000),
                expected_fallback: Some("web.example.com"),
                expected_routing: None,
            },
        ],
    },
];

pub(crate) const DIRECT_KEY_PRIORITY_CASE: ConfigCase = ConfigCase {
    name: "direct_key_takes_priority_over_package_name",
    filename: "microfrontends.json",
    input: r#"{
        "applications": {
            "web": {
                "development": {
                    "local": 3000,
                    "fallback": "web.example.com"
                }
            },
            "vercel-web": {
                "packageName": "web",
                "development": {
                    "local": 4000,
                    "fallback": "vercel-web.example.com"
                },
                "routing": [
                    {
                        "paths": ["/alt"]
                    }
                ]
            }
        }
    }"#,
    schema: SchemaMode::StrictAndLenient,
    local_proxy_port: None,
    apps: &[
        ExpectedApp {
            application_name: "vercel-web",
            package: "web",
            explicit_package_name: true,
            development_task: None,
            expected_port: 4000,
            fallback: Some("vercel-web.example.com"),
            routing: Some(ALT_ROUTING),
        },
        ExpectedApp {
            application_name: "web",
            package: "web",
            explicit_package_name: false,
            development_task: None,
            expected_port: 3000,
            fallback: Some("web.example.com"),
            routing: None,
        },
    ],
    lookups: &[
        ExpectedLookup {
            query: "web",
            expected_port: Some(3000),
            expected_fallback: Some("web.example.com"),
            expected_routing: None,
        },
        ExpectedLookup {
            query: "vercel-web",
            expected_port: Some(4000),
            expected_fallback: Some("vercel-web.example.com"),
            expected_routing: Some(ALT_ROUTING),
        },
    ],
};

pub(crate) const REFERENCE_CASES: &[ReferenceCase] = &[
    ReferenceCase {
        name: "plain_part_of_reference",
        input: r#"{"partOf": "web"}"#,
        expected_reference: "web",
    },
    ReferenceCase {
        name: "jsonc_part_of_reference",
        input: "{\n  // child config reference\n  \"partOf\": \"main\",\n}",
        expected_reference: "main",
    },
];
