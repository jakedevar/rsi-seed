//! Project persistence operations.

use super::Store;
use super::path_scope::PathScope;
use super::row_mappers::ProjectRow;
use crate::error::{DaemonError, Result};
use rsi_common::project_codegraph_indexing;
use rsi_common::python_policy::{self, PythonPolicy};
use rsi_common::types::Project;
use rusqlite::params;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

impl Store {
    /// Missing preferences default on. Invalid persisted values fail closed.
    pub fn project_rolling_sync_enabled(&self, id: Uuid) -> Result<bool> {
        if self.get_project(id)?.is_none() {
            return Err(DaemonError::InvalidParam("Project not found".into()));
        }
        match self
            .get_daemon_setting(&format!("project.rolling_sync.v1/{id}"))?
            .as_deref()
        {
            None | Some("true") => Ok(true),
            Some("false") => Ok(false),
            Some(_) => Err(DaemonError::Store(
                "Invalid project rolling sync preference".into(),
            )),
        }
    }

    pub fn set_project_rolling_sync_enabled(&self, id: Uuid, enabled: bool) -> Result<()> {
        if self.get_project(id)?.is_none() {
            return Err(DaemonError::InvalidParam("Project not found".into()));
        }
        self.set_daemon_setting(
            &format!("project.rolling_sync.v1/{id}"),
            if enabled { "true" } else { "false" },
        )
    }

    /// #7945: a missing value is on; any saved value other than `true` is off.
    pub fn project_codegraph_indexing_enabled(&self, id: Uuid) -> Result<bool> {
        if self.get_project(id)?.is_none() {
            return Err(DaemonError::InvalidParam("Project not found".into()));
        }
        Ok(!self.codegraph_indexing_off(id)?)
    }

    pub fn set_project_codegraph_indexing_enabled(&self, id: Uuid, enabled: bool) -> Result<()> {
        if self.get_project(id)?.is_none() {
            return Err(DaemonError::InvalidParam("Project not found".into()));
        }
        self.set_daemon_setting(
            &project_codegraph_indexing::store_key(id),
            if enabled { "true" } else { "false" },
        )
    }

    /// #7945: no existence check, because a sweep may name a deleted project.
    pub fn codegraph_indexing_off(&self, id: Uuid) -> Result<bool> {
        Ok(self
            .get_daemon_setting(&project_codegraph_indexing::store_key(id))?
            .is_some_and(|value| value != "true"))
    }

    /// #8003: a missing value is the whole root.
    pub fn project_codegraph_paths(&self, id: Uuid) -> Result<PathScope> {
        if self.get_project(id)?.is_none() {
            return Err(DaemonError::InvalidParam("Project not found".into()));
        }
        match self.get_daemon_setting(&project_codegraph_indexing::paths_store_key(id))? {
            None => Ok(PathScope::default()),
            Some(value) => serde_json::from_str(&value)
                .map_err(|error| DaemonError::Store(format!("Invalid codegraph paths: {error}"))),
        }
    }

    pub fn set_project_codegraph_paths(&self, id: Uuid, scope: &PathScope) -> Result<()> {
        if self.get_project(id)?.is_none() {
            return Err(DaemonError::InvalidParam("Project not found".into()));
        }
        self.set_daemon_setting(
            &project_codegraph_indexing::paths_store_key(id),
            &serde_json::to_string(scope)?,
        )
    }

    /// #8003: every saved scope; a project with an unreadable value is returned apart.
    pub fn codegraph_path_scopes(&self) -> Result<(HashMap<Uuid, PathScope>, HashSet<Uuid>)> {
        let prefix = project_codegraph_indexing::PATHS_STORE_KEY_PREFIX;
        let mut scopes = HashMap::new();
        let mut unreadable = HashSet::new();
        for (key, value) in self.list_daemon_settings_with_prefix(prefix)? {
            let Some(id) = key
                .strip_prefix(prefix)
                .and_then(|id| Uuid::parse_str(id).ok())
            else {
                continue;
            };
            match serde_json::from_str::<PathScope>(&value) {
                Ok(scope) if !scope.is_empty() => {
                    scopes.insert(id, scope);
                }
                Ok(_) => {}
                Err(_) => {
                    unreadable.insert(id);
                }
            }
        }
        Ok((scopes, unreadable))
    }

    pub fn codegraph_indexing_off_projects(&self) -> Result<HashSet<Uuid>> {
        let prefix = project_codegraph_indexing::STORE_KEY_PREFIX;
        Ok(self
            .list_daemon_settings_with_prefix(prefix)?
            .into_iter()
            .filter(|(_, value)| value != "true")
            .filter_map(|(key, _)| Uuid::parse_str(key.strip_prefix(prefix)?).ok())
            .collect())
    }

    /// Hub #4702: the operator's saved Python policy, if any. An unreadable value
    /// fails closed to `forbid`.
    pub fn project_python_policy(&self, id: Uuid) -> Result<Option<PythonPolicy>> {
        if self.get_project(id)?.is_none() {
            return Err(DaemonError::InvalidParam("Project not found".into()));
        }
        let raw = self.get_daemon_setting(&python_policy::store_key(id))?;
        Ok(raw.map(|raw| PythonPolicy::parse(&raw).unwrap_or(PythonPolicy::Forbid)))
    }

    pub fn set_project_python_policy(&self, id: Uuid, policy: PythonPolicy) -> Result<()> {
        if self.get_project(id)?.is_none() {
            return Err(DaemonError::InvalidParam("Project not found".into()));
        }
        self.set_daemon_setting(&python_policy::store_key(id), policy.as_str())
    }

    /// Every saved policy, keyed by project, for the launch snapshot.
    pub fn project_python_policies(&self) -> Result<HashMap<Uuid, PythonPolicy>> {
        let rows = self.list_daemon_settings_with_prefix(python_policy::STORE_KEY_PREFIX)?;
        Ok(rows
            .into_iter()
            .filter_map(|(key, raw)| {
                let id = key.strip_prefix(python_policy::STORE_KEY_PREFIX)?;
                let policy = PythonPolicy::parse(&raw).unwrap_or(PythonPolicy::Forbid);
                Some((Uuid::parse_str(id).ok()?, policy))
            })
            .collect())
    }

    /// Insert a new project.
    pub fn insert_project(&self, project: &Project) -> Result<()> {
        let context_files_json = project
            .context_files
            .as_ref()
            .map(|f| serde_json::to_string(f).unwrap_or_default());
        self.conn.execute(
            "INSERT INTO projects (id, name, path, description, color, context_files, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                project.id.to_string(),
                project.name,
                project
                    .path
                    .as_ref()
                    .map(|p| p.to_string_lossy().to_string()),
                project.description,
                project.color,
                context_files_json,
                project.created_at.to_rfc3339(),
                project.updated_at.to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    /// Update an existing project.
    ///
    /// # Errors
    /// `home_project_repath_refused` when `project` is the built-in home
    /// project with a path other than its stored one (hub #3315), or a
    /// persistence error.
    pub fn update_project(&self, project: &Project) -> Result<()> {
        if Project::is_home_id(project.id)
            && let Some(stored) = self.get_project(project.id)?
            && stored.path != project.path
        {
            return Err(DaemonError::InvalidParam(
                Project::HOME_REPATH_REFUSED.into(),
            ));
        }
        let context_files_json = project
            .context_files
            .as_ref()
            .map(|f| serde_json::to_string(f).unwrap_or_default());
        self.conn.execute(
            "UPDATE projects SET name = ?1, path = ?2, description = ?3, color = ?4, context_files = ?5, updated_at = ?6
             WHERE id = ?7",
            params![
                project.name,
                project.path.as_ref().map(|p| p.to_string_lossy().to_string()),
                project.description,
                project.color,
                context_files_json,
                chrono::Utc::now().to_rfc3339(),
                project.id.to_string(),
            ],
        )?;
        Ok(())
    }

    /// Delete a project by ID.
    /// Clears project_id from sessions referencing this project, then deletes the project.
    ///
    /// # Errors
    /// `home_project_delete_refused` for the built-in home project (hub
    /// #3315), the manager-authority refusal or a persistence error.
    pub fn delete_project(&self, id: Uuid) -> Result<()> {
        if Project::is_home_id(id) {
            return Err(DaemonError::InvalidParam(
                Project::HOME_DELETE_REFUSED.into(),
            ));
        }
        let id_str = id.to_string();
        let tx = self.conn.unchecked_transaction()?;
        // V111 seeds every project at 1, including projects with older manager
        // history. Only remove the synthetic fence with no retained appointment
        // or rotation; check rotations before detaching their session references.
        // Other project/epoch foreign keys still restrict the final transaction.
        let removed_epoch = tx.execute(
            "DELETE FROM manager_authority_epochs
             WHERE project_id = ?1 AND typeof(epoch) = 'integer' AND epoch = 1
               AND NOT EXISTS (
                   SELECT 1 FROM harness_manager_scopes WHERE project_id = ?1
               )
               AND NOT EXISTS (
                   SELECT 1 FROM harness_manager_rotation_edges edge
                   JOIN sessions session
                     ON session.id = edge.predecessor_session_id
                     OR session.id = edge.successor_session_id
                   WHERE session.project_id = ?1
               )",
            params![&id_str],
        )?;
        if removed_epoch != 1
            && tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM projects WHERE id = ?1)",
                params![&id_str],
                |row| row.get::<_, bool>(0),
            )?
        {
            return Err(DaemonError::InvalidParam(
                "project deletion requires pristine manager authority state".into(),
            ));
        }
        tx.execute(
            "UPDATE sessions SET project_id = NULL WHERE project_id = ?1",
            params![&id_str],
        )?;
        tx.execute("DELETE FROM projects WHERE id = ?1", params![&id_str])?;
        tx.commit()?;
        Ok(())
    }

    /// Hub #3315: register the built-in home project ([`Project::HOME_ID`])
    /// at `home`, the daemon's `$HOME`. Idempotent: a store that already has
    /// it keeps that one row (its path follows `home` if the daemon's home
    /// moved; this is the only writer of that path). The name is
    /// [`Project::HOME_NAME`], or the first free `"<name> (n)"` when an
    /// operator project already uses it.
    ///
    /// # Errors
    /// A persistence error.
    pub fn ensure_home_project(&self, home: &std::path::Path) -> Result<Project> {
        if let Some(existing) = self.get_project(Project::HOME_ID)? {
            if existing.path.as_deref() == Some(home) {
                return Ok(existing);
            }
            let now = chrono::Utc::now();
            self.conn.execute(
                "UPDATE projects SET path = ?1, updated_at = ?2 WHERE id = ?3",
                params![
                    home.to_string_lossy().to_string(),
                    now.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
                    Project::HOME_ID.to_string(),
                ],
            )?;
            return self
                .get_project(Project::HOME_ID)?
                .ok_or_else(|| DaemonError::Store("home project vanished".into()));
        }
        let mut name = Project::HOME_NAME.to_string();
        let mut suffix = 2;
        while self.get_project_by_name(&name)?.is_some() {
            name = format!("{} ({suffix})", Project::HOME_NAME);
            suffix += 1;
        }
        let now = chrono::Utc::now();
        let project = Project {
            id: Project::HOME_ID,
            name,
            path: Some(home.to_path_buf()),
            description: Some(
                "Built-in RSI home: global and portfolio manager seats run here, without a sandbox."
                    .into(),
            ),
            color: Project::DEFAULT_COLOR.to_string(),
            context_files: None,
            created_at: now,
            updated_at: now,
        };
        self.insert_project(&project)?;
        Ok(project)
    }

    /// Get a project by ID.
    pub fn get_project(&self, id: Uuid) -> Result<Option<Project>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, path, description, color, context_files, created_at, updated_at
             FROM projects WHERE id = ?1",
        )?;

        let mut rows = stmt.query_map(params![id.to_string()], |row| {
            Ok(ProjectRow {
                id_str: row.get(0)?,
                name: row.get(1)?,
                path_str: row.get(2)?,
                description: row.get(3)?,
                color: row.get(4)?,
                context_files_json: row.get(5)?,
                created_at_str: row.get(6)?,
                updated_at_str: row.get(7)?,
            })
        })?;

        match rows.next() {
            Some(Ok(row)) => Ok(Some(row.into_project()?)),
            Some(Err(e)) => Err(DaemonError::Database(e)),
            None => Ok(None),
        }
    }

    /// Get a project by name (case-sensitive exact match).
    pub fn get_project_by_name(&self, name: &str) -> Result<Option<Project>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, path, description, color, context_files, created_at, updated_at
             FROM projects WHERE name = ?1",
        )?;

        let mut rows = stmt.query_map(params![name], |row| {
            Ok(ProjectRow {
                id_str: row.get(0)?,
                name: row.get(1)?,
                path_str: row.get(2)?,
                description: row.get(3)?,
                color: row.get(4)?,
                context_files_json: row.get(5)?,
                created_at_str: row.get(6)?,
                updated_at_str: row.get(7)?,
            })
        })?;

        match rows.next() {
            Some(Ok(row)) => Ok(Some(row.into_project()?)),
            Some(Err(e)) => Err(DaemonError::Database(e)),
            None => Ok(None),
        }
    }

    /// Load all projects ordered by name.
    pub fn load_projects(&self) -> Result<Vec<Project>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, path, description, color, context_files, created_at, updated_at
             FROM projects ORDER BY name ASC",
        )?;

        let rows = stmt
            .query_map([], |row| {
                Ok(ProjectRow {
                    id_str: row.get(0)?,
                    name: row.get(1)?,
                    path_str: row.get(2)?,
                    description: row.get(3)?,
                    color: row.get(4)?,
                    context_files_json: row.get(5)?,
                    created_at_str: row.get(6)?,
                    updated_at_str: row.get(7)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        rows.into_iter().map(|row| row.into_project()).collect()
    }

    /// Find the best-matching project for a working directory.
    ///
    /// A project matches only when its path is `working_dir` or one of its
    /// ancestors, compared by path components (#7038): `/x/rsi-other` and
    /// `/x/rsi2` never match a project at `/x/rsi`. The deepest match wins.
    pub fn find_project_for_path(&self, working_dir: &std::path::Path) -> Result<Option<Project>> {
        let projects = self.load_projects()?;

        let mut best_match: Option<Project> = None;
        let mut deepest = 0;

        // Hub #3315: the home project is never matched by path, or it would
        // claim every unregistered directory under `$HOME`.
        for project in projects.into_iter().filter(|p| !Project::is_home_id(p.id)) {
            if let Some(ref project_path) = project.path {
                let depth = project_path.components().count();
                if working_dir.starts_with(project_path) && depth > deepest {
                    deepest = depth;
                    best_match = Some(project);
                }
            }
        }

        Ok(best_match)
    }
}

#[cfg(test)]
mod rolling_sync_tests {
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn rolling_sync_defaults_on_is_per_project_and_survives_reopen() {
        use super::*;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preferences.db");
        let id = Uuid::new_v4();
        let other = Uuid::new_v4();
        {
            let store = Store::open_test_fixture(&path).unwrap();
            for id in [id, other] {
                let now = chrono::Utc::now();
                store
                    .insert_project(&Project {
                        id,
                        name: id.to_string(),
                        path: None,
                        description: None,
                        color: Project::DEFAULT_COLOR.into(),
                        context_files: None,
                        created_at: now,
                        updated_at: now,
                    })
                    .unwrap();
                assert!(store.project_rolling_sync_enabled(id).unwrap());
            }
            store.set_project_rolling_sync_enabled(id, false).unwrap();
        }
        let store = Store::open_test_fixture(&path).unwrap();
        assert!(!store.project_rolling_sync_enabled(id).unwrap());
        assert!(store.project_rolling_sync_enabled(other).unwrap());
        store.set_project_rolling_sync_enabled(id, true).unwrap();
        assert!(store.project_rolling_sync_enabled(id).unwrap());
        assert!(
            store
                .set_project_rolling_sync_enabled(Uuid::new_v4(), false)
                .is_err()
        );
    }
}

#[cfg(test)]
mod python_policy_tests {
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn python_policy_is_saved_per_project_without_a_migration_and_survives_reopen() {
        use super::*;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("python-policy.db");
        let id = Uuid::new_v4();
        let other = Uuid::new_v4();
        {
            let store = Store::open_test_fixture(&path).unwrap();
            for id in [id, other] {
                let now = chrono::Utc::now();
                store
                    .insert_project(&Project {
                        id,
                        name: id.to_string(),
                        path: None,
                        description: None,
                        color: Project::DEFAULT_COLOR.into(),
                        context_files: None,
                        created_at: now,
                        updated_at: now,
                    })
                    .unwrap();
                assert_eq!(store.project_python_policy(id).unwrap(), None);
            }
            store
                .set_project_python_policy(id, PythonPolicy::Allow)
                .unwrap();
            store
                .set_daemon_setting(&python_policy::store_key(other), "garbled")
                .unwrap();
        }
        let store = Store::open_test_fixture(&path).unwrap();
        assert_eq!(
            store.project_python_policy(id).unwrap(),
            Some(PythonPolicy::Allow)
        );
        // An unreadable value fails closed.
        assert_eq!(
            store.project_python_policy(other).unwrap(),
            Some(PythonPolicy::Forbid)
        );
        let all = store.project_python_policies().unwrap();
        assert_eq!(all.get(&id), Some(&PythonPolicy::Allow));
        assert_eq!(all.get(&other), Some(&PythonPolicy::Forbid));
        assert!(
            store
                .set_project_python_policy(Uuid::new_v4(), PythonPolicy::Forbid)
                .is_err()
        );
    }
}

#[cfg(test)]
mod codegraph_indexing_tests {
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn codegraph_indexing_defaults_on_is_per_project_and_survives_reopen_7945() {
        use super::*;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("codegraph-indexing.db");
        let off = Uuid::new_v4();
        let on = Uuid::new_v4();
        let garbled = Uuid::new_v4();
        {
            let store = Store::open_test_fixture(&path).unwrap();
            for id in [off, on, garbled] {
                let now = chrono::Utc::now();
                store
                    .insert_project(&Project {
                        id,
                        name: id.to_string(),
                        path: None,
                        description: None,
                        color: Project::DEFAULT_COLOR.into(),
                        context_files: None,
                        created_at: now,
                        updated_at: now,
                    })
                    .unwrap();
                assert!(store.project_codegraph_indexing_enabled(id).unwrap());
            }
            store
                .set_project_codegraph_indexing_enabled(off, false)
                .unwrap();
            store
                .set_daemon_setting(&project_codegraph_indexing::store_key(garbled), "maybe")
                .unwrap();
        }
        let store = Store::open_test_fixture(&path).unwrap();
        assert!(!store.project_codegraph_indexing_enabled(off).unwrap());
        assert!(store.project_codegraph_indexing_enabled(on).unwrap());
        assert!(!store.project_codegraph_indexing_enabled(garbled).unwrap());
        assert_eq!(
            store.codegraph_indexing_off_projects().unwrap(),
            HashSet::from([off, garbled])
        );
        store
            .set_project_codegraph_indexing_enabled(off, true)
            .unwrap();
        assert!(store.project_codegraph_indexing_enabled(off).unwrap());
        assert_eq!(
            store.codegraph_indexing_off_projects().unwrap(),
            HashSet::from([garbled])
        );
        assert!(
            store
                .set_project_codegraph_indexing_enabled(Uuid::new_v4(), false)
                .is_err()
        );
    }
}

#[cfg(test)]
mod find_project_for_path_tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn project(name: &str, path: &str) -> Project {
        Project {
            id: Uuid::new_v4(),
            name: name.to_string(),
            path: Some(PathBuf::from(path)),
            description: None,
            color: Project::DEFAULT_COLOR.to_string(),
            context_files: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    fn resolve(store: &Store, dir: &str) -> Option<String> {
        store
            .find_project_for_path(Path::new(dir))
            .unwrap()
            .map(|p| p.name)
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn siblings_sharing_a_name_prefix_do_not_resolve_to_the_project() {
        let store = Store::open_in_memory().unwrap();
        store.insert_project(&project("rsi", "/x/rsi")).unwrap();

        assert_eq!(resolve(&store, "/x/rsi-other"), None);
        assert_eq!(resolve(&store, "/x/rsi2"), None);
        assert_eq!(resolve(&store, "/x/rsi2/src"), None);

        // Registered siblings resolve to their own project.
        store
            .insert_project(&project("other", "/x/rsi-other"))
            .unwrap();
        store.insert_project(&project("two", "/x/rsi2")).unwrap();
        assert_eq!(resolve(&store, "/x/rsi-other").as_deref(), Some("other"));
        assert_eq!(resolve(&store, "/x/rsi-other/a").as_deref(), Some("other"));
        assert_eq!(resolve(&store, "/x/rsi2").as_deref(), Some("two"));
        assert_eq!(resolve(&store, "/x/rsi").as_deref(), Some("rsi"));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn exact_and_nested_paths_resolve_to_the_deepest_project() {
        let store = Store::open_in_memory().unwrap();
        store.insert_project(&project("outer", "/x/rsi")).unwrap();
        store
            .insert_project(&project("inner", "/x/rsi/crates/inner"))
            .unwrap();
        // A trailing slash on the registered path still matches by component.
        store.insert_project(&project("slash", "/y/app/")).unwrap();

        assert_eq!(resolve(&store, "/x/rsi").as_deref(), Some("outer"));
        assert_eq!(resolve(&store, "/x/rsi/src/deep").as_deref(), Some("outer"));
        assert_eq!(
            resolve(&store, "/x/rsi/crates/inner").as_deref(),
            Some("inner")
        );
        assert_eq!(
            resolve(&store, "/x/rsi/crates/inner/src").as_deref(),
            Some("inner")
        );
        assert_eq!(
            resolve(&store, "/x/rsi/crates/innerx").as_deref(),
            Some("outer")
        );
        assert_eq!(resolve(&store, "/y/app").as_deref(), Some("slash"));
        assert_eq!(resolve(&store, "/y/app/src").as_deref(), Some("slash"));
        assert_eq!(resolve(&store, "/y/application"), None);
        assert_eq!(resolve(&store, "/elsewhere"), None);
    }
}

#[cfg(test)]
mod codegraph_paths_tests {
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
    #[test]
    fn codegraph_paths_default_to_the_whole_root_and_survive_reopen_8003() {
        use super::*;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("codegraph-paths.db");
        let scoped = Uuid::new_v4();
        let plain = Uuid::new_v4();
        let garbled = Uuid::new_v4();
        {
            let store = Store::open_test_fixture(&path).unwrap();
            for id in [scoped, plain, garbled] {
                let now = chrono::Utc::now();
                store
                    .insert_project(&Project {
                        id,
                        name: id.to_string(),
                        path: None,
                        description: None,
                        color: Project::DEFAULT_COLOR.into(),
                        context_files: None,
                        created_at: now,
                        updated_at: now,
                    })
                    .unwrap();
                assert!(store.project_codegraph_paths(id).unwrap().is_empty());
            }
            let scope = PathScope::new(&["./src/".to_string()], &["src/gen".to_string()]).unwrap();
            store.set_project_codegraph_paths(scoped, &scope).unwrap();
            store
                .set_daemon_setting(&project_codegraph_indexing::paths_store_key(garbled), "{")
                .unwrap();
        }
        let store = Store::open_test_fixture(&path).unwrap();
        let saved = store.project_codegraph_paths(scoped).unwrap();
        assert_eq!(saved.include(), ["src"]);
        assert_eq!(saved.exclude(), ["src/gen"]);
        assert!(store.project_codegraph_paths(garbled).is_err());
        let (scopes, unreadable) = store.codegraph_path_scopes().unwrap();
        assert_eq!(scopes.len(), 1);
        assert_eq!(scopes.get(&scoped), Some(&saved));
        assert_eq!(unreadable, HashSet::from([garbled]));
        store
            .set_project_codegraph_paths(scoped, &PathScope::default())
            .unwrap();
        assert!(store.codegraph_path_scopes().unwrap().0.is_empty());
        assert!(
            store
                .set_project_codegraph_paths(Uuid::new_v4(), &PathScope::default())
                .is_err()
        );
    }
}
