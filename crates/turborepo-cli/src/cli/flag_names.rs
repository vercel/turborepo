//! Flag names read from the grammar instead of restated beside it.
//!
//! [`Args::parse_args`](super::Args::parse_args) has to answer questions about
//! flags before it knows which command ran: whether a flag may be given twice,
//! whether a switch may carry a value. The `usage` tables the derive builds
//! already answer both, so a flag is declared once and never described again.

use std::{collections::BTreeSet, ffi::OsStr};

use usage::spec::{CommandMeta, FlagMeta};

use super::Args;

/// Whether a flag collects values: one per occurrence when it is repeatable,
/// several from one occurrence when it is variadic.
fn collects(flag: &FlagMeta<'_>) -> bool {
    flag.repeatable || flag.flag.variadic
}

/// The root of the grammar, as the derive built it.
pub(crate) fn root() -> &'static CommandMeta<'static> {
    Args::spec().root
}

/// Visit every flag in the grammar with the command names that reach it, the
/// root first as an empty path.
pub(crate) fn each_flag(visit: &mut impl FnMut(&[&'static str], &'static FlagMeta<'static>)) {
    fn walk(
        meta: &'static CommandMeta<'static>,
        path: &mut Vec<&'static str>,
        visit: &mut impl FnMut(&[&'static str], &'static FlagMeta<'static>),
    ) {
        for flag in meta.flags {
            visit(path, flag);
        }
        for subcommand in meta.subcommands {
            path.push(subcommand.cmd.name);
            walk(subcommand, path, visit);
            path.pop();
        }
    }

    walk(root(), &mut Vec::new(), visit);
}

/// Every long spelling in the grammar of a flag that collects values, bare of
/// its leading `--`.
///
/// [`Args::reject_duplicate_scalar_flags`](super::Args) refuses a repeated flag
/// so `--force=a --force=b` is an error instead of keeping one of them. A flag
/// that collects values is the exception: repeating it is how a second value is
/// given, so it must not be refused.
pub(crate) fn collecting() -> BTreeSet<&'static str> {
    let mut names = BTreeSet::new();
    each_flag(&mut |_, flag| {
        if collects(flag) {
            names.extend(flag.flag.longs.iter().copied());
        }
    });
    names
}

/// The long spellings a command declares of flags that take no value, bare of
/// their leading `--`.
///
/// A switch with an attached value reaches the parser as the switch alone, so
/// the value is dropped without a word. Whoever wrote it meant it, and has to
/// be told instead.
pub(crate) fn switches(meta: &'static CommandMeta<'static>) -> BTreeSet<&'static str> {
    meta.flags
        .iter()
        .filter(|flag| !flag.flag.takes_value && !flag.flag.bool_value)
        .flat_map(|flag| flag.flag.longs.iter().copied())
        .collect()
}

/// The switch a word attaches a value to, when `switches` holds that switch.
pub(crate) fn switch_with_value<'w>(switches: &BTreeSet<&str>, word: &'w OsStr) -> Option<&'w str> {
    let (switch, _) = word.to_str()?.strip_prefix("--")?.split_once('=')?;
    switches.contains(switch).then_some(switch)
}
