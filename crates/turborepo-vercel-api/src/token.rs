use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseTokenMetadata {
    pub scopes: Vec<Scope>,
    #[serde(rename = "activeAt")]
    pub active_at: u128,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Scope {
    #[serde(rename = "type")]
    pub scope_type: String,
    #[serde(rename = "expiresAt")]
    pub expires_at: Option<u128>,
    #[serde(rename = "teamId")]
    pub team_id: Option<String>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn response_token_metadata_wire_contract() {
        let without_client = ResponseTokenMetadata {
            scopes: vec![
                Scope {
                    scope_type: "user".to_string(),
                    expires_at: None,
                    team_id: None,
                },
                Scope {
                    scope_type: "team".to_string(),
                    expires_at: Some(1_700_000_000_000u128),
                    team_id: Some("team_123".to_string()),
                },
            ],
            active_at: 1_690_000_000_000u128,
            client_id: None,
        };

        let serialized = serde_json::to_value(&without_client).unwrap();
        assert_eq!(
            serialized,
            json!({
                "scopes": [
                    { "type": "user", "expiresAt": null, "teamId": null },
                    { "type": "team", "expiresAt": 1_700_000_000_000u128, "teamId": "team_123" }
                ],
                "activeAt": 1_690_000_000_000u128,
            })
        );
        assert!(serialized.get("client_id").is_none());

        let decoded_omitted: ResponseTokenMetadata = serde_json::from_value(json!({
            "scopes": [
                { "type": "user" },
                { "type": "team", "expiresAt": 1_700_000_000_000u128, "teamId": "team_123" }
            ],
            "activeAt": 1_690_000_000_000u128,
        }))
        .unwrap();
        assert_eq!(decoded_omitted.active_at, 1_690_000_000_000u128);
        assert_eq!(decoded_omitted.client_id, None);
        assert_eq!(decoded_omitted.scopes.len(), 2);
        assert_eq!(decoded_omitted.scopes[0].scope_type, "user");
        assert_eq!(decoded_omitted.scopes[0].expires_at, None);
        assert_eq!(decoded_omitted.scopes[0].team_id, None);
        assert_eq!(
            decoded_omitted.scopes[1].expires_at,
            Some(1_700_000_000_000u128)
        );
        assert_eq!(
            decoded_omitted.scopes[1].team_id.as_deref(),
            Some("team_123")
        );

        let with_client = ResponseTokenMetadata {
            scopes: vec![],
            active_at: 1_700_000_000_000u128,
            client_id: Some("cl_synthetic".to_string()),
        };
        let serialized_with_client = serde_json::to_value(&with_client).unwrap();
        assert_eq!(
            serialized_with_client,
            json!({
                "scopes": [],
                "activeAt": 1_700_000_000_000u128,
                "client_id": "cl_synthetic",
            })
        );
        let decoded_with_client: ResponseTokenMetadata =
            serde_json::from_value(serialized_with_client).unwrap();
        assert_eq!(
            decoded_with_client.client_id.as_deref(),
            Some("cl_synthetic")
        );
    }
}
