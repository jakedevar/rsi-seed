//! The fixed front of each model request and why it changed (#7504).
//!
//! The loop observes every request just before it is sent and records the
//! result on the call's ledger row ([`crate::ports::Admission::record_telemetry`]).
//! The front is the system prompt, the ordered tool definitions, the tool choice
//! and the effort: what decides whether a provider's prompt cache still matches.

use crate::control_scope::ControlToolScope;
use crate::types::{ChatRequest, HarnessToolSpec, MessageRole};
use rsi_common::model_request_front::{FrontChange, ModelRequestFront, PreviousFront};
use sha2::{Digest, Sha256};

/// The loop's own reason for a step whose request differs from a normal one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrontCause {
    Normal,
    WrapUp,
    FinalAnswerRetry,
    LengthRetry,
    HostedFallback,
    /// #7487: the first request after a context reset; it names `reset` even
    /// though the front is unchanged, since the cached conversation restarts.
    Reset,
}

impl FrontCause {
    /// The loop's step flags, in the order the loop applies them.
    #[must_use]
    pub fn of_step(
        final_answer_retry: bool,
        wrap_up: bool,
        length_retry: bool,
        hosted_fallback: bool,
    ) -> Self {
        if final_answer_retry {
            Self::FinalAnswerRetry
        } else if wrap_up {
            Self::WrapUp
        } else if length_retry {
            Self::LengthRetry
        } else if hosted_fallback {
            Self::HostedFallback
        } else {
            Self::Normal
        }
    }
}

/// What the previous request of the run looked like.
#[derive(Debug, Clone)]
struct Seen {
    fingerprint: String,
    system: [u8; 32],
    tools: Vec<[u8; 32]>,
    effort: Option<String>,
}

/// Remembers the run's previous front so each request names its change.
#[derive(Debug, Default)]
pub struct FrontTracker {
    last: Option<Seen>,
    /// #7529: the session's previous turn, for the run's first request.
    previous: Option<PreviousFront>,
}

impl FrontTracker {
    /// A tracker whose first request compares against `previous`, the
    /// session's last ordinary front, so a change between turns is named.
    #[must_use]
    pub fn resuming(previous: Option<PreviousFront>) -> Self {
        Self {
            last: None,
            previous,
        }
    }

    /// The front of `request`, compared with the previous one this tracker saw.
    pub fn observe(&mut self, request: &ChatRequest, cause: FrontCause) -> ModelRequestFront {
        let system = digest(&[request
            .messages
            .first()
            .filter(|message| message.role == MessageRole::System)
            .map_or("", |message| message.content.as_str())
            .as_bytes()]);
        let tools: Vec<[u8; 32]> = request.tools.iter().map(tool_digest).collect();
        let mut front = Sha256::new();
        front.update(b"rsi-request-front/v1\0");
        front.update(system);
        for tool in &tools {
            front.update(tool);
        }
        front.update([u8::from(request.tool_choice_none)]);
        let effort = request.reasoning_effort.clone();
        front.update(effort.as_deref().unwrap_or("").as_bytes());
        let fingerprint = format!("sha256:{}", hex::encode(front.finalize()));
        let names: Vec<String> = request.tools.iter().map(|t| t.name.clone()).collect();
        let spec_bytes: u64 = request.tools.iter().map(tool_bytes).sum();

        let change = match &self.last {
            Some(_) if cause == FrontCause::Reset => Some(FrontChange::Reset),
            None => match self.previous.take() {
                None => Some(FrontChange::Initial),
                Some(previous) => between_turns(&previous, &fingerprint, &names, spec_bytes, cause),
            },
            Some(last) if last.fingerprint == fingerprint => None,
            Some(last) => Some(match cause {
                FrontCause::Normal if last.tools != tools => {
                    if tools.len() > last.tools.len() && tools.starts_with(&last.tools) {
                        FrontChange::ToolReveal
                    } else {
                        FrontChange::ToolsChanged
                    }
                }
                FrontCause::Normal if last.system != system => FrontChange::SystemPrompt,
                FrontCause::Normal if last.effort != effort => FrontChange::Effort,
                FrontCause::Normal => FrontChange::ToolsChanged,
                deliberate => step_change(deliberate).unwrap_or(FrontChange::ToolsChanged),
            }),
        };
        let recorded = ModelRequestFront {
            tool_count: u32::try_from(request.tools.len()).unwrap_or(u32::MAX),
            tool_spec_bytes: spec_bytes,
            fingerprint: fingerprint.clone(),
            change,
            tool_names: change.map(|_| names),
        };
        self.last = Some(Seen {
            fingerprint,
            system,
            tools,
            effort,
        });
        recorded
    }
}

/// The change a step's own cause names; `Normal` names none.
fn step_change(cause: FrontCause) -> Option<FrontChange> {
    match cause {
        FrontCause::Normal => None,
        FrontCause::WrapUp => Some(FrontChange::WrapUp),
        FrontCause::FinalAnswerRetry => Some(FrontChange::FinalAnswerRetry),
        FrontCause::LengthRetry => Some(FrontChange::LengthRetry),
        FrontCause::HostedFallback => Some(FrontChange::HostedFallback),
        FrontCause::Reset => Some(FrontChange::Reset),
    }
}

/// #7529: the run's first request against the session's previous turn. The
/// ledger keeps the names and definition size, not the component digests: a
/// change confined to role-scoped control tools is `role`, appended tools are a
/// reveal, any other tool edit is `tools_changed`, and with the same tools the
/// system prompt, tool choice or effort changed (`system_prompt`).
fn between_turns(
    previous: &PreviousFront,
    fingerprint: &str,
    names: &[String],
    spec_bytes: u64,
    cause: FrontCause,
) -> Option<FrontChange> {
    if previous.fingerprint == fingerprint {
        return None;
    }
    if let Some(change) = step_change(cause) {
        return Some(change);
    }
    let unscoped = |list: &[String]| -> Vec<String> {
        list.iter()
            .filter(|name| !ControlToolScope::is_scopable(name))
            .cloned()
            .collect()
    };
    let before = &previous.tool_names;
    Some(if before.as_slice() == names {
        if previous
            .tool_spec_bytes
            .is_some_and(|bytes| bytes != spec_bytes)
        {
            FrontChange::ToolsChanged
        } else {
            FrontChange::SystemPrompt
        }
    } else if unscoped(before) == unscoped(names) {
        FrontChange::Role
    } else if names.len() > before.len() && names.starts_with(before) {
        FrontChange::ToolReveal
    } else {
        FrontChange::ToolsChanged
    })
}

/// Bytes of one tool definition as sent, without the wire format's wrapper.
fn tool_bytes(spec: &HarnessToolSpec) -> u64 {
    let freeform = spec.freeform.as_ref().map_or(0, |format| {
        format.r#type.len() + format.syntax.len() + format.definition.len()
    });
    (spec.name.len() + spec.description.len() + spec.parameters_json.len() + freeform) as u64
}

fn tool_digest(spec: &HarnessToolSpec) -> [u8; 32] {
    let kind = serde_json::to_string(&spec.kind).unwrap_or_default();
    let freeform = spec
        .freeform
        .as_ref()
        .map(|format| {
            format!(
                "{}\0{}\0{}",
                format.r#type, format.syntax, format.definition
            )
        })
        .unwrap_or_default();
    digest(&[
        spec.name.as_bytes(),
        spec.description.as_bytes(),
        spec.parameters_json.as_bytes(),
        kind.as_bytes(),
        freeform.as_bytes(),
    ])
}

/// A length-prefixed digest, so moving bytes between parts changes it.
fn digest(parts: &[&[u8]]) -> [u8; 32] {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part);
    }
    hash.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ChatMessage, HarnessToolSpecKind};

    fn tool(name: &str) -> HarnessToolSpec {
        HarnessToolSpec {
            name: name.to_string(),
            description: format!("{name} does one thing"),
            parameters_json: r#"{"type":"object","properties":{}}"#.to_string(),
            freeform: None,
            kind: HarnessToolSpecKind::Function,
        }
    }

    fn request(tools: &[&str], effort: Option<&str>) -> ChatRequest {
        ChatRequest {
            messages: vec![ChatMessage::system("be brief"), ChatMessage::user("go")],
            model: "m".to_string(),
            temperature: None,
            max_tokens: Some(100),
            tools: tools.iter().map(|name| tool(name)).collect(),
            stream: true,
            reasoning_effort: effort.map(str::to_string),
            context_editing: false,
            tool_choice_none: false,
            reasoning_max_tokens: None,
            provider_order: None,
            cache: Default::default(),
        }
    }

    #[test]
    fn the_first_request_is_initial_and_names_its_tools_with_their_size() {
        let mut tracker = FrontTracker::default();
        let front = tracker.observe(&request(&["shell", "grep"], None), FrontCause::Normal);
        assert_eq!(front.change, Some(FrontChange::Initial));
        assert_eq!(front.tool_count, 2);
        let expected: usize = ["shell", "grep"]
            .iter()
            .map(|name| {
                let spec = tool(name);
                spec.name.len() + spec.description.len() + spec.parameters_json.len()
            })
            .sum();
        assert_eq!(front.tool_spec_bytes, expected as u64);
        assert_eq!(
            front.tool_names,
            Some(vec!["shell".to_string(), "grep".to_string()])
        );
        assert!(front.fingerprint.starts_with("sha256:"));
    }

    #[test]
    fn an_unchanged_front_records_no_change_even_when_the_conversation_grows() {
        let mut tracker = FrontTracker::default();
        let first = tracker.observe(&request(&["shell"], None), FrontCause::Normal);
        let mut later = request(&["shell"], None);
        later.messages.push(ChatMessage::user("more"));
        let second = tracker.observe(&later, FrontCause::Normal);
        assert_eq!(second.fingerprint, first.fingerprint);
        assert_eq!(second.change, None);
        assert_eq!(second.tool_names, None);
        assert_eq!(second.tool_count, 1);
    }

    #[test]
    fn an_appended_tool_is_a_reveal_and_any_other_tool_edit_is_a_change() {
        let mut tracker = FrontTracker::default();
        tracker.observe(&request(&["shell"], None), FrontCause::Normal);
        let revealed = tracker.observe(&request(&["shell", "mcp_x"], None), FrontCause::Normal);
        assert_eq!(revealed.change, Some(FrontChange::ToolReveal));
        assert_eq!(
            revealed.tool_names,
            Some(vec!["shell".to_string(), "mcp_x".to_string()])
        );
        let reordered = tracker.observe(&request(&["mcp_x", "shell"], None), FrontCause::Normal);
        assert_eq!(reordered.change, Some(FrontChange::ToolsChanged));
    }

    #[test]
    fn the_loop_cause_names_a_deliberate_change() {
        let mut tracker = FrontTracker::default();
        tracker.observe(
            &request(&["shell", "update_issue"], Some("high")),
            FrontCause::Normal,
        );
        let mut wrap_up = request(&["update_issue"], Some("high"));
        wrap_up.tool_choice_none = false;
        let narrowed = tracker.observe(&wrap_up, FrontCause::WrapUp);
        assert_eq!(narrowed.change, Some(FrontChange::WrapUp));
        assert_eq!(narrowed.tool_count, 1);
        let final_retry = tracker.observe(&request(&[], Some("low")), FrontCause::FinalAnswerRetry);
        assert_eq!(final_retry.change, Some(FrontChange::FinalAnswerRetry));
    }

    #[test]
    fn a_system_prompt_or_effort_edit_is_named() {
        let mut tracker = FrontTracker::default();
        tracker.observe(&request(&["shell"], Some("high")), FrontCause::Normal);
        let mut edited = request(&["shell"], Some("high"));
        edited.messages[0] = ChatMessage::system("be thorough");
        assert_eq!(
            tracker.observe(&edited, FrontCause::Normal).change,
            Some(FrontChange::SystemPrompt)
        );
        let mut lowered = edited.clone();
        lowered.reasoning_effort = Some("medium".to_string());
        assert_eq!(
            tracker.observe(&lowered, FrontCause::Normal).change,
            Some(FrontChange::Effort)
        );
    }

    #[test]
    fn step_flags_map_to_one_cause_in_loop_order() {
        assert_eq!(
            FrontCause::of_step(true, true, true, true),
            FrontCause::FinalAnswerRetry
        );
        assert_eq!(
            FrontCause::of_step(false, true, true, false),
            FrontCause::WrapUp
        );
        assert_eq!(
            FrontCause::of_step(false, false, true, true),
            FrontCause::LengthRetry
        );
        assert_eq!(
            FrontCause::of_step(false, false, false, true),
            FrontCause::HostedFallback
        );
        assert_eq!(
            FrontCause::of_step(false, false, false, false),
            FrontCause::Normal
        );
    }

    fn previous_of(request: &ChatRequest) -> PreviousFront {
        let front = FrontTracker::default().observe(request, FrontCause::Normal);
        PreviousFront {
            fingerprint: front.fingerprint,
            tool_names: front.tool_names.unwrap(),
            tool_spec_bytes: Some(front.tool_spec_bytes),
        }
    }

    fn first_against(previous: &ChatRequest, now: &ChatRequest) -> Option<FrontChange> {
        FrontTracker::resuming(Some(previous_of(previous)))
            .observe(now, FrontCause::Normal)
            .change
    }

    /// #7529: a launch's first request names its change against the session's
    /// previous turn; with no previous front it stays `initial`.
    #[test]
    fn a_change_between_turns_is_named_against_the_previous_turn() {
        let worker = request(&["shell", "rsi_control_update_issue"], Some("high"));
        assert_eq!(first_against(&worker, &worker), None);
        // The caller's roles changed: only role-scoped control tools differ.
        let manager = request(&["shell", "rsi_control_manager_inbox"], Some("high"));
        assert_eq!(first_against(&worker, &manager), Some(FrontChange::Role));
        let revealed = request(
            &["shell", "rsi_control_update_issue", "mcp__docs__a"],
            Some("high"),
        );
        assert_eq!(
            first_against(&worker, &revealed),
            Some(FrontChange::ToolReveal)
        );
        let other = request(&["grep", "rsi_control_update_issue"], Some("high"));
        assert_eq!(
            first_against(&worker, &other),
            Some(FrontChange::ToolsChanged)
        );
        let mut prompt = worker.clone();
        prompt.messages[0] = ChatMessage::system("be thorough");
        assert_eq!(
            first_against(&worker, &prompt),
            Some(FrontChange::SystemPrompt)
        );
        let mut redefined = worker.clone();
        redefined.tools[0].description.push_str(" and more");
        assert_eq!(
            first_against(&worker, &redefined),
            Some(FrontChange::ToolsChanged)
        );
        // Only the first request compares against the previous turn.
        let mut tracker = FrontTracker::resuming(Some(previous_of(&worker)));
        assert_eq!(
            tracker.observe(&manager, FrontCause::Normal).change,
            Some(FrontChange::Role)
        );
        assert_eq!(tracker.observe(&manager, FrontCause::Normal).change, None);
        assert_eq!(
            FrontTracker::resuming(None)
                .observe(&worker, FrontCause::Normal)
                .change,
            Some(FrontChange::Initial)
        );
    }

    /// #7529 with #7508/#7509/#7523: a deferred or scoped-out control registered
    /// between other tools is advertised after them when a search or a call
    /// reveals it, so the request reads `tool_reveal`, not `tools_changed`.
    #[test]
    fn a_revealed_scoped_out_control_reads_as_a_tool_reveal() {
        use crate::control_scope::ControlToolScope;
        use crate::tool_reveal::ToolReveal;
        use rsi_common::agent_control_schema::AgentControlVerbV1;
        let registration: Vec<String> = [
            "read_file",
            "rsi_control_list_jobs",
            "rsi_control_spawn",
            "shell",
        ]
        .iter()
        .map(|name| (*name).to_string())
        .collect();
        // #7523: list_jobs is permitted but deferred behind search; spawn is
        // scoped out by role (#7508). Both wait in the registry's ToolReveal.
        let scope = ControlToolScope::with_hot_set(&[
            AgentControlVerbV1::GetAuthorityCatalog,
            AgentControlVerbV1::ListJobs,
        ]);
        let mut reveal = ToolReveal::default();
        reveal.defer_searchable(
            scope.search_entries(|name| {
                registration
                    .iter()
                    .any(|known| known == name)
                    .then(|| format!("{name} summary"))
            }),
            true,
        );
        let advertised = |reveal: &ToolReveal| -> Vec<String> {
            reveal
                .arrange(&registration)
                .into_iter()
                .filter(|name| !reveal.is_hidden(name))
                .cloned()
                .collect()
        };
        let as_request =
            |names: &[String]| request(&names.iter().map(String::as_str).collect::<Vec<_>>(), None);
        let before = advertised(&reveal);
        assert_eq!(before, ["read_file", "shell"]);
        let mut tracker = FrontTracker::default();
        tracker.observe(&as_request(&before), FrontCause::Normal);
        // A search hit reveals the deferred hot-set tool (#7523).
        assert!(reveal.reveal("rsi_control_list_jobs"));
        let searched = advertised(&reveal);
        assert_eq!(searched, ["read_file", "shell", "rsi_control_list_jobs"]);
        let front = tracker.observe(&as_request(&searched), FrontCause::Normal);
        assert_eq!(front.change, Some(FrontChange::ToolReveal));
        // The registry's reveal of an accepted scoped-out call (#7508).
        assert!(reveal.reveal("rsi_control_spawn"));
        let after = advertised(&reveal);
        assert_eq!(
            after,
            [
                "read_file",
                "shell",
                "rsi_control_list_jobs",
                "rsi_control_spawn"
            ]
        );
        let front = tracker.observe(&as_request(&after), FrontCause::Normal);
        assert_eq!(front.change, Some(FrontChange::ToolReveal));
    }
}
