mod checker;

use std::path::{Path, PathBuf};

use checker::{
    CheckPolicy, DiagnosticDataKind, SourceFile, TypeKey, check_sources, check_workspace,
};

fn workspace_root() -> PathBuf {
    if let Some(dir) = option_env!("CARGO_WORKSPACE_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn source(crate_name: &str, file: &str, module_path: &[&str], code: &str) -> SourceFile {
    SourceFile {
        crate_name: crate_name.to_string(),
        file: file.to_string(),
        module_path: module_path.iter().map(|seg| (*seg).to_string()).collect(),
        source: code.to_string(),
    }
}

#[test]
fn workspace_diagnostic_report() -> Result<(), String> {
    let report = check_workspace(&workspace_root())?;
    report.evaluate(CheckPolicy {
        enforce_missing_diagnostic_forwarding: true,
        enforce_bare_io_from: true,
        ..CheckPolicy::report_only()
    })?;

    assert!(report.files_scanned > 0, "expected workspace files scanned");
    assert!(
        report.pub_error_diagnostic_enums > 0,
        "expected public Error + Diagnostic enums in workspace"
    );
    assert!(
        report.transparent_variants_total > 0,
        "expected transparent error variants in workspace"
    );

    let summary = report.format_summary();
    eprintln!("{summary}");
    Ok(())
}

#[test]
fn flags_missing_diagnostic_transparent_over_own_data() -> Result<(), String> {
    let sources = vec![
        source(
            "inner_crate",
            "inner_crate/src/lib.rs",
            &[],
            r#"
            use miette::{Diagnostic, NamedSource, SourceSpan};
            use thiserror::Error;

            #[derive(Debug, Error, Diagnostic)]
            #[error("bad config")]
            pub struct InnerError {
                #[source_code]
                src: NamedSource<String>,
                #[label("here")]
                span: SourceSpan,
            }
            "#,
        ),
        source(
            "outer_crate",
            "outer_crate/src/lib.rs",
            &[],
            r#"
            use miette::Diagnostic;
            use thiserror::Error;

            #[derive(Debug, Error, Diagnostic)]
            pub enum OuterError {
                #[error(transparent)]
                Inner(#[from] inner_crate::InnerError),
            }
            "#,
        ),
    ];

    let report = check_sources(&sources)?;
    let dropping = report.missing_forwarding_dropping_data();
    assert_eq!(dropping.len(), 1);
    assert_eq!(
        dropping[0].enum_key,
        TypeKey {
            crate_name: "outer_crate".to_string(),
            module_path: vec![],
            type_name: "OuterError".to_string(),
        }
    );
    assert_eq!(dropping[0].variant, "Inner");
    assert_eq!(
        dropping[0]
            .resolved_diagnostic
            .as_ref()
            .map(|info| info.data_kind),
        Some(DiagnosticDataKind::Own)
    );
    Ok(())
}

#[test]
fn proper_diagnostic_transparent_is_not_flagged() -> Result<(), String> {
    let sources = vec![
        source(
            "inner_crate",
            "inner_crate/src/lib.rs",
            &[],
            r#"
            use miette::{Diagnostic, SourceSpan};
            use thiserror::Error;

            #[derive(Debug, Error, Diagnostic)]
            #[error("bad syntax")]
            pub struct InnerError {
                #[label("here")]
                span: SourceSpan,
            }
            "#,
        ),
        source(
            "outer_crate",
            "outer_crate/src/lib.rs",
            &[],
            r#"
            use miette::Diagnostic;
            use thiserror::Error;

            #[derive(Debug, Error, Diagnostic)]
            pub enum OuterError {
                #[error(transparent)]
                #[diagnostic(transparent)]
                Inner(#[from] inner_crate::InnerError),
            }
            "#,
        ),
    ];

    let report = check_sources(&sources)?;
    assert_eq!(report.transparent_variants_total, 1);
    assert_eq!(report.transparent_without_diagnostic_transparent, 0);
    assert!(report.missing_diagnostic_forwarding.is_empty());
    assert!(report.missing_forwarding_dropping_data().is_empty());
    Ok(())
}

#[test]
fn transitive_forwarding_propagates_through_fixed_point() -> Result<(), String> {
    let sources = vec![
        source(
            "crate_c",
            "crate_c/src/lib.rs",
            &[],
            r#"
            use miette::{Diagnostic, SourceSpan};
            use thiserror::Error;

            #[derive(Debug, Error, Diagnostic)]
            #[error("leaf error")]
            pub struct LeafError {
                #[label("bad token")]
                span: SourceSpan,
            }
            "#,
        ),
        source(
            "crate_b",
            "crate_b/src/lib.rs",
            &[],
            r#"
            use miette::Diagnostic;
            use thiserror::Error;

            #[derive(Debug, Error, Diagnostic)]
            pub enum MiddleError {
                #[error(transparent)]
                #[diagnostic(transparent)]
                Leaf(#[from] crate_c::LeafError),
            }
            "#,
        ),
        source(
            "crate_a",
            "crate_a/src/lib.rs",
            &[],
            r#"
            use miette::Diagnostic;
            use thiserror::Error;

            #[derive(Debug, Error, Diagnostic)]
            pub enum TopError {
                #[error(transparent)]
                Middle(#[from] crate_b::MiddleError),
            }
            "#,
        ),
    ];

    let report = check_sources(&sources)?;
    let middle = report
        .diagnostic_types
        .iter()
        .find(|info| info.key.type_name == "MiddleError");
    assert_eq!(
        middle.map(|info| info.data_kind),
        Some(DiagnosticDataKind::Forwarded)
    );

    let dropping = report.missing_forwarding_dropping_data();
    assert_eq!(dropping.len(), 1);
    assert_eq!(dropping[0].enum_key.type_name, "TopError");
    assert_eq!(dropping[0].variant, "Middle");
    assert_eq!(
        dropping[0]
            .resolved_diagnostic
            .as_ref()
            .map(|info| info.data_kind),
        Some(DiagnosticDataKind::Forwarded)
    );
    Ok(())
}

#[test]
fn enforcing_forwarding_accepts_non_diagnostic_and_explicit_variants() -> Result<(), String> {
    let sources = vec![source(
        "forwarding_crate",
        "forwarding_crate/src/lib.rs",
        &[],
        r#"
        use miette::{Diagnostic, SourceSpan};
        use thiserror::Error;

        #[derive(Debug, Error)]
        #[error("plain error")]
        pub struct PlainError;

        #[derive(Debug, Error, Diagnostic)]
        #[error("bad syntax")]
        pub struct RichError {
            #[label("here")]
            span: SourceSpan,
        }

        #[derive(Debug, Error, Diagnostic)]
        pub enum OuterError {
            #[error(transparent)]
            Plain(#[from] PlainError),
            #[error(transparent)]
            #[diagnostic(transparent)]
            Forwarded(#[from] RichError),
            #[error(transparent)]
            #[diagnostic(code("outer::rich"))]
            Explicit(#[from] RichError),
        }
        "#,
    )];

    let report = check_sources(&sources)?;
    report.evaluate(CheckPolicy {
        enforce_missing_diagnostic_forwarding: true,
        ..CheckPolicy::report_only()
    })?;
    assert!(report.missing_forwarding_to_diagnostic().is_empty());
    Ok(())
}

#[test]
fn separates_empty_diagnostic_from_dropped_data() -> Result<(), String> {
    let sources = vec![
        source(
            "empty_crate",
            "empty_crate/src/lib.rs",
            &[],
            r#"
            use miette::Diagnostic;
            use thiserror::Error;

            #[derive(Debug, Error, Diagnostic)]
            #[error("plain error with no diagnostic metadata")]
            pub struct EmptyDiagError;
            "#,
        ),
        source(
            "caller_crate",
            "caller_crate/src/lib.rs",
            &[],
            r#"
            use miette::Diagnostic;
            use thiserror::Error;

            #[derive(Debug, Error, Diagnostic)]
            pub enum CallerError {
                #[error(transparent)]
                Empty(#[from] empty_crate::EmptyDiagError),
            }
            "#,
        ),
    ];

    let report = check_sources(&sources)?;
    assert!(report.missing_forwarding_dropping_data().is_empty());

    let empty_forwarding = report.missing_forwarding_empty_diagnostic();
    assert_eq!(empty_forwarding.len(), 1);
    assert_eq!(empty_forwarding[0].enum_key.type_name, "CallerError");
    assert_eq!(empty_forwarding[0].variant, "Empty");

    let without_data = report.diagnostic_types_without_data();
    let names: Vec<&str> = without_data
        .iter()
        .map(|info| info.key.type_name.as_str())
        .collect();
    assert!(names.contains(&"EmptyDiagError"));
    assert!(names.contains(&"CallerError"));
    Ok(())
}

#[test]
fn distinguishes_same_bare_type_name_across_crates() -> Result<(), String> {
    let sources = vec![
        source(
            "globwalk",
            "globwalk/src/lib.rs",
            &[],
            r#"
            use thiserror::Error;

            #[derive(Debug, Error)]
            #[error("globwalk error")]
            pub struct GlobError;
            "#,
        ),
        source(
            "wax",
            "wax/src/lib.rs",
            &[],
            r#"
            use miette::Diagnostic;
            use thiserror::Error;

            #[derive(Debug, Error, Diagnostic)]
            #[error("wax error")]
            #[diagnostic(code(wax::glob))]
            pub struct GlobError;
            "#,
        ),
        source(
            "consumer",
            "consumer/src/lib.rs",
            &[],
            r#"
            use globwalk::GlobError;
            use miette::Diagnostic;
            use thiserror::Error;

            #[derive(Debug, Error, Diagnostic)]
            pub enum ConsumerError {
                #[error(transparent)]
                Glob(#[from] GlobError),
            }
            "#,
        ),
    ];

    let report = check_sources(&sources)?;
    assert_eq!(report.missing_diagnostic_forwarding.len(), 1);
    assert!(report.missing_forwarding_to_diagnostic().is_empty());
    assert!(report.missing_forwarding_dropping_data().is_empty());
    Ok(())
}

#[test]
fn resolves_cross_crate_reexport_aliases_and_box_arc_wrappers() -> Result<(), String> {
    let sources = vec![
        source(
            "dep_crate",
            "dep_crate/src/inner.rs",
            &["inner"],
            r#"
            use miette::{Diagnostic, SourceSpan};
            use thiserror::Error;

            #[derive(Debug, Error, Diagnostic)]
            #[error("inner problem")]
            pub struct Error {
                #[label("problem")]
                span: SourceSpan,
            }
            "#,
        ),
        source(
            "dep_crate",
            "dep_crate/src/lib.rs",
            &[],
            r#"
            mod inner;
            pub use inner::Error as AliasedError;
            "#,
        ),
        source(
            "app_crate",
            "app_crate/src/lib.rs",
            &[],
            r#"
            use std::sync::Arc;
            use dep_crate::AliasedError;
            use miette::Diagnostic;
            use thiserror::Error;

            #[derive(Debug, Error, Diagnostic)]
            pub enum AppError {
                #[error(transparent)]
                Boxed(#[from] Box<AliasedError>),
                #[error(transparent)]
                Arced(#[from] std::sync::Arc<Box<AliasedError>>),
                #[error(transparent)]
                PlainArc(#[from] Arc<AliasedError>),
            }
            "#,
        ),
    ];

    let report = check_sources(&sources)?;
    let dropping = report.missing_forwarding_dropping_data();
    assert_eq!(dropping.len(), 3);
    for finding in &dropping {
        assert_eq!(
            finding
                .resolved_diagnostic
                .as_ref()
                .map(|info| info.key.to_string()),
            Some("dep_crate::inner::Error".to_string())
        );
    }
    Ok(())
}

#[test]
fn tracks_nontransparent_wrappers_dropping_and_forwarding() -> Result<(), String> {
    let sources = vec![source(
        "lib_crate",
        "lib_crate/src/lib.rs",
        &[],
        r#"
            use miette::Diagnostic;
            use thiserror::Error;

            #[derive(Debug, Error, Diagnostic)]
            #[error("inner")]
            #[diagnostic(help("fix it"))]
            pub struct Inner;

            #[derive(Debug, Error)]
            #[error("plain")]
            pub struct Plain;

            #[derive(Debug, Error, Diagnostic)]
            pub enum Outer {
                #[error("wrapped from: {0}")]
                FromDrop(#[from] Inner),
                #[error("wrapped source")]
                SourceDrop(#[source] Inner),
                #[error("wrapped forwarding: {0}")]
                #[diagnostic(transparent)]
                Forwarded(#[from] Inner),
                #[error("wrapped non-diagnostic: {0}")]
                NonDiag(#[from] Plain),
            }
            "#,
    )];

    let report = check_sources(&sources)?;
    assert_eq!(report.nontransparent_wrappers.len(), 4);

    let dropping = report.nontransparent_wrappers_dropping_diagnostics();
    let dropping_variants: Vec<&str> = dropping.iter().map(|w| w.variant.as_str()).collect();
    assert_eq!(dropping_variants, vec!["FromDrop", "SourceDrop"]);

    let forwarding = report.nontransparent_wrappers_forwarding_diagnostics();
    let forwarding_variants: Vec<&str> = forwarding.iter().map(|w| w.variant.as_str()).collect();
    assert_eq!(forwarding_variants, vec!["Forwarded"]);
    Ok(())
}

#[test]
fn recognizes_cfg_attr_miette_and_item_level_transparent_attrs() -> Result<(), String> {
    let sources = vec![
        source(
            "wax_like",
            "wax_like/src/lib.rs",
            &[],
            r#"
            use miette::Diagnostic;
            use thiserror::Error;

            pub struct CompileError;
            impl Diagnostic for CompileError {}

            #[derive(Debug, Error)]
            #[error("walk error")]
            pub struct WalkError;

            #[derive(Debug, Error)]
            #[cfg_attr(feature = "miette", derive(Diagnostic))]
            enum BuildErrorKind {
                #[error(transparent)]
                #[cfg_attr(feature = "miette", diagnostic(transparent))]
                Compile(CompileError),
            }

            #[cfg_attr(feature = "miette", derive(Diagnostic))]
            #[cfg_attr(feature = "miette", diagnostic(transparent))]
            #[derive(Debug, Error)]
            #[error(transparent)]
            pub struct BuildError {
                kind: BuildErrorKind,
            }

            #[cfg_attr(feature = "miette", derive(Diagnostic))]
            #[derive(Debug, Error)]
            #[error(transparent)]
            pub enum GlobError {
                #[cfg_attr(feature = "miette", diagnostic(transparent))]
                Build(BuildError),
                #[cfg_attr(feature = "miette", diagnostic(code = "wax::glob::walk"))]
                Walk(WalkError),
            }
            "#,
        ),
        source(
            "caller",
            "caller/src/lib.rs",
            &[],
            r#"
            use miette::Diagnostic;
            use thiserror::Error;

            #[derive(Debug, Error, Diagnostic)]
            pub enum CallerError {
                #[error(transparent)]
                Build(#[from] wax_like::BuildError),
            }
            "#,
        ),
    ];

    let report = check_sources(&sources)?;

    let build_err = report
        .diagnostic_types
        .iter()
        .find(|info| info.key.type_name == "BuildError");
    assert_eq!(
        build_err.map(|info| info.data_kind),
        Some(DiagnosticDataKind::Forwarded),
        "BuildError should inherit Forwarded data through BuildErrorKind -> CompileError"
    );

    let glob_missing: Vec<_> = report
        .missing_diagnostic_forwarding
        .iter()
        .filter(|finding| finding.enum_key.type_name == "GlobError")
        .collect();
    assert!(
        glob_missing.is_empty(),
        "GlobError::Walk declares its own diagnostic code and must not be flagged"
    );

    let dropping = report.missing_forwarding_dropping_data();
    assert_eq!(dropping.len(), 1);
    assert_eq!(dropping[0].enum_key.type_name, "CallerError");
    assert_eq!(dropping[0].variant, "Build");
    Ok(())
}

#[test]
fn counts_bare_io_from_only_in_pub_error_enums() -> Result<(), String> {
    let sources = vec![source(
        "io_crate",
        "io_crate/src/lib.rs",
        &[],
        r#"
        use std::io;
        use std::io::Error as IoError;
        use thiserror::Error;

        #[derive(Debug, Error)]
        pub enum PublicError {
            #[error(transparent)]
            FullPath(#[from] std::io::Error),
            #[error("io: {0}")]
            ShortPath(#[from] io::Error),
            #[error("aliased: {0}")]
            Aliased(#[from] IoError),
            #[error("contextual io: {0}")]
            WithSource(#[source] io::Error),
        }

        #[derive(Debug, Error)]
        pub(crate) enum CrateError {
            #[error(transparent)]
            Io(#[from] std::io::Error),
        }

        #[derive(Debug, Error)]
        enum PrivateError {
            #[error(transparent)]
            Io(#[from] io::Error),
        }
        "#,
    )];

    let report = check_sources(&sources)?;
    let variants: Vec<&str> = report
        .bare_io_from_variants
        .iter()
        .map(|finding| finding.variant.as_str())
        .collect();
    assert_eq!(variants, vec!["Aliased", "FullPath", "ShortPath"]);
    assert!(
        report
            .bare_io_from_variants
            .iter()
            .all(|finding| finding.enum_key.type_name == "PublicError")
    );
    Ok(())
}

#[test]
fn ignores_cfg_test_modules_and_enums() -> Result<(), String> {
    let sources = vec![source(
        "test_ignore",
        "test_ignore/src/lib.rs",
        &[],
        r#"
        use miette::Diagnostic;
        use thiserror::Error;

        #[cfg(test)]
        #[derive(Debug, Error, Diagnostic)]
        pub enum TestOnlyError {
            #[error(transparent)]
            Io(#[from] std::io::Error),
        }

        #[cfg(all(test, unix))]
        mod unix_tests {
            use miette::Diagnostic;
            use thiserror::Error;

            #[derive(Debug, Error, Diagnostic)]
            pub enum UnixTestError {
                #[error(transparent)]
                Io(#[from] std::io::Error),
            }
        }
        "#,
    )];

    let report = check_sources(&sources)?;
    assert_eq!(report.pub_error_diagnostic_enums, 0);
    assert!(report.diagnostic_types.is_empty());
    assert!(report.bare_io_from_variants.is_empty());
    Ok(())
}

#[test]
fn evaluate_respects_report_only_and_each_enforcement_flag() -> Result<(), String> {
    let sources = vec![source(
        "policy_crate",
        "policy_crate/src/lib.rs",
        &[],
        r#"
        use miette::{Diagnostic, SourceSpan};
        use thiserror::Error;

        #[derive(Debug, Error, Diagnostic)]
        #[error("has span")]
        pub struct RichError {
            #[label("here")]
            span: SourceSpan,
        }

        #[derive(Debug, Error, Diagnostic)]
        #[error("no data")]
        pub struct EmptyError;

        #[derive(Debug, Error, Diagnostic)]
        pub enum ViolatingEnum {
            #[error(transparent)]
            DropsRich(#[from] RichError),
            #[error(transparent)]
            WrapsEmpty(#[from] EmptyError),
            #[error(transparent)]
            BareIo(#[from] std::io::Error),
        }
        "#,
    )];

    let report = check_sources(&sources)?;

    assert!(report.evaluate(CheckPolicy::report_only()).is_ok());

    let err_missing = report.evaluate(CheckPolicy {
        enforce_missing_diagnostic_forwarding: true,
        ..CheckPolicy::report_only()
    });
    let Err(msg) = err_missing else {
        return Err("expected missing forwarding policy error".to_string());
    };
    assert!(msg.contains("policy_crate::ViolatingEnum::DropsRich"));
    assert!(msg.contains("policy_crate::ViolatingEnum::WrapsEmpty"));

    let err_empty = report.evaluate(CheckPolicy {
        enforce_diagnostic_without_data: true,
        ..CheckPolicy::report_only()
    });
    let Err(msg) = err_empty else {
        return Err("expected empty diagnostic policy error".to_string());
    };
    assert!(msg.contains("policy_crate::EmptyError"));

    let err_io = report.evaluate(CheckPolicy {
        enforce_bare_io_from: true,
        ..CheckPolicy::report_only()
    });
    let Err(msg) = err_io else {
        return Err("expected bare io::Error policy error".to_string());
    };
    assert!(msg.contains("policy_crate::ViolatingEnum::BareIo"));

    Ok(())
}

#[test]
fn enforcing_bare_io_accepts_operation_context_wrapper() -> Result<(), String> {
    let sources = vec![source(
        "io_crate",
        "io_crate/src/lib.rs",
        &[],
        r#"
        use thiserror::Error;

        #[derive(Debug, Error)]
        pub enum OperationError {
            #[error("failed to read manifest")]
            Read {
                operation: &'static str,
                #[source]
                source: std::io::Error,
            },
        }
        "#,
    )];

    let report = check_sources(&sources)?;
    assert!(report.bare_io_from_variants.is_empty());
    report.evaluate(CheckPolicy {
        enforce_bare_io_from: true,
        ..CheckPolicy::report_only()
    })?;
    Ok(())
}

#[test]
fn cyclic_type_aliases_terminate_without_recursing_forever() -> Result<(), String> {
    let sources = vec![source(
        "cycle_crate",
        "cycle_crate/src/lib.rs",
        &[],
        r#"
        use miette::Diagnostic;
        use thiserror::Error;

        type AliasA = AliasB;
        type AliasB = AliasA;

        #[derive(Debug, Error, Diagnostic)]
        pub enum CycleError {
            #[error(transparent)]
            Loop(#[from] AliasA),
        }
        "#,
    )];

    let report = check_sources(&sources)?;
    assert_eq!(report.missing_diagnostic_forwarding.len(), 1);
    assert!(report.missing_forwarding_to_diagnostic().is_empty());
    Ok(())
}

#[test]
fn recognizes_renamed_thiserror_derive_in_bare_io_audit() -> Result<(), String> {
    let sources = vec![source(
        "renamed_crate",
        "renamed_crate/src/lib.rs",
        &[],
        r#"
        use std::io;
        use thiserror::Error as ThisError;

        #[derive(Debug, ThisError)]
        pub enum PublicError {
            #[error("io: {0}")]
            Io(#[from] io::Error),
        }
        "#,
    )];

    let report = check_sources(&sources)?;
    let variants: Vec<&str> = report
        .bare_io_from_variants
        .iter()
        .map(|finding| finding.variant.as_str())
        .collect();
    assert_eq!(variants, vec!["Io"]);
    Ok(())
}
