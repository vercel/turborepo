//! Utilities for tracing and analyzing import dependencies in JavaScript and
//! TypeScript files. Provides functionality to discover and track module
//! imports across a codebase. Used for `turbo boundaries`

// miette's derive macro causes false positives for this lint
#![allow(unused_assignments)]
#![deny(clippy::all)]
mod import_finder;
mod tracer;

pub use import_finder::{ImportKind, ImportResult, find_imports};
pub use tracer::{ImportTraceType, ResolvedImport, TraceError, TraceResult, Tracer, parse_file};
