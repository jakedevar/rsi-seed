use crate::error::DaemonError;

pub const C5_AUTOFILE_PENDING_PREFIX: &str = "c5.autofile.pending.v1/";

/// Closed classification for a persisted C5 journal record.  Replay and Store
/// admission must never recover this information by inspecting serde text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum C5JournalError {
    MalformedJson,
    InvalidShape,
    UnknownField(String),
    InvalidVersion,
    UnknownVersion(u64),
    InvalidSourceSessionId,
    UnknownCause(String),
    InvalidStagedAt,
}

impl std::fmt::Display for C5JournalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MalformedJson => write!(f, "c5 autofile pending malformed json"),
            Self::InvalidShape => write!(f, "c5 autofile pending invalid shape"),
            Self::UnknownField(field) => write!(f, "c5 autofile pending unknown field: {field}"),
            Self::InvalidVersion => write!(f, "c5 autofile pending invalid version"),
            Self::UnknownVersion(version) => {
                write!(f, "c5 autofile pending unknown version: {version}")
            }
            Self::InvalidSourceSessionId => {
                write!(f, "c5 autofile pending invalid source session id")
            }
            Self::UnknownCause(cause) => write!(f, "c5 autofile pending unknown cause: {cause}"),
            Self::InvalidStagedAt => write!(f, "c5 autofile pending invalid staged_at"),
        }
    }
}

impl std::error::Error for C5JournalError {}

impl From<C5JournalError> for DaemonError {
    fn from(error: C5JournalError) -> Self {
        DaemonError::Store(error.to_string())
    }
}

pub fn c5_autofile_pending_key(session_id: uuid::Uuid) -> String {
    format!("{C5_AUTOFILE_PENDING_PREFIX}{session_id}")
}

/// A malformed value still has an authoritative source identity when the
/// journal key is valid. Replay uses this solely for error observation; it
/// never treats a malformed row as admitted work.
pub fn source_session_id_from_c5_pending_key(key: &str) -> Option<uuid::Uuid> {
    key.strip_prefix(C5_AUTOFILE_PENDING_PREFIX)
        .and_then(|source| uuid::Uuid::parse_str(source).ok())
}

/// Bounded terminal causes written to the C5 durable journal.  This is kept
/// store-private so no agent wire format can manufacture an automatic cause.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AutofileCause {
    NoMeaningfulOutput,
    NonZeroExit,
    ProcessDied,
    StoreDesync,
    RotationMonitorPanic,
    StallTimeout,
    OtherTerminalFailure,
}

impl AutofileCause {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoMeaningfulOutput => "no-meaningful-output",
            Self::NonZeroExit => "non-zero-exit",
            Self::ProcessDied => "process-died",
            Self::StoreDesync => "store-desync",
            Self::RotationMonitorPanic => "rotation-monitor-panic",
            Self::StallTimeout => "stall-timeout",
            Self::OtherTerminalFailure => "other-terminal-failure",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct C5AutofilePending {
    version: u8,
    pub source_session_id: uuid::Uuid,
    pub cause: AutofileCause,
    staged_at: String,
    terminal_model_invocation_id: Option<uuid::Uuid>,
}

impl C5AutofilePending {
    const VERSION: u8 = 2;

    pub fn new(
        source_session_id: uuid::Uuid,
        cause: AutofileCause,
        staged_at: String,
        terminal_model_invocation_id: Option<uuid::Uuid>,
    ) -> Self {
        Self {
            version: Self::VERSION,
            source_session_id,
            cause,
            staged_at,
            terminal_model_invocation_id,
        }
    }

    pub const fn version(&self) -> u8 {
        self.version
    }

    pub const fn terminal_model_invocation_id(&self) -> Option<uuid::Uuid> {
        self.terminal_model_invocation_id
    }

    pub fn parse(raw: &str) -> std::result::Result<Self, C5JournalError> {
        let value: serde_json::Value =
            serde_json::from_str(raw).map_err(|_| C5JournalError::MalformedJson)?;
        let object = value.as_object().ok_or(C5JournalError::InvalidShape)?;
        for field in object.keys() {
            if !matches!(
                field.as_str(),
                "version"
                    | "source_session_id"
                    | "cause"
                    | "staged_at"
                    | "terminal_model_invocation_id"
            ) {
                return Err(C5JournalError::UnknownField(field.clone()));
            }
        }
        let version = object
            .get("version")
            .and_then(serde_json::Value::as_u64)
            .ok_or(C5JournalError::InvalidVersion)?;
        if !matches!(version, 1 | 2) {
            return Err(C5JournalError::UnknownVersion(version));
        }
        if object.len() != if version == 1 { 4 } else { 5 }
            || (version == 1 && object.contains_key("terminal_model_invocation_id"))
            || (version == 2 && !object.contains_key("terminal_model_invocation_id"))
        {
            return Err(C5JournalError::InvalidShape);
        }
        let source_session_id = object
            .get("source_session_id")
            .and_then(serde_json::Value::as_str)
            .ok_or(C5JournalError::InvalidSourceSessionId)
            .and_then(|value| {
                uuid::Uuid::parse_str(value).map_err(|_| C5JournalError::InvalidSourceSessionId)
            })?;
        let cause = match object
            .get("cause")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| C5JournalError::UnknownCause("<non-string>".into()))?
        {
            "no-meaningful-output" => AutofileCause::NoMeaningfulOutput,
            "non-zero-exit" => AutofileCause::NonZeroExit,
            "process-died" => AutofileCause::ProcessDied,
            "store-desync" => AutofileCause::StoreDesync,
            "rotation-monitor-panic" => AutofileCause::RotationMonitorPanic,
            "stall-timeout" => AutofileCause::StallTimeout,
            "other-terminal-failure" => AutofileCause::OtherTerminalFailure,
            cause => return Err(C5JournalError::UnknownCause(cause.into())),
        };
        let staged_at = object
            .get("staged_at")
            .and_then(serde_json::Value::as_str)
            .ok_or(C5JournalError::InvalidStagedAt)?;
        let fraction = staged_at
            .split_once('.')
            .and_then(|(_, suffix)| suffix.strip_suffix('Z'));
        if !fraction.is_some_and(|fraction| {
            fraction.len() == 9 && fraction.bytes().all(|c| c.is_ascii_digit())
        }) || chrono::DateTime::parse_from_rfc3339(staged_at).is_err()
        {
            return Err(C5JournalError::InvalidStagedAt);
        }
        let terminal_model_invocation_id = if version == 1 {
            None
        } else {
            match object.get("terminal_model_invocation_id") {
                Some(serde_json::Value::Null) => None,
                Some(serde_json::Value::String(value)) => {
                    Some(uuid::Uuid::parse_str(value).map_err(|_| C5JournalError::InvalidShape)?)
                }
                _ => return Err(C5JournalError::InvalidShape),
            }
        };
        Ok(Self {
            version: version as u8,
            source_session_id,
            cause,
            staged_at: staged_at.to_string(),
            terminal_model_invocation_id,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_current_and_legacy_c5_markers() {
        let session = uuid::Uuid::from_u128(0x8801);
        let invocation = uuid::Uuid::from_u128(0x8802);
        let when = "2026-08-21T02:03:04.000000005Z";
        let current = C5AutofilePending::new(
            session,
            AutofileCause::NonZeroExit,
            when.into(),
            Some(invocation),
        );
        let encoded = serde_json::to_string(&current).unwrap();
        assert_eq!(C5AutofilePending::parse(&encoded), Ok(current));
        let legacy = format!(
            r#"{{"version":1,"source_session_id":"{session}","cause":"non-zero-exit","staged_at":"{when}"}}"#
        );
        let legacy = C5AutofilePending::parse(&legacy).unwrap();
        assert_eq!(legacy.source_session_id, session);
        assert_eq!(legacy.cause, AutofileCause::NonZeroExit);
        assert_eq!(legacy.terminal_model_invocation_id, None);
    }
}
