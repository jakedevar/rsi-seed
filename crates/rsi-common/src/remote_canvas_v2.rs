use crate::canvas::CanvasItemV1;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

fn canonical_uuid<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Uuid, D::Error> {
    let text = String::deserialize(deserializer)?;
    let id = Uuid::parse_str(&text).map_err(serde::de::Error::custom)?;
    if id.to_string() != text {
        return Err(serde::de::Error::custom(
            "expected canonical lowercase UUID",
        ));
    }
    Ok(id)
}

pub const METHOD_LIST: &str = "RemoteListCanvasV2";
pub const METHOD_GET: &str = "RemoteGetCanvasV2";
pub const METHOD_DELETE: &str = "RemoteDeleteCanvasV2";
pub const DEFAULT_LIMIT: u8 = 25;
pub const MAX_LIMIT: u8 = 50;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListCanvasRequestV2 {
    #[serde(deserialize_with = "canonical_uuid")]
    pub project_id: Uuid,
    pub limit: u8,
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetCanvasRequestV2 {
    #[serde(deserialize_with = "canonical_uuid")]
    pub project_id: Uuid,
    #[serde(deserialize_with = "canonical_uuid")]
    pub item_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeleteCanvasRequestV2 {
    #[serde(deserialize_with = "canonical_uuid")]
    pub project_id: Uuid,
    #[serde(deserialize_with = "canonical_uuid")]
    pub item_id: Uuid,
    #[serde(deserialize_with = "canonical_uuid")]
    pub idempotency_key: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListCanvasResponseV2 {
    pub items: Vec<CanvasItemV1>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanvasDetailV2 {
    #[serde(flatten)]
    pub item: CanvasItemV1,
    pub content_base64: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CanvasCardV2 {
    pub item_id: Uuid,
    pub deleted: bool,
    pub item: Option<CanvasItemV1>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn requests_require_canonical_uuid_strings() {
        let id = Uuid::parse_str("abcdefab-cdef-4abc-8def-abcdefabcdef").unwrap();
        let valid = json!({"project_id": id, "item_id": id, "idempotency_key": id});
        assert!(serde_json::from_value::<DeleteCanvasRequestV2>(valid.clone()).is_ok());
        for field in ["project_id", "item_id", "idempotency_key"] {
            let mut invalid = valid.clone();
            invalid[field] = json!(id.to_string().to_uppercase());
            assert!(serde_json::from_value::<DeleteCanvasRequestV2>(invalid).is_err());
        }
        assert!(
            serde_json::from_value::<ListCanvasRequestV2>(
                json!({"project_id": id.simple().to_string(), "limit": 1, "cursor": null})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<GetCanvasRequestV2>(
                json!({"project_id": id, "item_id": id.simple().to_string()})
            )
            .is_err()
        );
    }
}
