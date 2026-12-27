//! Per-file facts: what a language plugin records with a file's extraction
//! besides its references, and other files' analyses need.
//!
//! A fact is a pure function of a file's text. It crosses
//! [`Language::extract`](crate::Language::extract) through
//! [`RefSink::fact`](crate::RefSink::fact), is cached with the extraction and
//! is stored as a tagged string: [`Fact::TAG`], which names the kind of fact,
//! and an encoding only the kind owns. The extension cache and the shards
//! keep the text, so the kind's stored form is its own business.
//!
//! The kinds:
//!
//! | kind | tag |
//! |---|---|
//! | [`EnvFact`](crate::env::EnvFact) | `env:` |
//! | [`Names`](crate::names::Names) | `names:` |
//! | [`TestNames`](crate::names::TestNames) | `names-test:` |
//! | `turborepo_trace_lang_js::mocks::MockScan` | `mock:` |
//! | `turborepo_trace_lang_js::symbols::relation::Relation` | `exports:` |

/// A kind of per-file fact.
pub trait Fact: Sized {
    /// Prefix of the stored string that names the kind of fact.
    const TAG: &'static str;

    /// What a stored fact reads as: a view borrowing from the stored text when
    /// it can.
    type Decoded<'a>;

    /// The stored string: [`Fact::TAG`] and the encoded fact.
    fn encode(&self) -> String;

    /// Reads a stored fact of this kind. `None` for another kind of fact and
    /// for malformed text.
    fn decode(text: &str) -> Option<Self::Decoded<'_>>;
}

#[cfg(test)]
mod tests {
    use super::Fact;
    use crate::{
        env::EnvFact,
        names::{Names, TAG, TEST_TAG, TestNames},
    };

    #[test]
    fn every_fact_kind_has_its_own_tag() {
        // The written form of the tags: a fact read from an older shard keeps
        // being read.
        assert_eq!(<EnvFact as Fact>::TAG, "env:");
        assert_eq!(<Names as Fact>::TAG, TAG);
        assert_eq!(<Names as Fact>::TAG, "names:");
        assert_eq!(<TestNames as Fact>::TAG, TEST_TAG);
        assert_eq!(<TestNames as Fact>::TAG, "names-test:");
    }

    #[test]
    fn a_fact_reads_only_under_its_own_tag() {
        let names = Names::default();
        let test_names = TestNames(names.clone()).encode();
        assert!(test_names.starts_with("names-test:"));
        assert!(TestNames::decode(&names.encode()).is_none());
        assert!(Names::decode(&test_names).is_none());
        assert_eq!(EnvFact::decode(&test_names), None);
        assert!(TestNames::decode(&test_names).is_some());
    }
}
