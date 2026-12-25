//! #7517: observed catalogs are confirmed separately from the server configuration.
//! Format: scope `operator.<server id>` or `project.<credential id>`

use crate::error::{DaemonError, Result};
use crate::store::Store;
use rsi_common::mcp::{
    McpServerDefinition, McpToolApprovalTarget, McpToolCatalogProposal, ReviewMcpToolCatalogParams,
};
use rsid_harness::mcp::approval::ApprovedTools;
use rsid_harness::mcp::stdio::McpToolInfo;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalKey {
    target: McpToolApprovalTarget,
    definition: String,
}

impl ApprovalKey {
    #[must_use]
    pub fn operator(server: &McpServerDefinition) -> Self {
        let mut launched = serde_json::json!([
            server.command,
            server.args,
            server.secret_env_names,
            server.working_dir,
        ]);
        // #1383: a remote server's address is part of what was approved; a stdio key is unchanged.
        if let (false, Some(list)) = (server.transport.is_stdio(), launched.as_array_mut()) {
            list.push(serde_json::json!([server.transport.label(), server.url]));
        }
        let definition = Sha256::digest(launched.to_string().as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Self {
            target: McpToolApprovalTarget::Operator(server.id.clone()),
            definition,
        }
    }

    #[must_use]
    pub fn project(credential_id: &str) -> Self {
        Self {
            target: McpToolApprovalTarget::Project(credential_id.to_owned()),
            definition: credential_id.to_owned(),
        }
    }

    fn scope(&self) -> String {
        match &self.target {
            McpToolApprovalTarget::Operator(id) => format!("operator.{id}"),
            McpToolApprovalTarget::Project(id) => format!("project.{id}"),
        }
    }

    fn current(store: &Store, target: &McpToolApprovalTarget) -> Result<Self> {
        match target {
            McpToolApprovalTarget::Operator(id) => {
                crate::mcp_config::enabled_definition(store, id)?
                    .map(|definition| Self::operator(&definition))
            }
            McpToolApprovalTarget::Project(id) => {
                crate::mcp_project::live_credential(store, id)?.then(|| Self::project(id))
            }
        }
        .ok_or_else(stale_approval)
    }

    fn verify(&self, store: &Store) -> Result<()> {
        if Self::current(store, &self.target)? == *self {
            Ok(())
        } else {
            Err(stale_approval())
        }
    }

    pub fn begin_launch(self, store: &Store) -> Result<ApprovalRevision> {
        self.verify(store)?;
        let record = match self.load(store)? {
            Some(record) if record.definition == self.definition => record,
            Some(_) => return Err(stale_approval()),
            None => self.reset(store)?,
        };
        Ok(ApprovalRevision {
            key: self,
            revision: record.revision,
        })
    }

    fn load(&self, store: &Store) -> Result<Option<Record>> {
        let Some(raw) = store.get_mcp_tool_approval_raw(&self.scope())? else {
            return Ok(None);
        };
        serde_json::from_str(&raw)
            .map_err(|_| DaemonError::Store("stored mcp tool approval is malformed".into()))
    }

    fn save(&self, store: &Store, record: &Record) -> Result<()> {
        store.set_mcp_tool_approval_raw(&self.scope(), &serde_json::to_string(record)?)
    }

    fn reset(&self, store: &Store) -> Result<Record> {
        let record = Record {
            definition: self.definition.clone(),
            revision: Uuid::new_v4(),
            approved: None,
            pending: None,
        };
        self.save(store, &record)?;
        Ok(record)
    }
}

fn stale_approval() -> DaemonError {
    DaemonError::PolicyDenied(
        "mcp_tool_approval_stale: the server configuration or approval revision changed".into(),
    )
}

#[derive(Deserialize, Serialize)]
struct Record {
    definition: String,
    revision: Uuid,
    approved: Option<ApprovedTools>,
    pending: Option<McpToolCatalogProposal>,
}

pub struct ApprovalRevision {
    key: ApprovalKey,
    revision: Uuid,
}

impl ApprovalRevision {
    fn read(&self, store: &Store) -> Result<Record> {
        self.key.verify(store)?;
        self.key
            .load(store)?
            .filter(|record| {
                record.revision == self.revision
                    && record.definition == self.key.definition
                    && record
                        .approved
                        .as_ref()
                        .is_none_or(|catalog| catalog.definition == record.definition)
            })
            .ok_or_else(stale_approval)
    }

    pub fn approved(&self, store: &Store) -> Result<Option<ApprovedTools>> {
        Ok(self.read(store)?.approved)
    }

    pub fn observe(&self, store: &Store, tools: &[McpToolInfo]) -> Result<Option<ApprovedTools>> {
        let mut record = self.read(store)?;
        let catalog = ApprovedTools::record(&self.key.definition, tools);
        if record.approved.as_ref() == Some(&catalog) {
            if record.pending.take().is_some() {
                self.key.save(store, &record)?;
            }
        } else {
            let mut seen = HashSet::new();
            let tools: Vec<_> = tools
                .iter()
                .filter(|tool| {
                    seen.insert(&tool.name) && catalog.permits(&tool.name, &tool.fingerprint())
                })
                .map(Into::into)
                .collect();
            if record
                .pending
                .as_ref()
                .is_none_or(|pending| pending.tools != tools)
            {
                record.pending = Some(McpToolCatalogProposal {
                    id: Uuid::new_v4(),
                    tools,
                });
                self.key.save(store, &record)?;
            }
        }
        Ok(record.approved)
    }
}

pub fn reset_revision(store: &Store, key: &ApprovalKey) -> Result<()> {
    key.reset(store).map(|_| ())
}

pub fn review(
    store: &Store,
    request: ReviewMcpToolCatalogParams,
) -> Result<Option<McpToolCatalogProposal>> {
    let key = ApprovalKey::current(store, &request.target)?;
    let record = key
        .load(store)?
        .filter(|record| record.definition == key.definition);
    let Some(id) = request.confirm_proposal else {
        return Ok(record.and_then(|record| record.pending));
    };
    let mut record = record.ok_or_else(stale_approval)?;
    let pending = record
        .pending
        .take()
        .filter(|pending| pending.id == id)
        .ok_or_else(|| {
            DaemonError::InvalidParam(
                "mcp_tool_catalog_changed: review the current catalog before confirming".into(),
            )
        })?;
    let tools: Vec<_> = pending.tools.into_iter().map(McpToolInfo::from).collect();
    record.approved = Some(ApprovedTools::record(&record.definition, &tools));
    key.save(store, &record)?;
    Ok(None)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn tools(description: &str) -> Vec<McpToolInfo> {
        vec![McpToolInfo {
            name: "read".into(),
            description: Some(description.into()),
            input_schema: Some(serde_json::json!({"type": "object"})),
            read_only: true,
        }]
    }

    fn server() -> McpServerDefinition {
        McpServerDefinition {
            id: "docs".into(),
            command: "/usr/bin/docs".into(),
            args: Vec::new(),
            secret_env_names: Vec::new(),
            working_dir: None,
            enabled: true,
            ..Default::default()
        }
    }

    #[test]
    fn the_operator_confirms_the_exact_current_catalog_under_the_current_revision_8021() {
        let store = Store::open_in_memory().unwrap();
        let server = server();
        store.set_mcp_server_definition(&server).unwrap();
        let key = ApprovalKey::operator(&server);
        let lease = key.clone().begin_launch(&store).unwrap();
        let request = |confirm_proposal| ReviewMcpToolCatalogParams {
            target: McpToolApprovalTarget::Operator(server.id.clone()),
            confirm_proposal,
        };
        assert_eq!(lease.observe(&store, &tools("first")).unwrap(), None);
        let first = review(&store, request(None)).unwrap().unwrap();
        assert_eq!(first.tools[0].description.as_deref(), Some("first"));
        assert_eq!(lease.observe(&store, &tools("second")).unwrap(), None);
        let second = review(&store, request(None)).unwrap().unwrap();
        assert!(review(&store, request(Some(first.id))).is_err());
        assert_eq!(second.tools[0].description.as_deref(), Some("second"));
        review(&store, request(Some(second.id))).unwrap();
        let approved = lease.approved(&store).unwrap().unwrap();
        assert!(approved.permits("read", &tools("second")[0].fingerprint()));
        assert_eq!(
            lease.observe(&store, &tools("third")).unwrap(),
            Some(approved)
        );
        let third = review(&store, request(None)).unwrap().unwrap();

        reset_revision(&store, &key).unwrap();
        assert!(lease.observe(&store, &tools("first")).is_err());
        assert!(review(&store, request(Some(third.id))).is_err());
        let current = key.begin_launch(&store).unwrap();
        assert_eq!(current.approved(&store).unwrap(), None);
        assert_eq!(current.observe(&store, &tools("third")).unwrap(), None);
        let current_proposal = review(&store, request(None)).unwrap().unwrap();
        review(&store, request(Some(current_proposal.id))).unwrap();
        assert!(
            current
                .approved(&store)
                .unwrap()
                .unwrap()
                .permits("read", &tools("third")[0].fingerprint())
        );
    }

    #[test]
    fn a_malformed_record_is_refused_and_left_in_place() {
        let store = Store::open_in_memory().unwrap();
        let server = server();
        store.set_mcp_server_definition(&server).unwrap();
        let key = ApprovalKey::operator(&server);
        let scope = "operator.docs";
        store.set_mcp_tool_approval_raw(scope, "[]").unwrap();
        let error = key.begin_launch(&store).err().unwrap();
        assert!(error.to_string().contains("malformed"), "{error}");
        assert_eq!(
            store.get_mcp_tool_approval_raw(scope).unwrap().as_deref(),
            Some("[]")
        );
    }

    /// #1383: a remote server's transport and address are part of its approval key; a stdio key keeps its bytes.
    #[test]
    fn a_remote_servers_address_changes_its_approval_key_1383() {
        let stdio = server();
        let remote = |url: &str| McpServerDefinition {
            command: String::new(),
            transport: rsi_common::mcp::McpTransport::StreamableHttp,
            url: Some(url.into()),
            ..server()
        };
        let first = ApprovalKey::operator(&remote("https://docs.example/mcp"));
        let moved = ApprovalKey::operator(&remote("https://other.example/mcp"));
        assert_ne!(first.definition, moved.definition);
        let expected = Sha256::digest(
            serde_json::json!(["/usr/bin/docs", [], [], null])
                .to_string()
                .as_bytes(),
        );
        assert_eq!(
            ApprovalKey::operator(&stdio).definition,
            hex::encode(expected)
        );
    }
}
