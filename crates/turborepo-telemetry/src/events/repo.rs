use serde::{Deserialize, Serialize};
use turborepo_vercel_api::telemetry::{TelemetryEvent, TelemetryRepoEvent};
use uuid::Uuid;

use super::{Event, EventBuilder, EventType, Identifiable};
use crate::{Telemetry, config::TelemetryConfig};

pub enum RepoType {
    SinglePackage,
    Monorepo,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoEventBuilder {
    id: String,
    repo: String,
    parent_id: Option<String>,
    is_ci: bool,
    #[serde(skip)]
    telemetry: Telemetry,
}

impl Identifiable for RepoEventBuilder {
    fn get_id(&self) -> &String {
        &self.id
    }
}

impl EventBuilder for RepoEventBuilder {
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

        let val = match event.is_sensitive {
            EventType::Sensitive => TelemetryConfig::one_way_hash(&event.value),
            EventType::NonSensitive => event.value.to_string(),
        };

        self.telemetry
            .send(TelemetryEvent::Repo(TelemetryRepoEvent {
                id: self.id.clone(),
                repo: self.repo.clone(),
                key: event.key,
                value: val,
                parent_id: self.parent_id.clone(),
            }));
    }

    fn child(&self) -> Self {
        Self::new(&self.repo, self.telemetry.clone()).with_parent(self)
    }
}

// events
impl RepoEventBuilder {
    pub fn new(repo_identifier: &str, telemetry: Telemetry) -> Self {
        if telemetry.is_disabled() {
            return Self {
                id: String::new(),
                repo: String::new(),
                parent_id: None,
                is_ci: false,
                telemetry,
            };
        }

        Self {
            id: Uuid::new_v4().to_string(),
            repo: TelemetryConfig::one_way_hash(repo_identifier),
            parent_id: None,
            is_ci: turborepo_ci::is_ci(),
            telemetry,
        }
    }

    pub fn telemetry(&self) -> Telemetry {
        self.telemetry.clone()
    }

    pub fn track_package_manager(&self, name: String) -> &Self {
        if self.telemetry.is_disabled() {
            return self;
        }
        self.track(Event {
            key: "package_manager".to_string(),
            value: name.to_string(),
            is_sensitive: EventType::NonSensitive,
            send_in_ci: true,
        });
        self
    }

    pub fn track_type(&self, repo_type: RepoType) -> &Self {
        if self.telemetry.is_disabled() {
            return self;
        }
        self.track(Event {
            key: "repo_type".to_string(),
            value: match repo_type {
                RepoType::SinglePackage => "single_package".to_string(),
                RepoType::Monorepo => "monorepo".to_string(),
            },
            is_sensitive: EventType::NonSensitive,
            send_in_ci: false,
        });
        self
    }

    pub fn track_size(&self, size: usize) -> &Self {
        if self.telemetry.is_disabled() {
            return self;
        }
        self.track(Event {
            key: "workspace_count".to_string(),
            value: size.to_string(),
            is_sensitive: EventType::NonSensitive,
            send_in_ci: false,
        });
        self
    }
}
