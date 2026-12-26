use std::cell::Cell;

use nom::{
    IResult,
    branch::alt,
    bytes::complete::{escaped_transform, is_not, tag, take_till},
    character::complete::{anychar, char as nom_char, crlf, newline, none_of, satisfy, space1},
    combinator::{all_consuming, map, not, opt, peek, recognize, value},
    multi::{count, many0, many1},
    sequence::{delimited, pair, preceded, separated_pair, terminated, tuple},
};
use regex::regex;
use serde_json::Value;

/// A document may nest this many levels. A yarn v1 lockfile nests three
/// (`entry` -> `dependencies` -> `name "version"`), and the parser recurses a
/// stack frame per level, so deep enough nesting overflows the thread that
/// parses it.
const MAX_DEPTH: usize = 64;

/// Bytes one parsed value costs on top of the bytes it holds. Counting values
/// says nothing about an entry that carries a half megabyte string, which a
/// multi-key line duplicates as heavily as a million small ones.
pub(super) const VALUE_COST: usize = 32;

/// Bytes a document may duplicate per byte of itself. A multi-key line gives
/// every key on it its own copy of the value, so nesting them duplicates a
/// subtree once per key per level: two keys over forty levels is a trillion
/// values out of a few hundred bytes. Duplicating is charged against this
/// budget, so a document of any size parses in memory proportional to that
/// size.
const EXPANSION_BUDGET_FACTOR: usize = 32;

pub(crate) fn parse_syml(input: &str) -> Result<Value, super::Error> {
    let budget = Budget::of(input);
    match all_consuming(property_statements(0, &budget))(input) {
        Ok((_, value)) => Ok(value),
        // nom reports a refusal as a plain parse failure, so which bound the
        // document passed is read back from the budget.
        Err(e) => Err(match budget.refusal() {
            Some(Refusal::Nesting) => super::Error::Nests {
                max_depth: MAX_DEPTH,
            },
            Some(Refusal::Expansion { spent, limit }) => super::Error::Expands { spent, limit },
            None => super::Error::SymlParse(e.to_string()),
        }),
    }
}

/// The bound the parser keeps on a document, and the one it passed if it
/// stopped because of it.
pub(super) struct Budget {
    limit: usize,
    spent: Cell<usize>,
    refusal: Cell<Option<Refusal>>,
}

#[derive(Debug, Clone, Copy)]
enum Refusal {
    /// A value nested [`MAX_DEPTH`] levels deep.
    Nesting,
    /// More bytes duplicated than the budget allows.
    Expansion { spent: usize, limit: usize },
}

impl Budget {
    pub(super) fn of(input: &str) -> Self {
        Self {
            limit: input.len().saturating_mul(EXPANSION_BUDGET_FACTOR),
            spent: Cell::new(0),
            refusal: Cell::new(None),
        }
    }

    /// False for a value nested [`MAX_DEPTH`] levels deep.
    fn nest(&self, level: usize) -> bool {
        if level < MAX_DEPTH {
            return true;
        }
        self.refuse(Refusal::Nesting);
        false
    }

    /// False once `bytes` more duplicated bytes would pass the budget.
    pub(super) fn charge(&self, bytes: usize) -> bool {
        let spent = self.spent.get().saturating_add(bytes);
        self.spent.set(spent);
        if spent <= self.limit {
            return true;
        }
        self.refuse(Refusal::Expansion {
            spent,
            limit: self.limit,
        });
        false
    }

    fn refuse(&self, refusal: Refusal) {
        if self.refusal.get().is_none() {
            self.refusal.set(Some(refusal));
        }
    }

    fn refusal(&self) -> Option<Refusal> {
        self.refusal.get()
    }
}

/// Bytes the parsed tree occupies, which is what a multi-key line duplicates
/// per key.
fn value_bytes(value: &Value) -> usize {
    match value {
        Value::Object(map) => {
            VALUE_COST
                + map
                    .iter()
                    .map(|(key, value)| key.len() + value_bytes(value))
                    .sum::<usize>()
        }
        Value::Array(items) => VALUE_COST + items.iter().map(value_bytes).sum::<usize>(),
        Value::String(text) => VALUE_COST + text.len(),
        _ => VALUE_COST,
    }
}

/// The failure every refusal turns into.
fn too_large<T>(input: &str) -> IResult<&str, T> {
    Err(nom::Err::Failure(nom::error::Error::new(
        input,
        nom::error::ErrorKind::TooLarge,
    )))
}

// Array and map types
fn item_statements<'a>(
    level: usize,
    budget: &'a Budget,
) -> impl Fn(&str) -> IResult<&str, Value> + 'a {
    move |i: &str| map(many0(item_statement(level, budget)), Value::Array)(i)
}

fn item_statement<'a>(
    level: usize,
    budget: &'a Budget,
) -> impl Fn(&str) -> IResult<&str, Value> + 'a {
    move |i: &str| {
        let (i, _) = indent(level)(i)?;
        let (i, _) = nom_char('-')(i)?;
        let (i, _) = blankspace(i)?;
        expression(level, budget)(i)
    }
}

fn property_statements<'a>(
    level: usize,
    budget: &'a Budget,
) -> impl Fn(&str) -> IResult<&str, Value> + 'a {
    move |i: &str| {
        let (i, properties) = many0(property_statement(level, budget))(i)?;
        let mut map = serde_json::Map::new();
        for (key, value) in properties.into_iter().flatten() {
            map.insert(key, value);
        }
        Ok((i, Value::Object(map)))
    }
}

fn property_statement<'a>(
    level: usize,
    budget: &'a Budget,
) -> impl Fn(&str) -> IResult<&str, Vec<(String, Value)>> + 'a {
    move |i: &str| {
        alt((
            value(
                vec![],
                tuple((
                    opt(blankspace),
                    opt(pair(nom_char('#'), many1(pair(not(eol), anychar)))),
                    many1(eol_any),
                )),
            ),
            map(
                preceded(
                    indent(level),
                    separated_pair(name, wrapped_colon, expression(level, budget)),
                ),
                |entry| vec![entry],
            ),
            // legacy names
            map(
                preceded(
                    indent(level),
                    separated_pair(legacy_name, wrapped_colon, expression(level, budget)),
                ),
                |entry| vec![entry],
            ),
            // legacy prop without colon
            map(
                preceded(
                    indent(level),
                    separated_pair(
                        legacy_name,
                        blankspace,
                        terminated(legacy_literal, many1(eol_any)),
                    ),
                ),
                |entry| vec![entry],
            ),
            multikey_property_statement(level, budget),
        ))(i)
    }
}

fn multikey_property_statement<'a>(
    level: usize,
    budget: &'a Budget,
) -> impl Fn(&str) -> IResult<&str, Vec<(String, Value)>> + 'a {
    move |i: &str| {
        let (i, ()) = indent(level)(i)?;
        let (i, property) = legacy_name(i)?;
        let (i, others) = many1(preceded(
            delimited(opt(blankspace), nom_char(','), opt(blankspace)),
            legacy_name,
        ))(i)?;
        let (i, _) = wrapped_colon(i)?;
        let (i, value) = expression(level, budget)(i)?;

        // Every key past the first gets its own copy of the value, so charge
        // the bytes those copies take before making them.
        if !budget.charge(
            others
                .len()
                .saturating_mul(VALUE_COST.saturating_add(value_bytes(&value))),
        ) {
            return too_large(i);
        }

        Ok((
            i,
            std::iter::once(property)
                .chain(others)
                .map(|key| (key, value.clone()))
                .collect(),
        ))
    }
}

fn wrapped_colon(i: &str) -> IResult<&str, char> {
    delimited(opt(blankspace), nom_char(':'), opt(blankspace))(i)
}

fn expression<'a>(level: usize, budget: &'a Budget) -> impl Fn(&str) -> IResult<&str, Value> + 'a {
    move |i: &str| {
        if !budget.nest(level) {
            return too_large(i);
        }
        alt((
            preceded(
                tuple((
                    peek(tuple((eol, indent(level + 1), nom_char('-'), blankspace))),
                    eol_any,
                )),
                item_statements(level + 1, budget),
            ),
            preceded(eol, property_statements(level + 1, budget)),
            terminated(literal, many1(eol_any)),
        ))(i)
    }
}

fn indent(level: usize) -> impl Fn(&str) -> IResult<&str, ()> {
    move |i: &str| {
        let (i, _) = count(nom_char(' '), level * 2)(i)?;
        Ok((i, ()))
    }
}

// Simple types

fn name(i: &str) -> IResult<&str, String> {
    alt((string, pseudostring))(i)
}

fn legacy_name(i: &str) -> IResult<&str, String> {
    alt((
        string,
        map(recognize(many1(pseudostring_legacy)), |s| s.to_string()),
    ))(i)
}

fn literal(i: &str) -> IResult<&str, Value> {
    alt((
        value(Value::Null, null),
        map(boolean, Value::Bool),
        map(string, Value::String),
        map(pseudostring, Value::String),
    ))(i)
}

fn legacy_literal(i: &str) -> IResult<&str, Value> {
    alt((
        value(Value::Null, null),
        map(string, Value::String),
        map(pseudostring_legacy, Value::String),
    ))(i)
}

fn pseudostring(i: &str) -> IResult<&str, String> {
    let (i, pseudo) = recognize(pseudostring_inner)(i)?;
    Ok((i, regex!(r"^ *| *$").replace_all(pseudo, "").into_owned()))
}

fn pseudostring_inner(i: &str) -> IResult<&str, ()> {
    let (i, _) = none_of("\r\n\t ?:,][{}#&*!|>'\"%@`-")(i)?;
    let (i, _) = many0(tuple((opt(blankspace), none_of("\r\n\t ,][{}:#\"'"))))(i)?;
    Ok((i, ()))
}

fn pseudostring_legacy(i: &str) -> IResult<&str, String> {
    let (i, pseudo) = recognize(pseudostring_legacy_inner)(i)?;
    let replaced = regex!(r"^ *| *$").replace_all(pseudo, "").into_owned();
    Ok((i, replaced))
}

fn pseudostring_legacy_inner(i: &str) -> IResult<&str, ()> {
    let (i, _) = opt(tag("--"))(i)?;
    let (i, _) = satisfy(|c| c.is_ascii_alphanumeric() || c == '/')(i)?;
    let (i, _) = take_till(|c| "\r\n\t :,".contains(c))(i)?;
    Ok((i, ()))
}

// String parsing

fn null(i: &str) -> IResult<&str, &str> {
    tag("null")(i)
}

fn boolean(i: &str) -> IResult<&str, bool> {
    alt((value(true, tag("true")), value(false, tag("false"))))(i)
}

fn string(i: &str) -> IResult<&str, String> {
    alt((empty_string, delimited(tag("\""), syml_chars, tag("\""))))(i)
}

fn empty_string(i: &str) -> IResult<&str, String> {
    let (i, _) = tag(r#""""#)(i)?;
    Ok((i, "".to_string()))
}

fn syml_chars(i: &str) -> IResult<&str, String> {
    // The SYML grammar provided by Yarn2+ includes escape sequences that weren't
    // supported by the yarn1 parser. We diverge from the Yarn2+ provided
    // grammar to match the actual parser used by yarn1.
    escaped_transform(
        is_not("\"\\"),
        '\\',
        alt((
            value("\"", tag("\"")),
            value("\\", tag("\\")),
            value("/", tag("/")),
            value("\n", tag("n")),
            value("\r", tag("r")),
            value("\t", tag("t")),
        )),
    )(i)
}

// Spaces
fn blankspace(i: &str) -> IResult<&str, &str> {
    space1(i)
}

fn eol_any(i: &str) -> IResult<&str, &str> {
    recognize(tuple((eol, many0(tuple((opt(blankspace), eol))))))(i)
}

fn eol(i: &str) -> IResult<&str, &str> {
    alt((crlf, value("\n", newline), value("\r", nom_char('\r'))))(i)
}

#[cfg(test)]
mod test {
    use serde_json::json;
    use test_case::test_case;

    use super::*;

    #[test_case("null", Value::Null ; "null")]
    #[test_case("false", Value::Bool(false) ; "literal false")]
    #[test_case("true", Value::Bool(true) ; "literal true")]
    #[test_case("\"\"", Value::String("".into()) ; "empty string literal")]
    #[test_case("\"foo\"", Value::String("foo".into()) ; "quoted string literal")]
    #[test_case("foo", Value::String("foo".into()) ; "unquoted string literal")]
    fn test_literal(input: &str, expected: Value) {
        let (_, actual) = literal(input).unwrap();
        assert_eq!(actual, expected);
    }

    #[test_case("name: foo", "name" ; "basic")]
    #[test_case("technically a name: foo", "technically a name" ; "multiword name")]
    fn test_name(input: &str, expected: &str) {
        let (_, actual) = name(input).unwrap();
        assert_eq!(actual, expected);
    }

    #[test_case("foo@1:", "foo@1" ; "name with colon terminator")]
    #[test_case("\"foo@1\":", "foo@1" ; "qutoed name with colon terminator")]
    #[test_case("name foo", "name" ; "name without colon terminator")]
    fn test_legacy_name(input: &str, expected: &str) {
        let (_, actual) = legacy_name(input).unwrap();
        assert_eq!(actual, expected);
    }

    #[test_case("null\n", Value::Null ; "null")]
    #[test_case("\"foo\"\n", json!("foo") ; "basic string")]
    #[test_case("\n  name: foo\n", json!({ "name": "foo" }) ; "basic object")]
    fn test_expression(input: &str, expected: Value) {
        let (_, actual) = expression(0, &Budget::of(input))(input).unwrap();
        assert_eq!(actual, expected);
    }

    #[test_case("# a comment\n", vec![] ; "comment")]
    #[test_case("foo: null\n", vec![("foo".into(), Value::Null)] ; "single property")]
    #[test_case("name foo\n", vec![("name".into(), json!("foo"))] ; "legacy property")]
    fn test_property_statement(input: &str, expected: Vec<(String, Value)>) {
        let (_, actual) = property_statement(0, &Budget::of(input))(input).unwrap();
        assert_eq!(actual, expected);
    }

    #[test_case("name: foo\n", json!({"name": "foo"}) ; "single property object")]
    #[test_case("\"name\": foo\n", json!({"name": "foo"}) ; "single quoted property object")]
    #[test_case("name foo\n", json!({"name": "foo"}) ; "single property without colon object")]
    #[test_case("# comment\nname: foo\n", json!({"name": "foo"}) ; "comment doesn't affect object")]
    #[test_case("name foo\nversion \"1.2.3\"\n", json!({"name": "foo", "version": "1.2.3"}) ; "multi-property object")]
    #[test_case("foo:\n  version \"1.2.3\"\n", json!({"foo": {"version": "1.2.3"}}) ; "nested object")]
    #[test_case("foo, bar, baz:\n  version \"1.2.3\"\n", json!({
        "foo": {"version": "1.2.3"},
        "bar": {"version": "1.2.3"},
        "baz": {"version": "1.2.3"},
    }) ; "multi-key object")]
    fn test_property_statements(input: &str, expected: Value) {
        let (_, actual) = property_statements(0, &Budget::of(input))(input).unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn refuses_a_document_that_expands_past_its_budget() {
        // Forty levels of two-key maps is 2^40 values out of under a kilobyte.
        let mut input: String = (0..=40).fold(String::new(), |mut input, level| {
            input.push_str(&" ".repeat(level * 2));
            input.push_str(&format!("k{level}a, k{level}b:\n"));
            input
        });
        input.push_str(&format!("{}name: foo\n", " ".repeat(41 * 2)));

        let error = parse_syml(&input).unwrap_err();
        assert!(
            matches!(error, super::super::Error::Expands { .. }),
            "{error}"
        );
    }

    #[test]
    fn refuses_a_document_that_duplicates_one_long_value() {
        // A value costs its length, not its shape: one key holding a long
        // string duplicates the whole string, so a wide enough line over it is
        // refused even though the document holds few values.
        let keys: Vec<String> = (0..1_000).map(|key| format!("k{key}")).collect();
        let input = format!("{}:\n  name: {}\n", keys.join(", "), "x".repeat(1 << 17));

        let error = parse_syml(&input).unwrap_err();
        assert!(
            matches!(error, super::super::Error::Expands { .. }),
            "{error}"
        );
    }

    #[test]
    fn refuses_a_document_that_nests_past_its_depth() {
        // Single-key maps duplicate nothing, so only the depth bound stops
        // them before the recursion overflows the stack.
        let mut input: String = (0..=MAX_DEPTH).fold(String::new(), |mut input, level| {
            input.push_str(&" ".repeat(level * 2));
            input.push_str(&format!("k{level}:\n"));
            input
        });
        input.push_str(&format!("{}name: foo\n", " ".repeat((MAX_DEPTH + 1) * 2)));

        let error = parse_syml(&input).unwrap_err();
        assert!(
            matches!(error, super::super::Error::Nests { .. }),
            "{error}"
        );
    }
}
