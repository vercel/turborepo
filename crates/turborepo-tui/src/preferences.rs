use serde::{Deserialize, Serialize};
use tracing::debug;
use turbopath::{AbsoluteSystemPathBuf, MAX_CONFIG_FILE_BYTES, write_regular_file_replacing_under};

const TUI_PREFERENCES_PATH_COMPONENTS: &[&str] = &[".turbo", "preferences", "tui.json"];

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(turbopath::IoError),
    #[error(transparent)]
    Serde(#[from] serde_json::Error),
}

pub(crate) struct PreferenceLoader {
    repo_root: AbsoluteSystemPathBuf,
    config: Preferences,
}

impl PreferenceLoader {
    pub(crate) fn new(repo_root: &AbsoluteSystemPathBuf) -> Self {
        let file_path = repo_root.join_components(TUI_PREFERENCES_PATH_COMPONENTS);
        let contents = file_path
            .read_existing_to_string_bounded(MAX_CONFIG_FILE_BYTES)
            .map_err(|e| debug!("error reading preferences: {e}"))
            .ok()
            .flatten();
        let config = contents
            .map(|string| serde_json::from_str(&string))
            .transpose()
            .map_err(|e| debug!("error parsing preferences: {e}"))
            .ok()
            .flatten()
            .unwrap_or_default();

        Self {
            repo_root: repo_root.clone(),
            config,
        }
    }

    pub(crate) fn is_task_list_visible(&self) -> bool {
        self.config.is_task_list_visible.unwrap_or(true)
    }

    pub(crate) fn set_is_task_list_visible(&mut self, value: Option<bool>) {
        self.config.is_task_list_visible = value;
    }

    pub(crate) fn active_task(&self) -> Option<&str> {
        let active_task = self.config.active_task.as_deref()?;
        Some(active_task)
    }

    pub(crate) fn set_active_task(&mut self, value: Option<String>) {
        self.config.active_task = value;
    }

    pub(crate) fn flush_to_disk(&self) -> Result<(), Error> {
        write_regular_file_replacing_under(
            self.repo_root.as_std_path(),
            TUI_PREFERENCES_PATH_COMPONENTS,
            serde_json::to_string_pretty(&self.config)?,
        )
        .map_err(|source| {
            crate::preferences::Error::Io(turbopath::IoError::new("flush_to_disk", source))
        })?;

        Ok(())
    }
}

#[derive(Serialize, Deserialize, Debug)]
pub(crate) struct Preferences {
    pub is_task_list_visible: Option<bool>,
    pub active_task: Option<String>,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            active_task: None,
            is_task_list_visible: Some(true),
        }
    }
}

#[cfg(test)]
mod test {
    use tempfile::tempdir;

    use super::*;

    fn create_loader(repo_root: AbsoluteSystemPathBuf) -> PreferenceLoader {
        PreferenceLoader::new(&repo_root)
    }

    #[test]
    fn default_preferences() {
        let preferences = Preferences::default();
        assert_eq!(preferences.active_task, None);
        assert_eq!(preferences.is_task_list_visible, Some(true));
    }

    #[test]
    fn task_list_visible_when_no_preferences() {
        let repo_root_tmp = tempdir().expect("Failed to create tempdir");
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");
        let loader = create_loader(repo_root);

        let visibility = PreferenceLoader::is_task_list_visible(&loader);
        assert!(visibility);
    }

    #[test]
    fn task_is_none_when_no_preferences() {
        let repo_root_tmp = tempdir().expect("Failed to create tempdir");
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let loader = create_loader(repo_root);

        let task = PreferenceLoader::active_task(&loader);
        assert_eq!(task, None);
    }

    #[test]
    fn sets_active_task() {
        let repo_root_tmp = tempdir().expect("Failed to create tempdir");
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let preference_path = repo_root.join_components(TUI_PREFERENCES_PATH_COMPONENTS);

        preference_path
            .ensure_dir()
            .expect("Failed to create directory");

        let preferences = Preferences {
            active_task: Some("web#dev".to_owned()),
            is_task_list_visible: Some(false),
        };

        preference_path
            .create_with_contents(
                serde_json::to_string_pretty(&preferences)
                    .expect("Failed to serialize preferences"),
            )
            .expect("Failed to create file");

        let task = PreferenceLoader::new(&repo_root);
        assert_eq!(task.active_task(), Some("web#dev"));
    }

    #[test]
    fn sets_task_list_visibility() {
        let repo_root_tmp = tempdir().expect("Failed to create tempdir");
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");

        let preference_path = repo_root.join_components(TUI_PREFERENCES_PATH_COMPONENTS);

        preference_path
            .ensure_dir()
            .expect("Failed to create directory");

        let preferences = Preferences {
            active_task: Some("web#dev".to_owned()),
            is_task_list_visible: Some(false),
        };

        preference_path
            .create_with_contents(
                serde_json::to_string_pretty(&preferences)
                    .expect("Failed to serialize preferences"),
            )
            .expect("Failed to create file");

        let task = PreferenceLoader::new(&repo_root);
        assert!(!task.is_task_list_visible());
    }

    #[test]
    fn test_bad_preferences_file_does_not_fail() {
        let repo_root_tmp = tempdir().expect("Failed to create tempdir");
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");
        let preference_path = repo_root.join_components(TUI_PREFERENCES_PATH_COMPONENTS);
        preference_path.ensure_dir().unwrap();
        preference_path
            .create_with_contents("this isn't json!")
            .unwrap();

        let loader = create_loader(repo_root);
        assert!(loader.active_task().is_none());
    }

    #[test]
    fn flush_creates_preferences_directory_and_persists() {
        let repo_root_tmp = tempdir().expect("Failed to create tempdir");
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");
        let mut loader = create_loader(repo_root.clone());
        loader.set_active_task(Some("web#dev".to_owned()));
        loader.set_is_task_list_visible(Some(false));

        loader.flush_to_disk().expect("Failed to flush preferences");

        let reloaded = create_loader(repo_root);
        assert_eq!(reloaded.active_task(), Some("web#dev"));
        assert!(!reloaded.is_task_list_visible());
    }

    #[cfg(unix)]
    #[test]
    fn flush_replaces_symlinked_preferences_file_without_touching_target() {
        let repo_root_tmp = tempdir().expect("Failed to create tempdir");
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");
        let preference_path = repo_root.join_components(TUI_PREFERENCES_PATH_COMPONENTS);
        preference_path.ensure_dir().unwrap();
        let host_file = repo_root_tmp.path().join("host.txt");
        std::fs::write(&host_file, "do not overwrite").unwrap();
        std::os::unix::fs::symlink(&host_file, preference_path.as_std_path()).unwrap();

        let mut loader = create_loader(repo_root.clone());
        loader.set_active_task(Some("web#dev".to_owned()));
        loader.flush_to_disk().expect("Failed to flush preferences");

        assert_eq!(
            std::fs::read_to_string(&host_file).unwrap(),
            "do not overwrite"
        );
        let metadata = std::fs::symlink_metadata(preference_path.as_std_path()).unwrap();
        assert!(!metadata.file_type().is_symlink());
        let reloaded = create_loader(repo_root);
        assert_eq!(reloaded.active_task(), Some("web#dev"));
    }

    #[cfg(unix)]
    #[test]
    fn flush_refuses_symlinked_preferences_directory_without_touching_target() {
        let repo_root_tmp = tempdir().expect("Failed to create tempdir");
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");
        let outside_dir = repo_root_tmp.path().join("outside");
        std::fs::create_dir(&outside_dir).unwrap();
        let host_file = outside_dir.join("tui.json");
        std::fs::write(&host_file, "do not overwrite").unwrap();
        let turbo_dir = repo_root.join_component(".turbo");
        std::fs::create_dir(turbo_dir.as_std_path()).unwrap();
        std::os::unix::fs::symlink(
            &outside_dir,
            turbo_dir.join_component("preferences").as_std_path(),
        )
        .unwrap();

        let mut loader = create_loader(repo_root);
        loader.set_active_task(Some("web#dev".to_owned()));
        assert!(loader.flush_to_disk().is_err());

        assert_eq!(
            std::fs::read_to_string(&host_file).unwrap(),
            "do not overwrite"
        );
    }

    #[cfg(unix)]
    #[test]
    fn flush_refuses_symlinked_turbo_directory_without_touching_target() {
        let repo_root_tmp = tempdir().expect("Failed to create tempdir");
        let repo_root = AbsoluteSystemPathBuf::try_from(repo_root_tmp.path())
            .expect("Failed to create AbsoluteSystemPathBuf");
        let outside_dir = repo_root_tmp.path().join("outside");
        std::fs::create_dir(&outside_dir).unwrap();
        let host_file = outside_dir.join("tui.json");
        std::fs::write(&host_file, "do not overwrite").unwrap();
        std::os::unix::fs::symlink(
            &outside_dir,
            repo_root.join_component(".turbo").as_std_path(),
        )
        .unwrap();

        let mut loader = create_loader(repo_root);
        loader.set_active_task(Some("web#dev".to_owned()));
        assert!(loader.flush_to_disk().is_err());

        assert_eq!(
            std::fs::read_to_string(&host_file).unwrap(),
            "do not overwrite"
        );
    }
}
