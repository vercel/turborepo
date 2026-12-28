//! Helpers that operate on resolved task definitions.

use turbopath::RelativeUnixPath;
use turborepo_types::TaskInputs;

/// Prepends global input globs to a task's `TaskInputs`.
///
/// When `futureFlags.globalConfiguration` is enabled, global input files
/// are treated as implicit inputs for every task instead of being folded
/// into the global hash. This lets tasks exclude specific global files
/// via negation globs (e.g. `!$TURBO_ROOT$/config.txt`).
///
/// If the task had no explicit `inputs` key (i.e. it was using the
/// default "hash everything in the package" behavior), `default` is set
/// to `true` so that package files are still included alongside the
/// global inputs.
pub(crate) fn prepend_global_inputs(
    inputs: &mut TaskInputs,
    had_explicit_inputs: bool,
    global_deps: &[String],
    path_to_repo_root: &RelativeUnixPath,
) {
    if global_deps.is_empty() {
        return;
    }

    if !had_explicit_inputs {
        inputs.default = true;
    }

    let mut global_globs: Vec<String> = global_deps
        .iter()
        .map(|dep| {
            if let Some(exclusion) = dep.strip_prefix('!') {
                format!("!{path_to_repo_root}/{exclusion}")
            } else {
                format!("{path_to_repo_root}/{dep}")
            }
        })
        .collect();
    global_globs.append(&mut inputs.globs);
    inputs.globs = global_globs;
    inputs.eager = true;
}

#[cfg(test)]
mod tests {
    use turbopath::RelativeUnixPathBuf;
    use turborepo_types::TaskInputs;

    use super::prepend_global_inputs;

    #[test]
    fn test_prepend_global_inputs_basic() {
        let path_to_root = RelativeUnixPathBuf::new("../..").expect("valid path");
        let mut inputs = TaskInputs {
            globs: vec!["src/**".to_string()],
            default: false,
            ..Default::default()
        };

        prepend_global_inputs(
            &mut inputs,
            true,
            &["config.txt".to_string()],
            &path_to_root,
        );

        assert_eq!(
            inputs.globs,
            vec!["../../config.txt", "src/**"],
            "global dep should be prepended with root-relative path"
        );
        assert!(
            !inputs.default,
            "default should remain false when task had explicit inputs"
        );
    }

    #[test]
    fn test_prepend_global_inputs_marks_jit_only_task_eager() {
        let path_to_root = RelativeUnixPathBuf::new("../..").expect("valid path");
        let mut inputs = TaskInputs {
            globs: vec![],
            default: false,
            jit_globs: vec!["src/**".to_string()],
            jit_default: false,
            eager: false,
            ..Default::default()
        };

        prepend_global_inputs(
            &mut inputs,
            true,
            &["config.txt".to_string()],
            &path_to_root,
        );

        assert_eq!(inputs.globs, vec!["../../config.txt"]);
        assert!(
            inputs.eager,
            "task is no longer jit only once global inputs are prepended, so the eager pass has \
             to run or those globs never get hashed"
        );
    }

    #[test]
    fn test_prepend_global_inputs_leaves_jit_only_task_alone_without_global_inputs() {
        let path_to_root = RelativeUnixPathBuf::new("../..").expect("valid path");
        let mut inputs = TaskInputs {
            globs: vec![],
            default: false,
            jit_globs: vec!["src/**".to_string()],
            jit_default: false,
            eager: false,
            ..Default::default()
        };

        prepend_global_inputs(&mut inputs, true, &[], &path_to_root);

        assert!(inputs.globs.is_empty());
        assert!(
            !inputs.eager,
            "a task that is still jit only should not start hashing eagerly"
        );
    }

    #[test]
    fn test_prepend_global_inputs_sets_default_when_no_explicit_inputs() {
        let path_to_root = RelativeUnixPathBuf::new("../..").expect("valid path");
        let mut inputs = TaskInputs::default();

        prepend_global_inputs(
            &mut inputs,
            false,
            &["config.txt".to_string()],
            &path_to_root,
        );

        assert_eq!(inputs.globs, vec!["../../config.txt"]);
        assert!(
            inputs.default,
            "default should be set to true so package files are still hashed"
        );
    }

    #[test]
    fn test_prepend_global_inputs_handles_negation() {
        let path_to_root = RelativeUnixPathBuf::new("..").expect("valid path");
        let mut inputs = TaskInputs {
            globs: vec!["**".to_string()],
            default: false,
            ..Default::default()
        };

        prepend_global_inputs(
            &mut inputs,
            true,
            &["config/**".to_string(), "!config/local.txt".to_string()],
            &path_to_root,
        );

        assert_eq!(
            inputs.globs,
            vec!["../config/**", "!../config/local.txt", "**"],
        );
    }

    #[test]
    fn test_prepend_global_inputs_noop_when_empty() {
        let path_to_root = RelativeUnixPathBuf::new("../..").expect("valid path");
        let mut inputs = TaskInputs {
            globs: vec!["src/**".to_string()],
            default: false,
            ..Default::default()
        };
        let original = inputs.clone();

        prepend_global_inputs(&mut inputs, true, &[], &path_to_root);

        assert_eq!(inputs.globs, original.globs);
        assert_eq!(inputs.default, original.default);
    }
}
