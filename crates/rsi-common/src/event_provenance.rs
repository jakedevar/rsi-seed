use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

pub fn parse_canonical_uuid(value: &str) -> Result<Uuid, String> {
    let parsed = Uuid::parse_str(value).map_err(|error| error.to_string())?;
    if value.len() != 36 || parsed.to_string() != value {
        return Err("UUID must use lowercase hyphenated canonical text".into());
    }
    Ok(parsed)
}

pub(crate) mod canonical_uuid_serde {
    use super::*;

    pub fn serialize<S: Serializer>(value: &Uuid, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&value.to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Uuid, D::Error> {
        let value = String::deserialize(deserializer)?;
        parse_canonical_uuid(&value).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConversationEventProducerKindV1 {
    ProviderAssistantOutput,
    DaemonProviderDiagnostic,
    ProviderOther,
}

impl ConversationEventProducerKindV1 {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ProviderAssistantOutput => "provider_assistant_output",
            Self::DaemonProviderDiagnostic => "daemon_provider_diagnostic",
            Self::ProviderOther => "provider_other",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConversationEventProvenanceV1 {
    pub producer_kind: ConversationEventProducerKindV1,
    #[serde(with = "canonical_uuid_serde")]
    pub model_invocation_id: Uuid,
    pub provider_event_type: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn provider_event_provenance_keeps_its_wire_format() {
        let invocation = Uuid::new_v4();
        let raw = json!({
            "producer_kind": "provider_assistant_output",
            "model_invocation_id": invocation.to_string(),
            "provider_event_type": "assistant"
        });
        let provenance: ConversationEventProvenanceV1 =
            serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(
            provenance.producer_kind,
            ConversationEventProducerKindV1::ProviderAssistantOutput
        );
        assert_eq!(provenance.model_invocation_id, invocation);
        assert_eq!(serde_json::to_value(provenance).unwrap(), raw);
    }
}
