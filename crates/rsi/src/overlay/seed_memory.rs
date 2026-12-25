//! The Memory pop-up (`:memory`, #1380 lane 24, D2): opening it, its keys and
//! the answers of its reads, its correction form and its delete question.
//!
//! The list is read from the daemon on a connection of its own, off this
//! task: when the pop-up opens, on `r`, and after a filter changed. Nothing
//! polls. Every read has a number, and an answer whose number is not the
//! newest is dropped.

use crate::app::App;
use crate::form_text::{FieldSpec, TextKey};
use crate::seed_memory::{is_active, list_params, refusal_line, short_id};
use crate::types::{OverlayState, SeedMemoryInspector, SeedMemoryScopeFilter};
use crate::types::{SeedMemoryCorrection, SeedMemoryDeletion};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rsi_common::seed_memory::{
    SEED_MEMORY_LIST_DEFAULT_LIMIT, SeedMemoryCorrectParams, SeedMemoryCorrectResult,
    SeedMemoryItem, SeedMemoryKind, SeedMemoryListParams, SeedMemoryScope, SeedMemoryState,
    validate_memory_text,
};
use uuid::Uuid;

/// The most items the pop-up lists. One more is asked for, so that a list the
/// daemon cut is told apart from a full one.
pub const SHOWN_ITEMS: usize = SEED_MEMORY_LIST_DEFAULT_LIMIT;

/// Rows a half-page key scrolls the selected item's text.
const HALF_PAGE: usize = 5;

/// The answer to one list request, with the number of the request.
pub struct SeedMemoryRead {
    pub request: u64,
    /// The items, or why the read failed in the daemon's words.
    pub outcome: Result<Vec<SeedMemoryItem>, String>,
}

/// The terminal's current project with its name, when it stands in one. The
/// home project is no project of the memory.
fn current_project(app: &App) -> Option<(Uuid, String)> {
    let id = app.active_project_id()?;
    if rsi_common::types::Project::is_home_id(id) {
        return None;
    }
    let project = app.projects.iter().find(|project| project.id == id)?;
    Some((id, project.name.clone()))
}

/// Opens the pop-up and reads the list once.
pub fn open_seed_memory(app: &mut App) {
    let inspector = SeedMemoryInspector {
        project: current_project(app),
        ..SeedMemoryInspector::default()
    };
    app.overlay = OverlayState::SeedMemory(Box::new(inspector));
    read_the_list(app);
}

/// The scope the list request carries for the pop-up's scope filter.
fn wire_scope(inspector: &SeedMemoryInspector) -> Option<SeedMemoryScope> {
    match (inspector.scope, &inspector.project) {
        (SeedMemoryScopeFilter::Personal, _) => Some(SeedMemoryScope::Personal),
        (SeedMemoryScopeFilter::Project, Some((project_id, _))) => Some(SeedMemoryScope::Project {
            project_id: *project_id,
        }),
        (SeedMemoryScopeFilter::All | SeedMemoryScopeFilter::Project, _) => None,
    }
}

/// The list request of the pop-up's filters.
fn request_of(inspector: &SeedMemoryInspector) -> SeedMemoryListParams {
    list_params(
        wire_scope(inspector),
        inspector.kind,
        inspector.history,
        Some(SHOWN_ITEMS + 1),
    )
}

/// Starts a read of the list with the pop-up's filters. It takes the next
/// request number, so the answer of a read that is still out is dropped when
/// it comes.
pub(crate) fn read_the_list(app: &mut App) {
    let OverlayState::SeedMemory(inspector) = &mut app.overlay else {
        return;
    };
    app.seed_memory_requests += 1;
    let request = app.seed_memory_requests;
    inspector.request = request;
    inspector.reading = true;
    let params = request_of(inspector);
    app.mark_dirty();
    spawn_read(app, params, request);
}

/// Asks the daemon at `socket_path` for one list on a connection of its own.
async fn read(
    socket_path: std::path::PathBuf,
    params: SeedMemoryListParams,
) -> Result<Vec<SeedMemoryItem>, String> {
    let mut client = crate::client::DaemonClient::new(socket_path);
    client
        .connect()
        .await
        .map_err(|error| refusal_line(&error))?;
    let list = client
        .seed_memory_list(&params)
        .await
        .map_err(|error| refusal_line(&error))?;
    Ok(list.items)
}

/// Reads the list off this task. The answer comes back over
/// `App::seed_memory_rx` with the number of the request.
fn spawn_read(app: &App, params: SeedMemoryListParams, request: u64) {
    let socket_path = app.client.socket_path().to_path_buf();
    let answers = app.seed_memory_tx.clone();
    tokio::spawn(async move {
        let outcome = read(socket_path, params).await;
        let _ = answers.send(SeedMemoryRead { request, outcome });
    });
}

/// Puts a list the daemon answered into the pop-up. The selection stays on
/// its item when the new list has it, and goes to the item a write asked for
/// when there is one.
fn take_the_list(inspector: &mut SeedMemoryInspector, mut items: Vec<SeedMemoryItem>) {
    let stood_on = inspector.items.get(inspector.selected).map(|item| item.id);
    let wanted = inspector.select_after_read.take().or(stood_on);
    inspector.cut = items.len() > SHOWN_ITEMS;
    items.truncate(SHOWN_ITEMS);
    let kept = wanted.and_then(|id| items.iter().position(|item| item.id == id));
    let last = items.len().saturating_sub(1);
    inspector.selected = kept.unwrap_or(inspector.selected.min(last));
    let stands_on = items.get(inspector.selected).map(|item| item.id);
    if stands_on != stood_on {
        inspector.detail_scroll = 0;
    }
    inspector.items = items;
    inspector.loaded = true;
    inspector.read_error = None;
}

/// Puts the answer of a read into the pop-up that asked for it. An answer for
/// a pop-up that was closed, or that has asked again since, is dropped.
/// `true` when the pop-up changed.
pub fn apply_seed_memory_read(app: &mut App, read: SeedMemoryRead) -> bool {
    let OverlayState::SeedMemory(inspector) = &mut app.overlay else {
        return false;
    };
    if inspector.request != read.request {
        return false;
    }
    inspector.reading = false;
    match read.outcome {
        Ok(items) => take_the_list(inspector, items),
        Err(words) => {
            inspector.read_error = Some(words);
            return true;
        }
    }
    if let Some(said) = settle_an_unconfirmed_correction(inspector) {
        app.notify(said);
    }
    true
}

/// The scope after `scope`: all, personal, then the current project when the
/// terminal stands in one.
fn next_scope(scope: SeedMemoryScopeFilter, has_project: bool) -> SeedMemoryScopeFilter {
    match (scope, has_project) {
        (SeedMemoryScopeFilter::All, _) => SeedMemoryScopeFilter::Personal,
        (SeedMemoryScopeFilter::Personal, true) => SeedMemoryScopeFilter::Project,
        (SeedMemoryScopeFilter::Personal, false) | (SeedMemoryScopeFilter::Project, _) => {
            SeedMemoryScopeFilter::All
        }
    }
}

/// The kind after `kind`: all, fact, decision, obligation.
const fn next_kind(kind: Option<SeedMemoryKind>) -> Option<SeedMemoryKind> {
    match kind {
        None => Some(SeedMemoryKind::Fact),
        Some(SeedMemoryKind::Fact) => Some(SeedMemoryKind::Decision),
        Some(SeedMemoryKind::Decision) => Some(SeedMemoryKind::Obligation),
        Some(SeedMemoryKind::Obligation) => None,
    }
}

/// Moves the selection to `row` and shows the item from its first row.
fn select(inspector: &mut SeedMemoryInspector, row: usize) {
    let last = inspector.items.len().saturating_sub(1);
    let row = row.min(last);
    if row == inspector.selected {
        return;
    }
    inspector.selected = row;
    inspector.detail_scroll = 0;
}

/// A key that changes a filter: the filter steps, and the list is read again
/// with it.
fn step_a_filter(app: &mut App, key: KeyCode) {
    let OverlayState::SeedMemory(inspector) = &mut app.overlay else {
        return;
    };
    match key {
        KeyCode::Char('s') => {
            inspector.scope = next_scope(inspector.scope, inspector.project.is_some());
        }
        KeyCode::Char('t') => inspector.kind = next_kind(inspector.kind),
        KeyCode::Char('h') => inspector.history = !inspector.history,
        _ => return,
    }
    read_the_list(app);
}

/// A key that moves the selection or scrolls the selected item. `true` when
/// the key was one of them.
fn move_or_scroll(inspector: &mut SeedMemoryInspector, key: KeyEvent) -> bool {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let selected = inspector.selected;
    match key.code {
        KeyCode::Char('d') if control => inspector.detail_scroll += HALF_PAGE,
        KeyCode::Char('u') if control => {
            inspector.detail_scroll = inspector.detail_scroll.saturating_sub(HALF_PAGE);
        }
        KeyCode::PageDown => inspector.detail_scroll += HALF_PAGE,
        KeyCode::PageUp => {
            inspector.detail_scroll = inspector.detail_scroll.saturating_sub(HALF_PAGE);
        }
        KeyCode::Char('j') | KeyCode::Down => select(inspector, selected + 1),
        KeyCode::Char('k') | KeyCode::Up => {
            select(inspector, selected.saturating_sub(1));
        }
        KeyCode::Char('g') | KeyCode::Home => select(inspector, 0),
        KeyCode::Char('G') | KeyCode::End => select(inspector, usize::MAX),
        _ => return false,
    }
    true
}

/// How the correction's text is edited: several lines, and no limit while
/// typing. The bound is checked when the form is saved.
const CORRECTION_FIELD: FieldSpec = FieldSpec::MULTILINE;

/// What the form says when a save is asked for while the last one has no
/// answer the terminal knows of.
pub const SAVE_HELD: &str = "Not sent again: the daemon did not confirm the last save. \
     The list is being read to see what the daemon holds.";

/// What the form says once the list shows that the daemon did not store a
/// save whose answer was lost.
pub const SAVE_NOT_STORED: &str = "The daemon still lists this item with its old text: \
     the correction was not stored. Ctrl-S sends it again.";

fn inspector_mut(app: &mut App) -> Option<&mut SeedMemoryInspector> {
    match &mut app.overlay {
        OverlayState::SeedMemory(inspector) => Some(inspector),
        _ => None,
    }
}

fn correction_mut(app: &mut App) -> Option<&mut SeedMemoryCorrection> {
    inspector_mut(app)?.correcting.as_mut()
}

/// The row of the item that replaced `target`: the one the target names, or
/// the one the daemon marked as the operator's correction of it.
fn replacement_of(items: &[SeedMemoryItem], target: Uuid) -> Option<usize> {
    let named = items
        .iter()
        .find(|item| item.id == target)
        .and_then(|item| item.superseded_by_id);
    let marked = format!("operator_correction:{target}");
    items.iter().position(|item| {
        Some(item.id) == named || item.verified_how.as_deref() == Some(marked.as_str())
    })
}

/// After a list was read: a correction whose answer was lost is settled by
/// what the list shows. While the target is still listed as active, the
/// daemon did not store it, and the form says so and may be saved again.
/// Otherwise the form closes and the selection goes to the item that
/// replaced the target, when the list has it. Returns what to tell the
/// operator.
fn settle_an_unconfirmed_correction(inspector: &mut SeedMemoryInspector) -> Option<String> {
    let form = inspector.correcting.as_mut()?;
    if !form.unconfirmed {
        return None;
    }
    form.unconfirmed = false;
    let target = form.target_id;
    let still_active = inspector
        .items
        .iter()
        .any(|item| item.id == target && is_active(item));
    if still_active {
        form.notice = Some(SAVE_NOT_STORED.to_string());
        return None;
    }
    inspector.correcting = None;
    let Some(row) = replacement_of(&inspector.items, target) else {
        return Some(format!(
            "Memory {} is no longer listed as active: the list shows what the daemon holds",
            short_id(target)
        ));
    };
    inspector.selected = row;
    inspector.detail_scroll = 0;
    Some(format!(
        "Memory {}: the daemon holds the correction as {}",
        short_id(target),
        short_id(inspector.items[row].id)
    ))
}

/// Why `item` cannot be corrected, when it cannot.
fn why_not_correctable(item: &SeedMemoryItem) -> Option<String> {
    let id = short_id(item.id);
    match item.state {
        SeedMemoryState::Superseded => Some(format!(
            "Memory {id} is superseded and cannot be corrected: correct the item that replaced it"
        )),
        SeedMemoryState::DeletedStub => Some(format!(
            "Memory {id} is deleted and cannot be corrected: its text is erased"
        )),
        SeedMemoryState::Verified | SeedMemoryState::Unverified => None,
    }
}

/// `c`: opens the form with the selected item's text. Nothing happens before
/// the first list is read; a superseded or deleted item says why not.
fn open_the_correction(app: &mut App) {
    let standard = app.standard_editing();
    let Some(inspector) = inspector_mut(app) else {
        return;
    };
    if !inspector.loaded {
        return;
    }
    let Some(item) = inspector.items.get(inspector.selected) else {
        return;
    };
    if let Some(why) = why_not_correctable(item) {
        app.notify(why);
        return;
    }
    let mut form = SeedMemoryCorrection {
        target_id: item.id,
        text: item.text.clone(),
        ..SeedMemoryCorrection::default()
    };
    form.field.load(0, &form.text, CORRECTION_FIELD, standard);
    inspector.correcting = Some(form);
    app.mark_dirty();
}

/// `d`: asks before deleting the selected item, with the focus on No.
/// Nothing happens before the first list is read; a deleted item says so.
fn ask_before_deleting(app: &mut App) {
    let Some(inspector) = inspector_mut(app) else {
        return;
    };
    if !inspector.loaded {
        return;
    }
    let Some(item) = inspector.items.get(inspector.selected) else {
        return;
    };
    if item.state == SeedMemoryState::DeletedStub {
        let said = format!(
            "Memory {} is already deleted: its text is erased",
            short_id(item.id)
        );
        app.notify(said);
        return;
    }
    inspector.deleting = Some(SeedMemoryDeletion {
        id: item.id,
        yes_focused: false,
    });
    app.mark_dirty();
}

/// The daemon accepted the correction: the form closes, the list is read
/// again and the selection goes to the new item.
fn correction_accepted(app: &mut App, result: &SeedMemoryCorrectResult) {
    let Some(inspector) = inspector_mut(app) else {
        return;
    };
    inspector.correcting = None;
    inspector.select_after_read = Some(result.item.id);
    app.notify(format!(
        "Memory corrected: {} replaces {}",
        short_id(result.item.id),
        short_id(result.superseded_item.id)
    ));
    read_the_list(app);
}

/// The answer to the correction did not come. The daemon may hold it, so it
/// is not called failed and is not sent again: the form keeps what was typed
/// and holds its save until the list, which is read again now, shows what the
/// daemon holds.
fn correction_unconfirmed(app: &mut App, error: &crate::client::ClientError) {
    let said =
        format!("Memory correction not confirmed by the daemon ({error}); reading the list again");
    let Some(form) = correction_mut(app) else {
        return;
    };
    form.unconfirmed = true;
    form.notice = Some(said.clone());
    app.notify(said);
    read_the_list(app);
}

/// A save asked for while the last one is unconfirmed: nothing is sent. The
/// list is read again unless a read is out.
fn hold_the_save(app: &mut App) {
    let Some(inspector) = inspector_mut(app) else {
        return;
    };
    let reading = inspector.reading;
    if let Some(form) = inspector.correcting.as_mut() {
        form.notice = Some(SAVE_HELD.to_string());
    }
    app.mark_dirty();
    if reading {
        return;
    }
    read_the_list(app);
}

/// Ctrl-S: checks the text as the daemon does, then sends the correction with
/// the item's id and the text; the kind and the scope are left to the daemon.
async fn save_the_correction(app: &mut App) {
    let Some(form) = correction_mut(app) else {
        return;
    };
    if let Some(content) = form.field.content() {
        form.text = content;
    }
    if let Err(why) = validate_memory_text(&form.text) {
        form.notice = Some(format!("Not sent: {why}."));
        app.mark_dirty();
        return;
    }
    if form.unconfirmed {
        hold_the_save(app);
        return;
    }
    let params = SeedMemoryCorrectParams {
        target_id: form.target_id,
        text: form.text.clone(),
        kind: None,
        scope: None,
    };
    match app.client.seed_memory_correct(&params).await {
        Ok(result) => correction_accepted(app, &result),
        Err(error) if error.outcome_unknown() => correction_unconfirmed(app, &error),
        Err(error) => {
            let refusal = refusal_line(&error);
            if let Some(form) = correction_mut(app) {
                form.notice = Some(refusal);
            }
            app.mark_dirty();
        }
    }
}

/// The text box of the open correction form. `None` while no form is open:
/// the list and the delete question have no text box.
pub(crate) fn correction_surface(
    inspector: &SeedMemoryInspector,
) -> Option<&crate::input_surface::InputSurface> {
    inspector.correcting.as_ref()?.field.surface()
}

/// Sets the editing mode the terminal is in on the open form's text box, so
/// that a change of the mode reaches the form before its next key.
pub(crate) fn sync_the_correction(inspector: &mut SeedMemoryInspector, standard: bool) {
    let Some(form) = inspector.correcting.as_mut() else {
        return;
    };
    form.field.load(0, &form.text, CORRECTION_FIELD, standard);
}

/// A key while the form is open: Ctrl-S saves, Esc at rest cancels, and every
/// other key edits the text.
async fn correction_key(app: &mut App, key: KeyEvent) {
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('s') {
        save_the_correction(app).await;
        return;
    }
    let standard = app.standard_editing();
    let Some(inspector) = inspector_mut(app) else {
        return;
    };
    let Some(form) = inspector.correcting.as_mut() else {
        return;
    };
    form.field.load(0, &form.text, CORRECTION_FIELD, standard);
    if key.code == KeyCode::Esc && !form.field.consumes_esc(standard) {
        inspector.correcting = None;
        app.mark_dirty();
        return;
    }
    let edited = form.field.handle_key(key, CORRECTION_FIELD, standard) == TextKey::Edited;
    if edited && let Some(content) = form.field.content() {
        form.text = content;
    }
    let message = form.field.take_engine_message();
    app.notify_engine_message(message);
    app.mark_dirty();
}

/// Pasted text goes into the open form. `false` when no form is open.
pub(super) fn paste_into_the_correction(
    inspector: &mut SeedMemoryInspector,
    text: &str,
    standard: bool,
) -> bool {
    let Some(form) = inspector.correcting.as_mut() else {
        return false;
    };
    form.field.load(0, &form.text, CORRECTION_FIELD, standard);
    let edited = form.field.paste(text, CORRECTION_FIELD).0 == TextKey::Edited;
    if edited && let Some(content) = form.field.content() {
        form.text = content;
    }
    true
}

/// The operator said yes: the deletion is sent once. An answer that did not
/// come is not called a failure and nothing is sent again; the list is read
/// again.
async fn delete_the_item(app: &mut App) {
    let Some(inspector) = inspector_mut(app) else {
        return;
    };
    let Some(asked) = inspector.deleting.take() else {
        return;
    };
    let id = short_id(asked.id);
    let said = match app.client.seed_memory_delete(asked.id).await {
        Ok(answer) if answer.already_deleted => format!("Memory {id} was already deleted"),
        Ok(_) => format!("Memory {id} deleted: its text is erased"),
        Err(error) if error.outcome_unknown() => {
            format!("Memory deletion not confirmed by the daemon ({error}); reading the list again")
        }
        Err(error) => {
            app.notify_error(format!("Memory {id} not deleted: {}", refusal_line(&error)));
            app.mark_dirty();
            return;
        }
    };
    app.notify(said);
    read_the_list(app);
}

/// A key at the question: `y`, or Enter with the focus on Yes, deletes; `n`,
/// Esc, or Enter on No keeps the item; Tab and the arrows move the focus.
async fn deletion_key(app: &mut App, key: KeyEvent) {
    let Some(inspector) = inspector_mut(app) else {
        return;
    };
    let Some(asked) = inspector.deleting.as_mut() else {
        return;
    };
    match key.code {
        KeyCode::Char('y') => delete_the_item(app).await,
        KeyCode::Enter if asked.yes_focused => delete_the_item(app).await,
        KeyCode::Enter | KeyCode::Esc | KeyCode::Char('n') => {
            inspector.deleting = None;
            app.mark_dirty();
        }
        KeyCode::Tab
        | KeyCode::BackTab
        | KeyCode::Left
        | KeyCode::Right
        | KeyCode::Char('h' | 'l') => {
            asked.yes_focused = !asked.yes_focused;
            app.mark_dirty();
        }
        _ => {}
    }
}

pub(super) async fn handle_seed_memory_key(app: &mut App, key: KeyEvent) {
    let OverlayState::SeedMemory(inspector) = &mut app.overlay else {
        return;
    };
    if inspector.correcting.is_some() {
        correction_key(app, key).await;
        return;
    }
    if inspector.deleting.is_some() {
        deletion_key(app, key).await;
        return;
    }
    if move_or_scroll(inspector, key) {
        app.mark_dirty();
        return;
    }
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        return;
    }
    match key.code {
        KeyCode::Esc | KeyCode::Char('q') => {
            app.overlay = OverlayState::None;
            app.mark_dirty();
        }
        KeyCode::Char('r') => read_the_list(app),
        KeyCode::Char('s' | 't' | 'h') => step_a_filter(app, key.code),
        KeyCode::Char('c') => open_the_correction(app),
        KeyCode::Char('d') => ask_before_deleting(app),
        _ => {}
    }
}

#[cfg(test)]
#[path = "seed_memory_tests.rs"]
mod tests;
