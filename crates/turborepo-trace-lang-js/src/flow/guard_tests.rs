use super::tests::show;

const OPEN: &str = "require dir:<unknown> !computed_specifier/param";

#[test]
fn a_prefix_test_that_exits_bounds_the_load() {
    for exit in [
        "throw new Error('outside');",
        "return null;",
        "{ console.warn(name); throw new Error('outside'); }",
    ] {
        assert_eq!(
            show(&format!(
                "export function load(name: string) {{\n  if (!name.startsWith('./handlers/')) \
                 {exit}\n  return require(name);\n}}\n"
            )),
            "require dir:./handlers/* !partial_specifier/unknown",
            "{exit}"
        );
    }
    for exit in ["continue;", "break;"] {
        assert_eq!(
            show(&format!(
                "export function load(names: string[]) {{\n  for (const name of names) {{\n    if \
                 (!name.startsWith('./handlers/')) {exit}\n    require(name);\n  }}\n}}\n"
            )),
            "require dir:./handlers/* !partial_specifier/unknown",
            "{exit}"
        );
    }
}

#[test]
fn a_prefix_test_around_the_load_bounds_it() {
    let bounded = "require dir:./handlers/* !partial_specifier/unknown";
    for body in
        [
            "if (name.startsWith('./handlers/')) { return require(name); }\n  return null;",
            "return name.startsWith('./handlers/') ? require(name) : null;",
            "return name.startsWith('./handlers/') && require(name);",
            "if (!name.startsWith('./handlers/')) { return null; } else { return require(name); }",
            "return !name.startsWith('./handlers/') || require(name);",
            "if (typeof name === 'string' && name.startsWith('./handlers/')) return require(name);",
            "if (typeof name !== 'string' || !name.startsWith('./handlers/')) throw new \
             Error('x');\n  return require(name);",
            "if (name?.startsWith('./handlers/')) return require(name);",
            "if (!name.startsWith('./handlers/')) throw new Error('x'); else { return \
             require(name); }",
        ]
    {
        assert_eq!(
            show(&format!(
                "export function load(name: any) {{\n  {body}\n}}\n"
            )),
            bounded,
            "{body}"
        );
    }
}

#[test]
fn a_test_holds_inside_a_function_made_behind_it() {
    assert_eq!(
        show(
            "export function normalize(spec: unknown) {\n  if (typeof spec === 'string') {\n    \
             if (!spec.startsWith('./handlers/')) throw new Error('outside');\n    return [{ \
             handler: () => import(spec), modulePath: spec }];\n  }\n  return [];\n}\n"
        ),
        "dynamic_import dir:./handlers/* !partial_specifier/unknown"
    );
    assert_eq!(
        show(
            "export function normalize(spec: string) {\n  return [{ handler: async () => {\n    \
             if (!spec.startsWith('./handlers/')) throw new Error('outside');\n    return \
             import(spec);\n  } }];\n}\n"
        ),
        "dynamic_import dir:./handlers/* !partial_specifier/unknown"
    );
}

#[test]
fn the_prefix_is_evaluated_like_any_expression() {
    assert_eq!(
        show(
            "const DIR = './plugins/';\nexport function load(name: string) {\n  if \
             (!name.startsWith(DIR)) throw new Error('x');\n  return require(name);\n}\n"
        ),
        "require dir:./plugins/* !partial_specifier/unknown"
    );
    assert_eq!(
        show(
            "const base = path.join(__dirname, 'plugins');\nexport function load(file: string) \
             {\n  if (!file.startsWith(base + path.sep)) throw new Error('x');\n  return \
             require(file);\n}\n"
        ),
        "require dir:./plugins/* !partial_specifier/unknown"
    );
    assert_eq!(
        show(
            "export function load(name: string) {\n  if (!name.startsWith('./a/') && \
             !name.startsWith('./b/')) throw new Error('x');\n  return require(name);\n}\n"
        ),
        "require dir:./a/* | ./b/* !partial_specifier/unknown"
    );
    assert_eq!(
        show(
            "export function load(name: string) {\n  if (!name.startsWith('./handlers/')) throw \
             new Error('x');\n  const file = name + '.js';\n  return require(file);\n}\n"
        ),
        "require dir:./handlers/*.js !partial_specifier/unknown"
    );
}

#[test]
fn membership_in_a_list_of_the_file_bounds_the_load() {
    let both = "require dir:./a | ./b";
    assert_eq!(
        show(
            "const ALLOWED = ['./a', './b'];\nexport function load(name: string) {\n  if \
             (!ALLOWED.includes(name)) throw new Error('x');\n  return require(name);\n}\n"
        ),
        both
    );
    assert_eq!(
        show(
            "const ALLOWED = new Set(['./a', './b']);\nexport function load(name: string) {\n  if \
             (ALLOWED.has(name)) return require(name);\n}\n"
        ),
        both
    );
}

#[test]
fn an_anchored_regular_expression_bounds_the_load() {
    assert_eq!(
        show(
            "export function load(name: string) {\n  if \
             (!/^\\.\\/(handlers|hooks)\\/[\\w-]+$/.test(name)) throw new Error('x');\n  return \
             require(name);\n}\n"
        ),
        "require dir:./handlers/* | ./hooks/* !partial_specifier/unknown"
    );
}

#[test]
fn shapes_that_only_look_like_a_guard_leave_the_load_open() {
    for (why, body) in [
        (
            "the test does not exit",
            "if (!name.startsWith('./handlers/')) console.warn('outside');\n  return \
             require(name);",
        ),
        (
            "the load is in the branch where the test failed",
            "if (name.startsWith('./handlers/')) return null;\n  return require(name);",
        ),
        (
            "the load is in the alternate",
            "if (name.startsWith('./handlers/')) { return null; } else { return require(name); }",
        ),
        (
            "the test comes after the load",
            "const m = require(name);\n  if (!name.startsWith('./handlers/')) throw new \
             Error('x');\n  return m;",
        ),
        (
            "one side of || says nothing",
            "if (name.startsWith('./handlers/') || other) return require(name);",
        ),
        (
            "an exit behind && with something unknown",
            "if (!name.startsWith('./handlers/') && other) throw new Error('x');\n  return \
             require(name);",
        ),
        (
            "another binding is tested",
            "if (!other.startsWith('./handlers/')) throw new Error('x');\n  return require(name);",
        ),
        (
            "the prefix is not known",
            "if (!name.startsWith(other)) throw new Error('x');\n  return require(name);",
        ),
        (
            "an empty prefix",
            "if (!name.startsWith('')) throw new Error('x');\n  return require(name);",
        ),
        (
            "startsWith from a position",
            "if (!name.startsWith('./handlers/', 2)) throw new Error('x');\n  return \
             require(name);",
        ),
        (
            "endsWith",
            "if (!name.endsWith('.js')) throw new Error('x');\n  return require(name);",
        ),
        (
            "a substring test",
            "if (!name.includes('./handlers/')) throw new Error('x');\n  return require(name);",
        ),
        (
            "includes of a string",
            "if (!'./a ./b'.includes(name)) throw new Error('x');\n  return require(name);",
        ),
        (
            "a regular expression that is not anchored",
            "if (!/handlers\\//.test(name)) throw new Error('x');\n  return require(name);",
        ),
        (
            "a case-insensitive regular expression",
            "if (!/^\\.\\/handlers\\//i.test(name)) throw new Error('x');\n  return require(name);",
        ),
        (
            "the exit is inside a nested function",
            "const check = () => { if (!name.startsWith('./handlers/')) throw new Error('x'); \
             };\n  return require(name);",
        ),
        (
            "the test is in a try block the load is not in",
            "try { if (!name.startsWith('./handlers/')) throw new Error('x'); } catch {}\n  \
             return require(name);",
        ),
    ] {
        assert_eq!(
            show(&format!(
                "export function load(name: any, other: any) {{\n  {body}\n}}\n"
            )),
            OPEN,
            "{why}"
        );
    }
}

#[test]
fn a_binding_that_can_change_is_not_narrowed() {
    assert_eq!(
        show(
            "export function load(name: any, other: any) {\n  if \
             (!name.startsWith('./handlers/')) throw new Error('x');\n  name = other;\n  return \
             require(name);\n}\n"
        ),
        OPEN
    );
    assert!(
        show(
            "export function load(input: any) {\n  let name = input;\n  if \
             (!name.startsWith('./handlers/')) throw new Error('x');\n  return require(name);\n}\n"
        )
        .contains("computed_specifier")
    );
    let out = show(
        "export function load(name: any) {\n  if (!name.startsWith('./handlers/')) throw new \
         Error('x');\n  arguments[0] = arguments[1];\n  return require(name);\n}\n",
    );
    assert!(
        !out.is_empty() && out.lines().all(|l| l.contains("computed_specifier")),
        "{out}"
    );
}

#[test]
fn an_exit_in_front_of_a_function_declaration_says_nothing_about_its_body() {
    assert_eq!(
        show(
            "export function outer(name: any) {\n  if (!name.startsWith('./handlers/')) throw new \
             Error('x');\n  return inner;\n  function inner() { return require(name); }\n}\n"
        ),
        "require dir:<unknown> !computed_specifier/param"
    );
    assert_eq!(
        show(
            "export function outer(name: any) {\n  if (!name.startsWith('./handlers/')) throw new \
             Error('x');\n  return function inner() { return require(name); };\n}\n"
        ),
        "require dir:./handlers/* !partial_specifier/unknown"
    );
}

#[test]
fn a_list_changed_by_code_that_is_not_evaluated_bounds_nothing() {
    assert!(
        show(
            "import { fill } from './fill';\nconst ALLOWED = ['./a'];\nfill(ALLOWED);\nexport \
             function load(name: string) {\n  if (!ALLOWED.includes(name)) throw new \
             Error('x');\n  return require(name);\n}\n"
        )
        .contains("computed_specifier")
    );
    assert_eq!(
        show(
            "const ALLOWED = { includes: () => true };\nexport function load(name: string) {\n  \
             if (!ALLOWED.includes(name)) throw new Error('x');\n  return require(name);\n}\n"
        ),
        OPEN
    );
}

#[test]
fn known_alternatives_stay_next_to_the_bound() {
    let out = show(
        "export function load(name: string) {\n  if (!name.startsWith('./handlers/')) throw new \
         Error('x');\n  return require(name);\n}\nload('./handlers/first');\n",
    );
    assert!(out.contains("./handlers/*"), "{out}");
    assert!(!out.contains("computed_specifier"), "{out}");
}

#[test]
fn many_loads_after_a_long_statement_prefix_stay_linear() {
    const PREFIX: usize = 1_000_000;
    const LOADS: usize = 4_000;
    let mut src = String::from(
        "export function load(name: string) {\n  if (!name.startsWith('./handlers/')) throw new \
         Error('x');\n",
    );
    for _ in 0..PREFIX {
        src.push(';');
    }
    for _ in 0..LOADS {
        src.push_str("require(name);");
    }
    src.push_str("}\n");
    let t = std::time::Instant::now();
    let out = show(&src);
    assert!(t.elapsed().as_secs() < 5, "{:?}", t.elapsed());
    let bounded = "require dir:./handlers/* !partial_specifier/unknown";
    assert_eq!(out.lines().count(), LOADS);
    assert!(
        out.lines().all(|l| l == bounded),
        "{}",
        out.lines().next().unwrap_or_default()
    );
}

#[test]
fn many_exit_guards_before_loads_stay_linear() {
    const GUARDS: usize = 200_000;
    const LOADS: usize = 4_000;
    let mut src = String::from(
        "export function load(name: string, a: any) {\n  if (!name.startsWith('./handlers/')) \
         throw new Error('x');\n",
    );
    for _ in 0..GUARDS {
        src.push_str("if(a)return;");
    }
    for _ in 0..LOADS {
        src.push_str("require(name);");
    }
    src.push_str("}\n");
    let t = std::time::Instant::now();
    let out = show(&src);
    assert!(t.elapsed().as_secs() < 5, "{:?}", t.elapsed());
    assert_eq!(out.lines().count(), LOADS);
    assert!(
        out.lines().all(|l| l == OPEN),
        "{}",
        out.lines().next().unwrap_or_default()
    );
}
