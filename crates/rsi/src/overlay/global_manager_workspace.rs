//! What the rest of the terminal still takes from the former global manager
//! workspace: moving the active tab to a project.

use uuid::Uuid;

use crate::app::App;

/// Make the active tab show `project_id`'s sessions: stay on an "all" tab,
/// else switch to the project's tab (opening one when none exists). A
/// session outside every project moves to the "all" tab.
pub fn focus_project_tab(app: &mut App, project_id: Option<Uuid>) {
    let Some(active) = app.active_project_id() else {
        return;
    };
    match project_id {
        Some(project_id) if project_id == active => {}
        Some(project_id) => {
            if let Some(index) = app
                .tabs
                .iter()
                .position(|tab| tab.project_id == Some(project_id))
            {
                app.active_tab = index;
                app.sync_project_filter();
            } else {
                app.open_project_workspace(project_id);
            }
        }
        None => app.open_all_projects_workspace(),
    }
}
