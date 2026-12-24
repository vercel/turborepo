mod exec_config;
mod visitor;

pub use exec_config::ExecConfig;
pub use turborepo_task_executor::ManagedEnvironment;
use turborepo_types::TaskDefinition;
pub use visitor::{Error as VisitorError, Visitor};

type Engine = turborepo_engine::Engine<turborepo_engine::Built, TaskDefinition>;

#[cfg(test)]
mod test {
    use std::path::MAIN_SEPARATOR_STR;

    use pretty_assertions::assert_eq;
    use turbopath::{AnchoredSystemPath, AnchoredSystemPathBuf};
    use turborepo_types::{TaskDefinition, TaskDefinitionExt, TaskLogSpec, TaskOutputs};

    #[test]
    fn test_relative_output_globs() {
        let task_defn = TaskDefinition {
            outputs: TaskOutputs {
                inclusions: vec![".next/**/*".to_string()],
                exclusions: vec![".next/bad-file".to_string()],
            },
            ..Default::default()
        };

        let workspace_dir = AnchoredSystemPath::new(match cfg!(windows) {
            true => "apps\\foo",
            false => "apps/foo",
        })
        .unwrap();

        let relative_outputs = task_defn.repo_relative_user_outputs(workspace_dir);
        let relative_prefix = match cfg!(windows) {
            true => "apps\\foo\\",
            false => "apps/foo/",
        };
        assert_eq!(
            relative_outputs,
            TaskOutputs {
                inclusions: vec![format!("{relative_prefix}.next/**/*")],
                exclusions: vec![format!("{relative_prefix}.next/bad-file")],
            }
        );
    }

    #[test]
    fn test_escape_log_file() {
        let empty = AnchoredSystemPath::empty();
        let build_log = TaskLogSpec::new("foo", empty, "build", None);
        let build_expected =
            AnchoredSystemPathBuf::from_raw([".turbo", "turbo-build.log"].join(MAIN_SEPARATOR_STR))
                .unwrap();
        assert_eq!(build_log.archive_path(), &*build_expected);

        let build_log = TaskLogSpec::new("foo", empty, "build:prod", None);
        let build_expected = AnchoredSystemPathBuf::from_raw(
            [".turbo", "turbo-build$colon$prod.log"].join(MAIN_SEPARATOR_STR),
        )
        .unwrap();
        assert_eq!(build_log.archive_path(), &*build_expected);

        let build_log = TaskLogSpec::new("foo", empty, "build:prod:extra", None);
        let build_expected = AnchoredSystemPathBuf::from_raw(
            [".turbo", "turbo-build$colon$prod$colon$extra.log"].join(MAIN_SEPARATOR_STR),
        )
        .unwrap();
        assert_eq!(build_log.archive_path(), &*build_expected);
    }
}
