//! Module for code related to "extends" behavior for task definitions

use turborepo_spanned::Spanned;
use turborepo_task_id::TaskName;

use crate::{
    TaskConfig,
    processed::{Inheritable, ProcessedCommand, ProcessedInputs},
    task_fields::{DependsOnEntry, EnvPattern, Glob},
};

/// Merges one field of a `TaskConfig` when another definition is layered on
/// top.
pub(crate) trait MergeField {
    fn merge_field(&mut self, other: Self);
}

impl<T> MergeField for Option<Spanned<T>> {
    fn merge_field(&mut self, other: Self) {
        if other.is_some() {
            *self = other;
        }
    }
}

impl MergeField for Option<ProcessedCommand> {
    fn merge_field(&mut self, other: Self) {
        if other.is_some() {
            *self = other;
        }
    }
}

impl<T: InheritableValue> MergeField for Option<Inheritable<T>> {
    fn merge_field(&mut self, other: Self) {
        let Some(other) = other else {
            return;
        };
        let this = self.get_or_insert_with(Inheritable::default);
        if other.extends {
            this.value.inherit(other.value);
        } else {
            this.value = other.value;
        }
        this.extends = other.extends;
    }
}

/// The payload of an `Inheritable` field when a child asks to extend it.
pub(crate) trait InheritableValue: Default {
    fn inherit(&mut self, other: Self);
}

/// One item of an inheritable list.
pub(crate) trait InheritableItem: Sized {
    fn inherit_items(this: &mut Vec<Self>, other: Vec<Self>) {
        this.extend(other);
    }
}

impl<T: InheritableItem> InheritableValue for Vec<T> {
    fn inherit(&mut self, other: Self) {
        T::inherit_items(self, other);
    }
}

impl InheritableItem for String {}
impl InheritableItem for Spanned<DependsOnEntry> {}
impl InheritableItem for Glob {}
impl InheritableItem for Spanned<TaskName<'static>> {}
impl InheritableItem for EnvPattern {
    fn inherit_items(this: &mut Vec<Self>, other: Vec<Self>) {
        this.extend(other);
        this.sort();
        this.dedup();
    }
}

impl ProcessedInputs {
    /// Whether these inputs hash every git-tracked file in the package at
    /// startup: either via `$TURBO_DEFAULT$`, or because no startup or JIT
    /// globs narrow the default (`inputs` omitted or `[]`).
    fn includes_default_files(&self) -> bool {
        self.default || (self.globs.is_empty() && self.jit_globs.is_empty() && !self.jit_default)
    }
}

impl InheritableValue for ProcessedInputs {
    fn inherit(&mut self, other: Self) {
        self.default = self.includes_default_files() || other.default;
        self.globs.extend(other.globs);
        self.jit_globs.extend(other.jit_globs);
        self.jit_default = self.jit_default || other.jit_default;
        if other.dependency_outputs.is_some() {
            self.dependency_outputs = other.dependency_outputs;
        }
        self.legacy_startup = self.legacy_startup || other.legacy_startup;
        self.structured_startup = self.structured_startup || other.structured_startup;
        self.structured_jit = self.structured_jit || other.structured_jit;
        self.structured_dependency_outputs =
            self.structured_dependency_outputs || other.structured_dependency_outputs;
    }
}

impl FromIterator<TaskConfig> for TaskConfig {
    fn from_iter<T: IntoIterator<Item = TaskConfig>>(iter: T) -> Self {
        iter.into_iter()
            .fold(TaskConfig::default(), |mut def, other| {
                def.merge(other);
                def
            })
    }
}
