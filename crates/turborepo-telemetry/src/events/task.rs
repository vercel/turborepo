use serde::{Deserialize, Serialize};
use turborepo_vercel_api::telemetry::{TelemetryEvent, TelemetryTaskEvent};
use uuid::Uuid;

use super::{Event, EventBuilder, EventType, Identifiable, TrackedErrors};
use crate::{Telemetry, config::TelemetryConfig};

// task names that will be passed through to the API without obfuscation
const ALLOWLIST: [&str; 8] = [
    "build",
    "test",
    "lint",
    "typecheck",
    "checktypes",
    "check-types",
    "type-check",
    "check",
];

pub enum FileHashMethod {
    Git,
    Manual,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackageTaskEventBuilder {
    id: String,
    package: String,
    task: String,
    parent_id: Option<String>,
    is_ci: bool,
    #[serde(skip)]
    telemetry: Telemetry,
}

impl Identifiable for PackageTaskEventBuilder {
    fn get_id(&self) -> &String {
        &self.id
    }
}

impl EventBuilder for PackageTaskEventBuilder {
    fn with_parent<U: Identifiable>(mut self, parent_event: &U) -> Self {
        if self.telemetry.is_disabled() {
            return self;
        }
        self.parent_id = Some(parent_event.get_id().clone());
        self
    }

    fn track(&self, event: Event) {
        if self.telemetry.is_disabled() {
            return;
        }

        if self.is_ci && !event.send_in_ci {
            return;
        }

        let val = match event.is_sensitive {
            EventType::Sensitive => TelemetryConfig::one_way_hash(&event.value),
            EventType::NonSensitive => event.value.to_string(),
        };

        self.telemetry
            .send(TelemetryEvent::Task(TelemetryTaskEvent {
                id: self.id.clone(),
                package: self.package.clone(),
                task: self.task.clone(),
                parent_id: self.parent_id.clone(),
                key: event.key,
                value: val,
            }));
    }

    fn child(&self) -> Self {
        if self.telemetry.is_disabled() {
            return Self::new("", "", self.telemetry.clone());
        }

        // `package` and `task` are already obfuscated where required by
        // `new`; reuse them instead of re-deriving (re-hashing them would
        // also mislabel the child with double-hashed values).
        Self {
            id: Uuid::new_v4().to_string(),
            package: self.package.clone(),
            task: self.task.clone(),
            parent_id: Some(self.id.clone()),
            is_ci: self.is_ci,
            telemetry: self.telemetry.clone(),
        }
    }
}

impl PackageTaskEventBuilder {
    pub fn new(package: &str, task: &str, telemetry: Telemetry) -> Self {
        if telemetry.is_disabled() {
            return Self {
                id: String::new(),
                package: String::new(),
                task: String::new(),
                parent_id: None,
                is_ci: false,
                telemetry,
            };
        }

        let package = TelemetryConfig::one_way_hash(package);

        // don't obfuscate the task if it's in the allowlist
        let task = if ALLOWLIST.contains(&task) {
            task.to_string()
        } else {
            TelemetryConfig::one_way_hash(task)
        };

        Self {
            id: Uuid::new_v4().to_string(),
            parent_id: None,
            package,
            task,
            is_ci: turborepo_ci::is_ci(),
            telemetry,
        }
    }

    pub fn telemetry(&self) -> Telemetry {
        self.telemetry.clone()
    }

    // event methods
    pub fn track_framework(&self, framework: String) -> &Self {
        if self.telemetry.is_disabled() {
            return self;
        }
        self.track(Event {
            key: "framework".to_string(),
            value: framework,
            is_sensitive: EventType::NonSensitive,
            send_in_ci: false,
        });
        self
    }

    pub fn track_env_mode(&self, mode: &str) -> &Self {
        if self.telemetry.is_disabled() {
            return self;
        }
        self.track(Event {
            key: "env_mode".to_string(),
            value: mode.to_string(),
            is_sensitive: EventType::NonSensitive,
            send_in_ci: true,
        });
        self
    }

    pub fn track_file_hash_method(&self, method: FileHashMethod) -> &Self {
        if self.telemetry.is_disabled() {
            return self;
        }
        self.track(Event {
            key: "file_hash_method".to_string(),
            value: match method {
                FileHashMethod::Git => "git".to_string(),
                FileHashMethod::Manual => "manual".to_string(),
            },
            is_sensitive: EventType::NonSensitive,
            send_in_ci: false,
        });
        self
    }

    // errors
    pub fn track_error(&self, error: TrackedErrors) -> &Self {
        if self.telemetry.is_disabled() {
            return self;
        }
        self.track(Event {
            key: "error".to_string(),
            value: error.to_string(),
            is_sensitive: EventType::NonSensitive,
            send_in_ci: true,
        });
        self
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc;

    use super::*;
    use crate::Telemetry;

    fn task_identities(package: &str, task: &str) -> (String, String) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let builder = PackageTaskEventBuilder::new(package, task, Telemetry::Enabled(tx));
        builder.track_env_mode("strict");
        let TelemetryEvent::Task(event) = rx.try_recv().expect("expected a task event") else {
            panic!("expected a task event");
        };
        (event.package, event.task)
    }

    #[test]
    fn hashes_private_identities_in_debug_builds() {
        let (package, task) = task_identities("private-package", "private-task");
        assert_ne!(package, "private-package");
        assert_ne!(task, "private-task");
        assert!(!package.is_empty());
        assert!(!task.is_empty());
    }

    #[test]
    fn keeps_allowlisted_task_names() {
        let (package, task) = task_identities("private-package", "build");
        assert_ne!(package, "private-package");
        assert_eq!(task, "build");
    }
}
