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
    use serde_json::json;

    use super::*;

    #[test]
    fn package_event_deserializes_typescript_payload() {
        let event: TelemetryEvent = serde_json::from_value(json!({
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

        let serialized_without_parent =
            serde_json::to_value(TelemetryEvent::Package(package)).unwrap();
        assert_eq!(
            serialized_without_parent,
            json!({
                "package": {
                    "id": "event-id",
                    "key": "option:example",
                    "value": "github_url",
                    "package_name": "create-turbo",
                    "package_version": "1.0.0"
                }
            })
        );
        assert!(
            serialized_without_parent["package"]
                .get("parent_id")
                .is_none()
        );

        let with_parent = TelemetryEvent::Package(TelemetryPackageEvent {
            id: "child-id".to_string(),
            key: "option:example".to_string(),
            value: "github_url".to_string(),
            package_name: "create-turbo".to_string(),
            package_version: "1.0.0".to_string(),
            parent_id: Some("event-id".to_string()),
        });
        let serialized_with_parent = serde_json::to_value(&with_parent).unwrap();
        assert_eq!(
            serialized_with_parent["package"]["parent_id"],
            json!("event-id")
        );
        let decoded: TelemetryEvent = serde_json::from_value(serialized_with_parent).unwrap();
        let TelemetryEvent::Package(decoded_pkg) = decoded else {
            panic!("expected a package event");
        };
        assert_eq!(decoded_pkg.parent_id.as_deref(), Some("event-id"));
    }

    #[test]
    fn telemetry_events_wire_contract_across_all_variants() {
        let cases = [
            (
                TelemetryEvent::Task(TelemetryTaskEvent {
                    id: "t1".to_string(),
                    package: "web".to_string(),
                    task: "build".to_string(),
                    key: "framework".to_string(),
                    value: "nextjs".to_string(),
                    parent_id: None,
                }),
                json!({
                    "task": {
                        "id": "t1",
                        "package": "web",
                        "task": "build",
                        "key": "framework",
                        "value": "nextjs",
                        "parent_id": null,
                    }
                }),
                json!({
                    "task": {
                        "id": "t1",
                        "package": "web",
                        "task": "build",
                        "key": "framework",
                        "value": "nextjs",
                    }
                }),
            ),
            (
                TelemetryEvent::Command(TelemetryCommandEvent {
                    id: "c1".to_string(),
                    command: "run".to_string(),
                    key: "arg:filter".to_string(),
                    value: "web".to_string(),
                    parent_id: Some("root".to_string()),
                }),
                json!({
                    "command": {
                        "id": "c1",
                        "command": "run",
                        "key": "arg:filter",
                        "value": "web",
                        "parent_id": "root",
                    }
                }),
                json!({
                    "command": {
                        "id": "c1",
                        "command": "run",
                        "key": "arg:filter",
                        "value": "web",
                        "parent_id": "root",
                    }
                }),
            ),
            (
                TelemetryEvent::Repo(TelemetryRepoEvent {
                    id: "r1".to_string(),
                    repo: "synthetic-repo-hash".to_string(),
                    key: "package_manager".to_string(),
                    value: "pnpm".to_string(),
                    parent_id: None,
                }),
                json!({
                    "repo": {
                        "id": "r1",
                        "repo": "synthetic-repo-hash",
                        "key": "package_manager",
                        "value": "pnpm",
                        "parent_id": null,
                    }
                }),
                json!({
                    "repo": {
                        "id": "r1",
                        "repo": "synthetic-repo-hash",
                        "key": "package_manager",
                        "value": "pnpm",
                    }
                }),
            ),
            (
                TelemetryEvent::Generic(TelemetryGenericEvent {
                    id: "g1".to_string(),
                    key: "ci".to_string(),
                    value: "github_actions".to_string(),
                    parent_id: Some("c1".to_string()),
                }),
                json!({
                    "generic": {
                        "id": "g1",
                        "key": "ci",
                        "value": "github_actions",
                        "parent_id": "c1",
                    }
                }),
                json!({
                    "generic": {
                        "id": "g1",
                        "key": "ci",
                        "value": "github_actions",
                        "parent_id": "c1",
                    }
                }),
            ),
        ];

        for (event, expected_json, omitted_parent_json) in cases {
            let serialized = serde_json::to_value(&event).unwrap();
            assert_eq!(serialized, expected_json);

            let round_tripped: TelemetryEvent =
                serde_json::from_value(omitted_parent_json).unwrap();
            assert_eq!(serde_json::to_value(&round_tripped).unwrap(), expected_json);
        }

        assert!(
            serde_json::from_value::<TelemetryEvent>(json!({
                "unknown": { "id": "u1", "key": "k", "value": "v" }
            }))
            .is_err()
        );
    }
}
