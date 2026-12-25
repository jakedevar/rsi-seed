use crate::app::App;
use crate::client::{AnswerQuestionOutcome, ClientError};
use crate::types::{OverlayState, PopupMode};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::time::Duration;
use uuid::Uuid;

const DECLINE_RESPONSE: &str = "(declined — no preference; use your best judgment)";

/// The longest the modal waits for the `GetSession` answer it is bound to.
const QUESTION_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest it waits for the daemon's reply to an answer.
const ANSWER_REPLY_TIMEOUT: Duration = Duration::from_secs(15);

const QUESTION_PUBLICATION_REQUIRED: &str = "question_publication_required";
const QUESTION_PUBLICATION_STALE: &str = "question_publication_stale";
const QUESTION_NOT_PUBLISHED: &str = "question_not_published";
const ANSWER_TOO_LARGE: &str = "answer_too_large";
const SESSION_TURN_ACTIVE: &str = "session_turn_active";
const STARTUP_RECOVERY_PRESERVED: &str = "startup_recovery_preserved";
const SESSION_WAITING_APPROVAL: &str = "session_waiting_approval";

/// The key that opens the question modal, spelled as the help overlays spell
/// a leader key (`Space gq`); the action's name when no key is bound.
pub(crate) fn question_modal_key() -> String {
    use crate::action_registry::{ActionId, ActionRoute, binding_sequence};
    match binding_sequence(ActionId::QuestionModal, ActionRoute::Normal) {
        Some(sequence) => sequence.replace("<Space>", "Space "),
        None => "the question modal".to_owned(),
    }
}

/// What a modal bound to no publication says in place of sending.
pub(crate) fn no_publication_line() -> String {
    format!(
        "Answering is off: the daemon named no publication for this question, so an answer cannot be tied to it and nothing is sent. Esc closes; {} reads the question again.",
        question_modal_key()
    )
}

/// The session whose question the modal opens on: the focused one when it
/// waits for an answer, otherwise the first that does. The cached row only
/// picks the session; the question shown comes from the daemon.
fn question_target(app: &App) -> Option<Uuid> {
    let waits = |id: &Uuid| {
        app.sessions
            .get(id)
            .is_some_and(|state| state.session.pending_question.is_some())
    };
    let focused = app.selected_session_id().filter(waits);
    if focused.is_some() {
        return focused;
    }
    app.sessions
        .values()
        .find(|state| state.session.pending_question.is_some())
        .map(|state| state.session.id)
}

/// One awaited `GetSession`: the session's questions and their publication id
/// come from the same answer, and the list row follows it. A session without
/// a question answers None.
async fn read_question(
    app: &mut App,
    session_id: Uuid,
) -> crate::client::Result<Option<(Vec<rsi_common::types::QuestionItem>, Option<Uuid>)>> {
    let read = tokio::time::timeout(
        QUESTION_READ_TIMEOUT,
        app.client.get_session_with_question_publication(session_id),
    )
    .await;
    let Ok(answer) = read else {
        return Err(ClientError::Timeout(QUESTION_READ_TIMEOUT.as_secs()));
    };
    let (session, publication_id) = answer?;
    let questions = session
        .pending_question
        .as_ref()
        .map(|pending| pending.questions.clone())
        .filter(|questions| !questions.is_empty());
    app.upsert_session(session);
    app.mark_dirty();
    Ok(questions.map(|questions| (questions, publication_id)))
}

/// One unanswered selection per question.
fn fresh_selections(
    questions: &[rsi_common::types::QuestionItem],
) -> Vec<crate::types::QuestionSelection> {
    questions
        .iter()
        .map(|q| {
            if q.multi_select {
                crate::types::QuestionSelection::Multi(vec![])
            } else {
                crate::types::QuestionSelection::Single(None)
            }
        })
        .collect()
}

/// Show `questions` of `session_id`, bound to `publication_id`.
pub(crate) fn show_question_modal(
    app: &mut App,
    session_id: Uuid,
    questions: Vec<rsi_common::types::QuestionItem>,
    publication_id: Option<Uuid>,
) {
    let mut textarea = ratatui_textarea::TextArea::default();
    textarea.set_cursor_line_style(ratatui::style::Style::default());
    app.overlay = OverlayState::QuestionModal {
        session_id,
        publication_id,
        notice: None,
        current_question: 0,
        cursor: vec![0; questions.len()],
        selections: fresh_selections(&questions),
        questions,
        textarea: Box::new(textarea),
        mode: PopupMode::Normal,
        pending_operator: None,
    };
}

/// Open the modal on a waiting session. The session is read once, and the
/// modal shows that answer's question bound to that answer's publication id.
/// A read that fails opens nothing.
pub async fn open_question_modal(app: &mut App) {
    let Some(session_id) = question_target(app) else {
        app.notify("No sessions waiting for input");
        return;
    };
    let read = read_question(app, session_id).await;
    app.surface_client_transport_loss();
    let question = match read {
        Ok(question) => question,
        Err(error) => {
            app.notify_error(question_not_read_line(&error));
            return;
        }
    };
    let Some((questions, publication_id)) = question else {
        app.notify("No pending question for this session");
        return;
    };
    show_question_modal(app, session_id, questions, publication_id);
}

/// The line for a question the daemon could not be asked for.
fn question_not_read_line(error: &ClientError) -> String {
    format!(
        "Question not opened: the session could not be read ({error}). Nothing was sent; press {} to try again.",
        question_modal_key()
    )
}

/// Standard (non-modal) key handling for the question modal (#1628).
///
/// There is no Normal mode: the free-text box is always live. While it is
/// empty and the question has options, Up/Down move the option cursor and
/// Space or 1-9 pick an option; typing anything else starts a free answer
/// (which deselects the options). Enter sends, or moves to the next question
/// when the box is empty and more questions follow; Ctrl+Enter always sends,
/// Ctrl+D declines and Esc dismisses.
async fn handle_question_modal_standard(app: &mut App, key: KeyEvent) {
    let submit_on_enter = app.settings.submit_on_enter;
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let (text_empty, num_options, is_last) = match &app.overlay {
        OverlayState::QuestionModal {
            questions,
            current_question,
            textarea,
            ..
        } => (
            textarea.lines().iter().all(String::is_empty),
            questions[*current_question].options.len(),
            *current_question + 1 >= questions.len(),
        ),
        _ => return,
    };
    let selecting = text_empty && num_options > 0;

    if key.code == KeyCode::Enter && ctrl {
        submit_question_response(app).await;
        return;
    }
    if ctrl && matches!(key.code, KeyCode::Char('d' | 'D')) {
        decline_question_response(app).await;
        return;
    }
    if key.code == KeyCode::Enter && key.modifiers == KeyModifiers::NONE {
        if selecting && !is_last {
            if let OverlayState::QuestionModal {
                current_question,
                textarea,
                ..
            } = &mut app.overlay
            {
                *current_question += 1;
                *textarea = Box::new(ratatui_textarea::TextArea::default());
                textarea.set_cursor_line_style(ratatui::style::Style::default());
            }
            return;
        }
        if submit_on_enter {
            submit_question_response(app).await;
            return;
        }
    }
    if key.code == KeyCode::Esc {
        let selecting_text = matches!(
            &app.overlay,
            OverlayState::QuestionModal { textarea, .. } if textarea.is_selecting()
        );
        if selecting_text {
            if let OverlayState::QuestionModal { textarea, .. } = &mut app.overlay {
                textarea.cancel_selection();
            }
        } else {
            app.restore_previous_overlay();
        }
        return;
    }

    let OverlayState::QuestionModal {
        current_question,
        questions,
        cursor,
        selections,
        textarea,
        ..
    } = &mut app.overlay
    else {
        return;
    };
    let cq = *current_question;
    if selecting && key.modifiers.is_empty() {
        match key.code {
            KeyCode::Up | KeyCode::Down => {
                let down = key.code == KeyCode::Down;
                cursor[cq] = if down {
                    (cursor[cq] + 1) % num_options
                } else {
                    (cursor[cq] + num_options - 1) % num_options
                };
                // Single-select commits an option as the cursor lands on it.
                if !questions[cq].multi_select {
                    selections[cq] = crate::types::QuestionSelection::Single(Some(cursor[cq]));
                }
                return;
            }
            KeyCode::Backspace if cq > 0 => {
                *current_question -= 1;
                return;
            }
            KeyCode::Char(c @ ('1'..='9' | ' ')) => {
                let idx = if c == ' ' {
                    Some(cursor[cq])
                } else {
                    c.to_digit(10)
                        .map(|digit| (digit - 1) as usize)
                        .filter(|idx| *idx < num_options)
                };
                if let Some(idx) = idx {
                    cursor[cq] = idx;
                    match &mut selections[cq] {
                        crate::types::QuestionSelection::Single(opt) => *opt = Some(idx),
                        crate::types::QuestionSelection::Multi(opts) => {
                            if let Some(pos) = opts.iter().position(|&x| x == idx) {
                                opts.remove(pos);
                            } else {
                                opts.push(idx);
                            }
                        }
                    }
                    return;
                }
            }
            _ => {}
        }
    }

    // Free text: the shared Standard engine edits the box in place.
    let mut surface = crate::input_surface::InputSurface::default();
    std::mem::swap(&mut *surface.textarea, &mut **textarea);
    let config = crate::input_surface::InputSurfaceConfig {
        pass_through_unhandled: false,
        available_commands: &[],
        working_dir: None,
        submit_on_enter: false,
        standard_editing: true,
        vim_caps: crate::vim_textarea::VimCaps::for_surface(
            crate::vim_textarea::VimSurface::QuestionModal,
        ),
    };
    let _ = crate::input_surface::handle_key(&mut surface, key, &config);
    std::mem::swap(&mut *surface.textarea, &mut **textarea);
    if textarea.lines().iter().any(|line| !line.is_empty()) {
        // Typing a free answer deselects the options.
        selections[cq] = if questions[cq].multi_select {
            crate::types::QuestionSelection::Multi(vec![])
        } else {
            crate::types::QuestionSelection::Single(None)
        };
    }
}

pub async fn handle_question_modal_key(app: &mut App, key: KeyEvent) {
    if app.standard_editing() {
        handle_question_modal_standard(app, key).await;
        return;
    }
    let submit_on_enter = app.settings.submit_on_enter;

    // Read current popup mode without holding a borrow across the submit await.
    let current_mode = match &app.overlay {
        OverlayState::QuestionModal { mode, .. } => *mode,
        _ => return,
    };

    // Ctrl+Enter submits from any mode (legacy accelerator).
    let ctrl_submit = key.code == KeyCode::Enter && key.modifiers.contains(KeyModifiers::CONTROL);

    // Plain Enter submits when:
    //   - submit_on_enter is true (default), AND
    //   - we are in Insert mode (so the Normal-mode "advance question" branch
    //     below at the `KeyCode::Enter` arm still works), AND
    //   - no modifiers (Shift+Enter falls through to textarea.input(key) for
    //     newline insertion — same mechanism as input_surface chokepoint).
    let plain_enter_submit = submit_on_enter
        && current_mode == PopupMode::Insert
        && key.code == KeyCode::Enter
        && key.modifiers == KeyModifiers::NONE;

    if ctrl_submit || plain_enter_submit {
        submit_question_response(app).await;
        return;
    }

    if current_mode == PopupMode::Normal
        && key.code == KeyCode::Char('d')
        && key.modifiers == KeyModifiers::NONE
    {
        decline_question_response(app).await;
        return;
    }

    if let OverlayState::QuestionModal {
        mode,
        current_question,
        questions,
        cursor,
        selections,
        textarea,
        ..
    } = &mut app.overlay
    {
        match mode {
            PopupMode::Normal => match key.code {
                KeyCode::Char('q') | KeyCode::Esc => {
                    app.restore_previous_overlay();
                }
                KeyCode::Char('i') => {
                    *mode = PopupMode::Insert;
                    let cq = *current_question;
                    if questions[cq].multi_select {
                        selections[cq] = crate::types::QuestionSelection::Multi(vec![]);
                    } else {
                        selections[cq] = crate::types::QuestionSelection::Single(None);
                    }
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    let cq = *current_question;
                    let num_options = questions[cq].options.len();
                    if num_options > 0 {
                        cursor[cq] = (cursor[cq] + 1) % num_options;
                        // Single-select commits option immediately on cursor move
                        if !questions[cq].multi_select {
                            selections[cq] =
                                crate::types::QuestionSelection::Single(Some(cursor[cq]));
                            // Clear textarea when option is selected
                            *textarea = Box::new(ratatui_textarea::TextArea::default());
                            textarea.set_cursor_line_style(ratatui::style::Style::default());
                        }
                    }
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    let cq = *current_question;
                    let num_options = questions[cq].options.len();
                    if num_options > 0 {
                        cursor[cq] = (cursor[cq] + num_options - 1) % num_options;
                        // Single-select commits option immediately on cursor move
                        if !questions[cq].multi_select {
                            selections[cq] =
                                crate::types::QuestionSelection::Single(Some(cursor[cq]));
                            // Clear textarea when option is selected
                            *textarea = Box::new(ratatui_textarea::TextArea::default());
                            textarea.set_cursor_line_style(ratatui::style::Style::default());
                        }
                    }
                }
                KeyCode::Char(' ') => {
                    let cq = *current_question;
                    let num_options = questions[cq].options.len();
                    if num_options > 0 {
                        let opt_idx = cursor[cq];
                        match &mut selections[cq] {
                            crate::types::QuestionSelection::Single(opt) => {
                                *opt = Some(opt_idx);
                            }
                            crate::types::QuestionSelection::Multi(opts) => {
                                if let Some(pos) = opts.iter().position(|&x| x == opt_idx) {
                                    opts.remove(pos);
                                } else {
                                    opts.push(opt_idx);
                                }
                            }
                        }
                        // Clear textarea when option is toggled/selected
                        *textarea = Box::new(ratatui_textarea::TextArea::default());
                        textarea.set_cursor_line_style(ratatui::style::Style::default());
                    }
                }
                KeyCode::Char(c) if c.is_ascii_digit() => {
                    if let Some(digit) = c.to_digit(10) {
                        if digit > 0 {
                            let idx = (digit - 1) as usize;
                            let cq = *current_question;
                            if idx < questions[cq].options.len() {
                                cursor[cq] = idx;
                                match &mut selections[cq] {
                                    crate::types::QuestionSelection::Single(opt) => {
                                        *opt = Some(idx);
                                    }
                                    crate::types::QuestionSelection::Multi(opts) => {
                                        if let Some(pos) = opts.iter().position(|&x| x == idx) {
                                            opts.remove(pos);
                                        } else {
                                            opts.push(idx);
                                        }
                                    }
                                }
                                // Clear textarea when option is selected
                                *textarea = Box::new(ratatui_textarea::TextArea::default());
                                textarea.set_cursor_line_style(ratatui::style::Style::default());
                            }
                        }
                    }
                }
                KeyCode::Enter => {
                    let total_questions = questions.len();
                    if *current_question + 1 < total_questions {
                        *current_question += 1;
                        *textarea = Box::new(ratatui_textarea::TextArea::default());
                        textarea.set_cursor_line_style(ratatui::style::Style::default());
                    }
                }
                KeyCode::Backspace => {
                    if *current_question > 0 {
                        *current_question -= 1;
                    }
                }
                _ => {}
            },
            PopupMode::Insert => match key.code {
                KeyCode::Esc => {
                    *mode = PopupMode::Normal;
                }
                _ => {
                    textarea.input(key);
                    // Deselect options if user types
                    let cq = *current_question;
                    if questions[cq].multi_select {
                        selections[cq] = crate::types::QuestionSelection::Multi(vec![]);
                    } else {
                        selections[cq] = crate::types::QuestionSelection::Single(None);
                    }
                }
            },
        }
    }
}

pub fn format_answers(
    questions: &[rsi_common::types::QuestionItem],
    selections: &[crate::types::QuestionSelection],
    textarea_text: &str,
) -> Result<String, String> {
    let mut answers = Vec::new();

    for (idx, q) in questions.iter().enumerate() {
        let response = match &selections[idx] {
            crate::types::QuestionSelection::Single(Some(opt_idx)) => {
                if *opt_idx < q.options.len() {
                    q.options[*opt_idx].label.clone()
                } else {
                    return Err(format!("Invalid option index for question {}", idx + 1));
                }
            }
            crate::types::QuestionSelection::Multi(opts) if !opts.is_empty() => {
                let mut sorted_opts = opts.clone();
                sorted_opts.sort_unstable();
                let mut labels = Vec::new();
                for &o in &sorted_opts {
                    if o < q.options.len() {
                        labels.push(q.options[o].label.clone());
                    } else {
                        return Err(format!("Invalid option index for question {}", idx + 1));
                    }
                }
                labels.join(", ")
            }
            _ => {
                if idx == questions.len() - 1 {
                    textarea_text.trim_end().to_string()
                } else {
                    String::new()
                }
            }
        };

        if response.is_empty() {
            return Err(format!("Please answer question {}", idx + 1));
        }

        let header = if q.header.is_empty() {
            "Question".to_string()
        } else {
            q.header.clone()
        };
        answers.push((header, response));
    }

    let final_response = if answers.len() == 1 {
        answers[0].1.clone()
    } else {
        answers
            .iter()
            .enumerate()
            .map(|(i, (header, ans))| format!("Q{} ({}): {}", i + 1, header, ans))
            .collect::<Vec<_>>()
            .join("\n")
    };

    if final_response.is_empty() {
        return Err("Cannot submit empty response".to_string());
    }

    Ok(final_response)
}

/// Which reply the modal sends; it picks the words of a refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reply {
    Answer,
    Decline,
}

impl Reply {
    fn noun(self) -> &'static str {
        match self {
            Self::Answer => "Answer",
            Self::Decline => "Decline",
        }
    }

    fn failed(self) -> &'static str {
        match self {
            Self::Answer => "Failed to answer",
            Self::Decline => "Failed to decline",
        }
    }
}

pub async fn submit_question_response(app: &mut App) {
    let OverlayState::QuestionModal {
        publication_id: Some(_),
        questions,
        selections,
        textarea,
        ..
    } = &app.overlay
    else {
        return;
    };
    let textarea_text = textarea.lines().join("\n");
    let final_response = match format_answers(questions, selections, &textarea_text) {
        Ok(resp) => resp,
        Err(err_msg) => {
            app.notify(err_msg);
            return;
        }
    };
    send_response(app, Reply::Answer, final_response, ANSWER_REPLY_TIMEOUT).await;
}

pub async fn decline_question_response(app: &mut App) {
    send_response(
        app,
        Reply::Decline,
        DECLINE_RESPONSE.to_string(),
        ANSWER_REPLY_TIMEOUT,
    )
    .await;
}

/// Send `response_text` for the publication the modal is bound to and wait up
/// to `wait` for the daemon. Only an accepted answer closes the modal; after
/// anything else it stays open with what was typed. A modal bound to no
/// publication sends nothing.
pub(crate) async fn send_response(
    app: &mut App,
    reply: Reply,
    response_text: String,
    wait: Duration,
) {
    let OverlayState::QuestionModal {
        session_id,
        publication_id: Some(publication_id),
        ..
    } = &app.overlay
    else {
        return;
    };
    let (session_id, publication_id) = (*session_id, *publication_id);
    let sent = tokio::time::timeout(
        wait,
        app.client
            .answer_question(session_id, response_text, publication_id),
    )
    .await
    .unwrap_or(Err(ClientError::Timeout(wait.as_secs())));
    app.surface_client_transport_loss();
    match sent {
        Ok(outcome) => answer_accepted(app, session_id, outcome).await,
        Err(error) => answer_not_accepted(app, session_id, reply, &error).await,
    }
}

/// The daemon took the answer: the modal closes. A typed reply shows the line
/// of a recorded attempt, the same for a replay; a null reply shows none.
async fn answer_accepted(app: &mut App, session_id: Uuid, outcome: AnswerQuestionOutcome) {
    app.restore_previous_overlay();
    if let AnswerQuestionOutcome::Recorded { invocation_id, .. } = outcome {
        app.push_notification(
            crate::types::NotificationKind::Info,
            crate::types::NotificationPriority::High,
            crate::app::turn_attempt_uncertain_line(invocation_id),
            Some(session_id),
        );
    }
    app.mark_dirty();
    // The row follows the daemon; a read that fails changes nothing.
    let _ = read_question(app, session_id).await;
}

/// The daemon did not take the answer, or did not say. The modal keeps what
/// was typed and shows why; for a question the daemon no longer holds, the
/// session is read again first.
async fn answer_not_accepted(app: &mut App, session_id: Uuid, reply: Reply, error: &ClientError) {
    let cause = match error.data_code() {
        Some(QUESTION_PUBLICATION_STALE) => "this question was replaced by a newer one",
        Some(QUESTION_NOT_PUBLISHED) => "the daemon holds no published question for it",
        _ => {
            keep_modal_with(app, refusal_line(reply, error));
            return;
        }
    };
    follow_the_session(app, session_id, reply, cause).await;
}

/// After a refusal that says the modal's question is not the daemon's: read
/// the session again, show its current question, or close when it has none.
async fn follow_the_session(app: &mut App, session_id: Uuid, reply: Reply, cause: &str) {
    let noun = reply.noun();
    let read = read_question(app, session_id).await;
    app.surface_client_transport_loss();
    let question = match read {
        Ok(question) => question,
        Err(error) => {
            keep_modal_with(
                app,
                format!(
                    "{noun} not sent: {cause}. The session could not be read again ({error}); close with Esc and press {} to open its question.",
                    question_modal_key()
                ),
            );
            return;
        }
    };
    let Some((questions, publication_id)) = question else {
        app.restore_previous_overlay();
        app.notify_error(format!(
            "{noun} not sent: {cause}, and the session has no open question now. The question was closed."
        ));
        app.mark_dirty();
        return;
    };
    rebind_modal(app, questions, publication_id);
    keep_modal_with(
        app,
        format!(
            "{noun} not sent: {cause}. The question shown now is the session's current one and your text is kept; check it, then send again."
        ),
    );
}

/// Bind the open modal to `questions` and their publication. The typed text
/// stays. The selections stay when the questions are the same ones; other
/// questions start unanswered, since a selection is an index into theirs.
fn rebind_modal(
    app: &mut App,
    new_questions: Vec<rsi_common::types::QuestionItem>,
    new_publication_id: Option<Uuid>,
) {
    let OverlayState::QuestionModal {
        publication_id,
        questions,
        current_question,
        cursor,
        selections,
        ..
    } = &mut app.overlay
    else {
        return;
    };
    *publication_id = new_publication_id;
    if *questions == new_questions {
        return;
    }
    *current_question = 0;
    *cursor = vec![0; new_questions.len()];
    *selections = fresh_selections(&new_questions);
    *questions = new_questions;
}

/// Keep the modal open and show `line` in it and as an error notice.
fn keep_modal_with(app: &mut App, line: String) {
    if let OverlayState::QuestionModal { notice, .. } = &mut app.overlay {
        *notice = Some(line.clone());
    }
    app.notify_error(line);
    app.mark_dirty();
}

/// The line for an answer the daemon did not accept: what happened and what
/// to do next. The two codes that read the session again are worded by
/// [`follow_the_session`].
pub(crate) fn refusal_line(reply: Reply, error: &ClientError) -> String {
    let noun = reply.noun();
    if let ClientError::Timeout(seconds) = error {
        return format!(
            "{noun} not confirmed: no reply from the daemon in {seconds} s. It may or may not have arrived; check the transcript before sending again."
        );
    }
    if matches!(error, ClientError::NotConnected) {
        return format!(
            "{noun} not sent: not connected to the daemon. Your text is kept; send again once the terminal is connected."
        );
    }
    if error.outcome_unknown() {
        return format!(
            "{noun} not confirmed: {error}. It may or may not have arrived; check the transcript before sending again."
        );
    }
    match error.data_code() {
        Some(QUESTION_PUBLICATION_REQUIRED) => format!(
            "{noun} not sent: the daemon takes an answer only with the question's publication id. Close with Esc and press {} to read the question again.",
            question_modal_key()
        ),
        Some(ANSWER_TOO_LARGE) => {
            format!("{noun} not sent: it is too large for the daemon. Shorten it and send again.")
        }
        Some(SESSION_TURN_ACTIVE) => format!(
            "{noun} not sent: the session is running a turn. Wait for the turn to end, then send again."
        ),
        Some(STARTUP_RECOVERY_PRESERVED) => format!(
            "{noun} not sent: the session is held for recovery. Interrupt the session to recover it, then send again."
        ),
        Some(SESSION_WAITING_APPROVAL) => format!(
            "{noun} not sent: the session waits for an approval, not for this answer. Decide the approval first, then send again."
        ),
        _ => format!("{}: {error}", reply.failed()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::QuestionSelection;
    use rsi_common::types::{QuestionItem, QuestionOption};

    fn mk_opt(label: &str) -> QuestionOption {
        QuestionOption {
            label: label.to_string(),
            description: "desc".to_string(),
        }
    }

    #[test]
    fn decline_response_matches_contract() {
        assert_eq!(
            DECLINE_RESPONSE,
            "(declined — no preference; use your best judgment)"
        );
    }

    #[test]
    fn test_format_answers_keeps_typed_newlines_and_blank_lines() {
        // #6582: the free-text answer reaches the daemon exactly as typed;
        // only the trailing whitespace at the very end is trimmed.
        let questions = vec![QuestionItem {
            question: "Q1".to_string(),
            header: "H".to_string(),
            options: vec![],
            multi_select: false,
        }];
        let selections = vec![QuestionSelection::Single(None)];
        let typed = "  first\nsecond  line\n\n\nthird paragraph";
        let res = format_answers(&questions, &selections, &format!("{typed}\n\n  \n")).unwrap();
        assert_eq!(res, typed);
    }

    #[test]
    fn test_format_answers_single_select_bare() {
        let questions = vec![QuestionItem {
            question: "Q1".to_string(),
            header: "Header1".to_string(),
            options: vec![mk_opt("Yes"), mk_opt("No")],
            multi_select: false,
        }];
        let selections = vec![QuestionSelection::Single(Some(0))];
        let res = format_answers(&questions, &selections, "").unwrap();
        assert_eq!(res, "Yes");
    }

    #[test]
    fn test_format_answers_multi_select_joined() {
        let questions = vec![QuestionItem {
            question: "Q1".to_string(),
            header: "Header1".to_string(),
            options: vec![mk_opt("A"), mk_opt("B"), mk_opt("C")],
            multi_select: true,
        }];
        let selections = vec![QuestionSelection::Multi(vec![2, 0])]; // C and A
        let res = format_answers(&questions, &selections, "").unwrap();
        // Option indices sorted to 0 and 2 => A and C
        assert_eq!(res, "A, C");
    }

    #[test]
    fn test_format_answers_multiple_questions_multiline() {
        let questions = vec![
            QuestionItem {
                question: "Q1".to_string(),
                header: "Header1".to_string(),
                options: vec![mk_opt("A"), mk_opt("B")],
                multi_select: false,
            },
            QuestionItem {
                question: "Q2".to_string(),
                header: "Header2".to_string(),
                options: vec![mk_opt("C"), mk_opt("D")],
                multi_select: true,
            },
        ];
        let selections = vec![
            QuestionSelection::Single(Some(1)),   // B
            QuestionSelection::Multi(vec![0, 1]), // C and D
        ];
        let res = format_answers(&questions, &selections, "").unwrap();
        assert_eq!(res, "Q1 (Header1): B\nQ2 (Header2): C, D");
    }

    #[test]
    fn test_format_answers_textarea_fallback() {
        let questions = vec![QuestionItem {
            question: "Q1".to_string(),
            header: "".to_string(),
            options: vec![mk_opt("A")],
            multi_select: false,
        }];
        let selections = vec![QuestionSelection::Single(None)];
        let res = format_answers(&questions, &selections, "  custom text  ").unwrap();
        // Trailing whitespace at the very end is trimmed; leading text stays as typed (#6582).
        assert_eq!(res, "  custom text");
    }
}

#[cfg(test)]
#[path = "question_publication_tests.rs"]
mod publication_tests;
