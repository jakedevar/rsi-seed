//! Which registered project is the daemon's own harness checkout (RSI).
//! Moved below the session cycle (#5232) so the scorecard read marks the RSI
//! row with the same rule `AgentCreateIssue {harness:true}` files by; `rsid`
//! re-exports it at `session::agent_verbs::resolve_harness_project`.

use uuid::Uuid;

/// Resolve only a unique path match to the daemon's trusted harness root.
/// A mutable display name cannot establish cross-project write authority.
/// Missing discovery or duplicate paths fail closed instead of choosing by
/// project list order (including aliases of the same canonical path).
#[must_use]
pub fn resolve_harness_project(
    projects: &[rsi_common::types::Project],
    harness_root: Option<&std::path::Path>,
) -> Option<Uuid> {
    let canonical =
        |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let root = canonical(harness_root?);
    let mut matches = projects.iter().filter(|p| {
        p.path
            .as_deref()
            .is_some_and(|path| canonical(path) == root)
    });
    let project = matches.next()?;
    matches.next().is_none().then_some(project.id)
}

// #7868: the harness project's id and registered path, for lanes that act only on its checkout.
#[must_use]
pub fn resolve_harness_project_path(
    projects: &[rsi_common::types::Project],
    harness_root: Option<&std::path::Path>,
) -> Option<(Uuid, std::path::PathBuf)> {
    let id = resolve_harness_project(projects, harness_root)?;
    let path = projects
        .iter()
        .find(|project| project.id == id)?
        .path
        .clone()?;
    Some((id, path))
}

// #7868: the store names the harness project (its earliest registered RSI main checkout); a discovered checkout that is not it names none.
#[must_use]
pub fn recorded_harness_project(
    projects: &[rsi_common::types::Project],
    checkout: &std::path::Path,
    sandbox_base: &std::path::Path,
) -> Option<(Uuid, std::path::PathBuf)> {
    let recorded = rsid_leaf::harness_paths::registered_harness_root(
        projects
            .iter()
            .filter_map(|project| Some((project.path.as_deref()?, project.created_at))),
        sandbox_base,
    )?;
    (std::fs::canonicalize(checkout).ok()? == recorded)
        .then(|| resolve_harness_project_path(projects, Some(&recorded)))
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(name: &str, path: Option<&std::path::Path>) -> rsi_common::types::Project {
        rsi_common::types::Project {
            id: Uuid::new_v4(),
            name: name.to_owned(),
            path: path.map(std::path::Path::to_path_buf),
            description: None,
            color: rsi_common::types::Project::DEFAULT_COLOR.to_owned(),
            context_files: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn the_harness_project_path_is_the_unique_registered_checkout_7868() {
        let dir = tempfile::tempdir().unwrap();
        let checkout = dir.path().join("rsi");
        let alternate = dir.path().join("rsi-alternate");
        std::fs::create_dir(&checkout).unwrap();
        std::fs::create_dir(&alternate).unwrap();
        let rsi = project("Rsi", Some(&checkout));
        let projects = [rsi.clone(), project("Other", Some(&alternate))];
        assert_eq!(
            resolve_harness_project_path(&projects, Some(&checkout)),
            Some((rsi.id, checkout.clone()))
        );
        assert_eq!(
            resolve_harness_project_path(&projects[..1], Some(&alternate)),
            None,
            "an unregistered checkout has no project"
        );
        assert_eq!(
            resolve_harness_project_path(
                &[rsi.clone(), project("Twin", Some(&checkout))],
                Some(&checkout)
            ),
            None,
            "an ambiguous checkout has no project"
        );
        assert_eq!(resolve_harness_project_path(&projects, None), None);
    }

    fn harness_checkout(path: &std::path::Path) {
        for marker in [
            "crates/rsid/Cargo.toml",
            ".claude/commands/_shared/worker_preamble.md",
            ".git/HEAD",
        ] {
            let marker = path.join(marker);
            std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
            std::fs::write(marker, "fixture\n").unwrap();
        }
    }

    #[test]
    fn the_recorded_harness_project_is_the_earliest_registered_checkout_7868() {
        let dir = tempfile::tempdir().unwrap();
        let sandboxes = dir.path().join("sandboxes");
        let checkout = dir.path().join("rsi");
        let alternate = dir.path().join("rsi-alternate");
        harness_checkout(&checkout);
        harness_checkout(&alternate);
        let checkout = checkout.canonicalize().unwrap();
        let alternate = alternate.canonicalize().unwrap();
        let rsi = project("Rsi", Some(&checkout));
        let mut later = project("Rsi alternate", Some(&alternate));
        later.created_at = rsi.created_at + chrono::Duration::seconds(1);
        let projects = [later, rsi.clone()];
        assert_eq!(
            recorded_harness_project(&projects, &checkout, &sandboxes),
            Some((rsi.id, checkout.clone()))
        );
        assert_eq!(
            recorded_harness_project(&projects, &alternate, &sandboxes),
            None,
            "a registered alternate selected by discovery is not the harness project"
        );
        assert_eq!(
            recorded_harness_project(&projects[..1], &checkout, &sandboxes),
            None,
            "an unregistered checkout is not the harness project"
        );
    }
}
