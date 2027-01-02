#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use turborepo_trace_lang_js::JsLanguage;
use turborepo_trace_testkit::{Config, conformance};

const CONFIG: Config = Config {
    samples: SAMPLES,
    comments: COMMENTS,
    strings: &ALL_STRINGS,
    corpus: CORPUS,
    tokens: TOKENS,
    ..Config::new("/testkit/sample.js")
};

conformance!(JsLanguage, CONFIG);
