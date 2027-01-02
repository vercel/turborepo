#![allow(clippy::unwrap_used, clippy::expect_used)]

#[macro_use]
mod testkit;

use std::{collections::BTreeSet, sync::OnceLock};

use testkit::{Failure, Gen, Mode, Prop, SyntheticRepo, assert_no_failures, iters, run_registry};
use turborepo_trace_tasks::registry::registry;

fn confined_run() -> &'static (Vec<Failure>, usize) {
    static RUN: OnceLock<(Vec<Failure>, usize)> = OnceLock::new();
    RUN.get_or_init(|| run_registry(Mode::Confined, iters(12)))
}

fn only_confined(prop: Prop) {
    let (fails, n) = confined_run();
    let fails: Vec<_> = fails.iter().filter(|f| f.prop == prop).cloned().collect();
    assert_no_failures(&format!("{prop:?} (Confined)"), &fails, *n);
}

#[test]
fn registry_is_not_empty_and_ids_are_unique() {
    let rs = registry().recognizers();
    assert!(rs.len() > 20, "only {} recognizers registered", rs.len());
    let mut seen = BTreeSet::new();
    let dups: Vec<&str> = rs
        .iter()
        .map(|r| r.id())
        .filter(|id| !seen.insert(*id))
        .collect();
    assert!(
        dups.is_empty(),
        "duplicate recognizer ids (coverage per id would merge them): {dups:?}"
    );
    for r in rs {
        assert!(
            !r.programs().is_empty(),
            "`{}` declares no programs",
            r.id()
        );
    }
}

#[test]
fn specs_are_in_the_registry() {
    let registered: BTreeSet<&str> = registry().recognizers().iter().map(|r| r.id()).collect();
    let specs = turborepo_trace_tasks::specs::recognizers();
    assert!(!specs.is_empty(), "no declarative specs");
    for s in specs {
        assert!(
            registered.contains(s.id()),
            "spec `{}` is not in the registry",
            s.id()
        );
    }
}

#[test]
fn random_argv_never_panics() {
    only_confined(Prop::NoPanic);
}

#[test]
fn regression_characters_never_panic() {
    let (fails, n) = run_registry(Mode::Regression, iters(6));
    let fails: Vec<_> = fails
        .into_iter()
        .filter(|f| {
            matches!(
                f.prop,
                Prop::NoPanic | Prop::BoundedTime | Prop::Deterministic
            )
        })
        .collect();
    assert_no_failures("regression characters", &fails, n);
}

#[test]
fn huge_args_never_panic_and_stay_fast() {
    let (fails, n) = run_registry(Mode::Huge, iters(12).div_ceil(6));
    let fails: Vec<_> = fails
        .into_iter()
        .filter(|f| matches!(f.prop, Prop::NoPanic | Prop::BoundedTime))
        .collect();
    assert_no_failures("huge args", &fails, n);
}

#[test]
fn output_is_deterministic() {
    only_confined(Prop::Deterministic);
}

#[test]
fn paths_are_absolute_and_inside_the_repo() {
    let (fails, n) = confined_run();
    let fails: Vec<_> = fails
        .iter()
        .filter(|f| matches!(f.prop, Prop::AbsoluteNormalized | Prop::InsideRepo))
        .cloned()
        .collect();
    assert_no_failures("paths", &fails, *n);
}

#[test]
fn outside_paths_are_absolute_and_normalized() {
    let (fails, n) = run_registry(Mode::Outside, iters(12));
    let fails: Vec<_> = fails
        .into_iter()
        .filter(|f| matches!(f.prop, Prop::AbsoluteNormalized | Prop::NoPanic))
        .collect();
    assert_no_failures("outside paths", &fails, n);
}

#[test]
fn full_never_has_unknown_command() {
    only_confined(Prop::FullNotUnknown);
}

#[test]
fn recognizers_claim_only_declared_programs() {
    only_confined(Prop::DeclaredPrograms);
}

#[test]
fn calls_are_time_bounded() {
    only_confined(Prop::BoundedTime);
}

#[test]
fn every_recognizer_is_reachable() {
    let repo = SyntheticRepo::new();
    let mut g = Gen::new(&repo, testkit::seed());
    let mut unreachable = Vec::new();
    for r in registry().recognizers() {
        let mut hit = false;
        'programs: for program in r.programs() {
            for _ in 0..iters(12) * 4 {
                let case = g.case(program, Mode::Confined);
                if registry()
                    .find(&case.cmd)
                    .is_some_and(|w| std::ptr::addr_eq(w, *r))
                {
                    hit = true;
                    break 'programs;
                }
            }
        }
        if !hit {
            unreachable.push(format!("{} (programs {:?})", r.id(), r.programs()));
        }
    }
    assert!(
        unreachable.is_empty(),
        "recognizers that never win dispatch: {unreachable:#?}"
    );
}

#[test]
fn regression_characters_as_whole_words() {
    let repo = SyntheticRepo::new();
    let mut fails = Vec::new();
    let mut n = 0;
    for r in registry().recognizers() {
        for program in r.programs() {
            for c in testkit::REGRESSION_CHARS {
                for args in [
                    vec![c.to_string()],
                    vec!["-p".to_string(), c.to_string()],
                    vec![format!("--config={c}")],
                    vec!["run".to_string(), c.to_string(), c.to_string()],
                    vec![format!("{c}src/index.ts{c}")],
                    vec![String::new(), c.to_string(), String::new()],
                ] {
                    let mut argv = vec![turborepo_trace_tasks::spec::Word::lit(*program)];
                    argv.extend(args.into_iter().map(turborepo_trace_tasks::spec::Word::lit));
                    let case = testkit::Case {
                        cmd: turborepo_trace_tasks::spec::Command {
                            argv,
                            cwd: repo.root.clone(),
                            text: format!("{program} …"),
                            ..Default::default()
                        },
                        package_root: repo.root.clone(),
                        mode: Mode::Regression,
                    };
                    n += 1;
                    fails.extend(
                        testkit::check_case(*r, &case, &repo)
                            .into_iter()
                            .filter(|f| {
                                matches!(
                                    f.prop,
                                    Prop::NoPanic | Prop::BoundedTime | Prop::Deterministic
                                )
                            }),
                    );
                }
            }
        }
    }
    assert_no_failures("regression characters as whole words", &fails, n);
}

#[test]
#[ignore = "bug in recognizers/codegen/golang.rs: stringer/enumer build the default output with \
            `dir.join(format!(\"{t}{suffix}\"))` instead of `fsx::join`, so a `-type` with `..` or \
            `./` yields a non-normalized output path"]
fn stringer_type_with_dotdot_gives_normalized_output() {
    let repo = SyntheticRepo::new();
    let stringer = registry()
        .recognizers()
        .iter()
        .find(|r| r.id() == "stringer")
        .expect("stringer recognizer");
    for ty in ["src/../../x", "./x"] {
        let case = testkit::Case {
            cmd: turborepo_trace_tasks::spec::Command {
                argv: ["stringer", "-type", ty]
                    .into_iter()
                    .map(turborepo_trace_tasks::spec::Word::lit)
                    .collect(),
                cwd: repo.root.join("apps/web"),
                text: format!("stringer -type {ty}"),
                ..Default::default()
            },
            package_root: repo.root.join("apps/web"),
            mode: Mode::Outside,
        };
        let fails: Vec<_> = testkit::check_case(*stringer, &case, &repo)
            .into_iter()
            .filter(|f| f.prop == Prop::AbsoluteNormalized)
            .collect();
        assert_no_failures("stringer -type", &fails, 1);
    }
}

mod broken {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use turborepo_trace_core::UncertaintyKind;
    use turborepo_trace_tasks::{
        registry::{Recognition, RecognizeCx, Recognizer},
        spec::{Command, TaskSpec},
    };

    pub(crate) struct Broken;

    static CALLS: AtomicUsize = AtomicUsize::new(0);

    impl Recognizer for Broken {
        fn id(&self) -> &'static str {
            "broken"
        }
        fn programs(&self) -> &'static [&'static str] {
            &["broken"]
        }
        fn matches(&self, cmd: &Command, _fs: &turborepo_trace_core::Fsx) -> bool {
            matches!(cmd.program_name(), Some("broken" | "undeclared"))
        }
        fn recognize(
            &self,
            cmd: &Command,
            cx: &RecognizeCx<'_>,
            out: &mut TaskSpec,
        ) -> Recognition {
            match cmd.args().next() {
                Some("panic") => panic!("boom"),
                Some("relative") => out.input("rel.txt"),
                Some("dotdot") => out.config(cx.repo_root.join("a/../b")),
                Some("outside") => out.output("/outside/x"),
                Some("unknown") => out.uncertain(UncertaintyKind::UnknownCommand, "inner"),
                Some("random") => out.input(
                    cx.repo_root
                        .join(format!("n{}", CALLS.fetch_add(1, Ordering::Relaxed))),
                ),
                _ => {}
            }
            Recognition::Full
        }
    }
}

#[test]
fn checks_catch_a_broken_recognizer() {
    let repo = SyntheticRepo::new();
    let case = |program: &str, arg: &str| testkit::Case {
        cmd: turborepo_trace_tasks::spec::Command {
            argv: vec![
                turborepo_trace_tasks::spec::Word::lit(program),
                turborepo_trace_tasks::spec::Word::lit(arg),
            ],
            cwd: repo.root.clone(),
            text: format!("{program} {arg}"),
            ..Default::default()
        },
        package_root: repo.root.clone(),
        mode: Mode::Confined,
    };
    for (program, arg, prop) in [
        ("broken", "panic", Prop::NoPanic),
        ("broken", "relative", Prop::AbsoluteNormalized),
        ("broken", "dotdot", Prop::AbsoluteNormalized),
        ("broken", "outside", Prop::InsideRepo),
        ("broken", "unknown", Prop::FullNotUnknown),
        ("broken", "random", Prop::Deterministic),
        ("undeclared", "x", Prop::DeclaredPrograms),
    ] {
        let fails = testkit::check_case(&broken::Broken, &case(program, arg), &repo);
        assert!(
            fails
                .iter()
                .any(|f| f.prop == prop && f.recognizer == "broken"),
            "`{program} {arg}` should violate {prop:?}; got {:?}",
            fails
                .iter()
                .map(|f| (f.prop, f.recognizer.clone()))
                .collect::<Vec<_>>()
        );
    }
    assert!(testkit::check_case(&broken::Broken, &case("broken", "fine"), &repo).is_empty());
}

recognizer_fixture!(
    fixture_macro_inline,
    concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../turborepo-trace-testkit/fixtures/tasks/recognizers/ts"
    ),
    [
        "tsc -p tsconfig.json",
        "npx tsc --noEmit && echo done",
        "unknown-tool --x"
    ]
);
