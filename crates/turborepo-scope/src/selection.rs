//! The parsed package selection for one scope resolution.
//!
//! [`Selection`] owns the filter selectors, the `--affected` Git range, and the
//! directory the command was run from. Resolvers read these fields from one
//! value instead of reconstructing them from the full run options.

use std::sync::Arc;

use turbopath::AnchoredSystemPathBuf;
use turborepo_types::ScopeOpts;

use crate::TargetSelector;

/// The parsed package selection for one scope resolution.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Selection {
    selectors: Arc<[TargetSelector]>,
    affected_range: Option<(Option<String>, Option<String>)>,
    pkg_inference_root: Option<AnchoredSystemPathBuf>,
}

impl Selection {
    pub fn new(
        selectors: impl Into<Arc<[TargetSelector]>>,
        affected_range: Option<(Option<String>, Option<String>)>,
        pkg_inference_root: Option<AnchoredSystemPathBuf>,
    ) -> Self {
        Self {
            selectors: selectors.into(),
            affected_range,
            pkg_inference_root,
        }
    }

    /// Build the selection from the run's scope options and its parsed filter
    /// selectors.
    pub fn from_scope_opts(scope: &ScopeOpts, selectors: impl Into<Arc<[TargetSelector]>>) -> Self {
        Self::new(
            selectors,
            scope.affected_range.clone(),
            scope.pkg_inference_root.clone(),
        )
    }

    pub fn selectors(&self) -> &[TargetSelector] {
        &self.selectors
    }

    pub fn affected_range(&self) -> Option<&(Option<String>, Option<String>)> {
        self.affected_range.as_ref()
    }

    pub fn pkg_inference_root(&self) -> Option<&AnchoredSystemPathBuf> {
        self.pkg_inference_root.as_ref()
    }

    pub fn with_selectors(mut self, selectors: impl Into<Arc<[TargetSelector]>>) -> Self {
        self.selectors = selectors.into();
        self
    }

    pub fn with_affected_range(
        mut self,
        affected_range: Option<(Option<String>, Option<String>)>,
    ) -> Self {
        self.affected_range = affected_range;
        self
    }

    pub fn without_affected_range(mut self) -> Self {
        self.affected_range = None;
        self
    }

    pub fn without_package_inference(mut self) -> Self {
        self.pkg_inference_root = None;
        self
    }
}

#[cfg(test)]
mod tests {
    use turbopath::AnchoredSystemPathBuf;

    use super::*;

    fn selector(name: &str) -> TargetSelector {
        TargetSelector {
            name_pattern: name.to_string(),
            raw: name.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn scope_options_fill_one_selection() {
        let scope = ScopeOpts {
            affected_range: Some((Some("main".to_string()), Some("HEAD".to_string()))),
            pkg_inference_root: Some(AnchoredSystemPathBuf::from_raw("packages/app").unwrap()),
            ..Default::default()
        };
        let selection = Selection::from_scope_opts(&scope, [selector("app")]);

        assert_eq!(selection.selectors(), [selector("app")]);
        assert_eq!(
            selection.affected_range(),
            Some(&(Some("main".to_string()), Some("HEAD".to_string())))
        );
        assert_eq!(
            selection.pkg_inference_root(),
            Some(&AnchoredSystemPathBuf::from_raw("packages/app").unwrap())
        );
    }

    #[test]
    fn clearing_one_selection_field_keeps_the_others() {
        let selection = Selection::new(
            [selector("app")],
            Some((Some("main".to_string()), None)),
            Some(AnchoredSystemPathBuf::from_raw("packages/app").unwrap()),
        );

        let without_affected = selection.clone().without_affected_range();
        assert_eq!(without_affected.affected_range(), None);
        assert_eq!(without_affected.selectors(), selection.selectors());
        assert_eq!(
            without_affected.pkg_inference_root(),
            selection.pkg_inference_root()
        );

        let without_inference = selection.clone().without_package_inference();
        assert_eq!(without_inference.pkg_inference_root(), None);
        assert_eq!(
            without_inference.affected_range(),
            selection.affected_range()
        );
        assert_eq!(without_inference.selectors(), selection.selectors());

        let narrowed = selection.clone().with_selectors([selector("lib")]);
        assert_eq!(narrowed.selectors(), [selector("lib")]);
        assert_eq!(narrowed.affected_range(), selection.affected_range());
        assert_eq!(
            narrowed.pkg_inference_root(),
            selection.pkg_inference_root()
        );
    }
}
