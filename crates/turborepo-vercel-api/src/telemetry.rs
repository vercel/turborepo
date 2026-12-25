// telemetry events

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// All possible telemetry events must be included in this enum.
///
/// These events must be added to the backend (telemetry.vercel.com)
/// before they can be tracked - invalid or unknown events will be
/// ignored.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TelemetryEvent {
    Task(TelemetryTaskEvent),
    Command(TelemetryCommandEvent),
    Repo(TelemetryRepoEvent),
    Generic(TelemetryGenericEvent),
    Package(TelemetryPackageEvent),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryCommandEvent {
    pub id: String,
    pub command: String,
    pub key: String,
    pub value: String,
    pub parent_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryRepoEvent {
    pub id: String,
    pub repo: String,
    pub key: String,
    pub value: String,
    pub parent_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryTaskEvent {
    pub id: String,
    pub package: String,
    pub task: String,
    pub key: String,
    pub value: String,
    pub parent_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryGenericEvent {
    pub id: String,
    pub key: String,
    pub value: String,
    pub parent_id: Option<String>,
}

/// An event sent by the TypeScript tools through `@turbo/telemetry`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(
    export,
    export_to = "../../../packages/turbo-telemetry/src/events/generated/telemetry-package-event.ts"
)]
pub struct TelemetryPackageEvent {
    pub id: String,
    pub key: String,
    pub value: String,
    pub package_name: String,
    pub package_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub parent_id: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_event_deserializes_typescript_payload() {
        let event: TelemetryEvent = serde_json::from_value(serde_json::json!({
            "package": {
                "id": "event-id",
                "key": "option:example",
                "value": "github_url",
                "package_name": "create-turbo",
                "package_version": "1.0.0"
            }
        }))
        .unwrap();

        let TelemetryEvent::Package(package) = event else {
            panic!("expected a package event");
        };
        assert_eq!(package.id, "event-id");
        assert_eq!(package.key, "option:example");
        assert_eq!(package.value, "github_url");
        assert_eq!(package.package_name, "create-turbo");
        assert_eq!(package.package_version, "1.0.0");
        assert_eq!(package.parent_id, None);

        let serialized = serde_json::to_value(&package).unwrap();
        assert_eq!(serialized.get("parent_id"), None);
    }
}
