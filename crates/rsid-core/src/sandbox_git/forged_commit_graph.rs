//! Test support: a hand-built `objects/info/commit-graph` that claims an
//! unrelated commit descends from a source (hub #7352). The graph is the
//! worker-writable file that answers `merge-base --is-ancestor` without
//! reading the commits, so a custody probe that lets git use it is forgeable.

use std::path::Path;

const NO_PARENT: u32 = 0x7000_0000;

/// Write `<git_dir>/objects/info/commit-graph` claiming `forged` (a root
/// commit of `tree`) has `source` (a root commit of the same tree) as its
/// first parent. The trailing checksum is zero: git does not verify it when
/// it loads a graph.
pub fn plant(git_dir: &Path, source: &str, forged: &str, tree: &str) {
    let oid = |text: &str| -> Vec<u8> {
        assert!(text.len() == 40 && text.is_ascii(), "hex object id");
        (0..text.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&text[at..at + 2], 16).expect("hex object id"))
            .collect()
    };
    let tree = oid(tree);
    let mut commits = [(oid(source), NO_PARENT, 1_u32), (oid(forged), 0, 2_u32)];
    commits.sort_by(|left, right| left.0.cmp(&right.0));
    let source_position = commits
        .iter()
        .position(|(id, ..)| *id == oid(source))
        .expect("source position");
    let mut graph = Vec::new();
    graph.extend_from_slice(b"CGPH");
    graph.extend_from_slice(&[1, 1, 3, 0]);
    let header = 8 + 4 * 12;
    let fanout_len = 256 * 4;
    let oid_list_len = commits.len() * 20;
    let commit_data_len = commits.len() * (20 + 4 + 4 + 8);
    let offsets = [
        header,
        header + fanout_len,
        header + fanout_len + oid_list_len,
        header + fanout_len + oid_list_len + commit_data_len,
    ];
    for (id, offset) in [
        (0x4f49_4446_u32, offsets[0]),
        (0x4f49_444c, offsets[1]),
        (0x4344_4154, offsets[2]),
        (0, offsets[3]),
    ] {
        graph.extend_from_slice(&id.to_be_bytes());
        graph.extend_from_slice(&(offset as u64).to_be_bytes());
    }
    for first_byte in 0..=255_u8 {
        let count = commits
            .iter()
            .filter(|(id, ..)| id[0] <= first_byte)
            .count();
        graph.extend_from_slice(&(count as u32).to_be_bytes());
    }
    for (id, ..) in &commits {
        graph.extend_from_slice(id);
    }
    for (id, parent, generation) in &commits {
        graph.extend_from_slice(&tree);
        // The forged commit's first parent is the source; the source has none.
        let parent = if *id == oid(forged) {
            source_position as u32
        } else {
            *parent
        };
        graph.extend_from_slice(&parent.to_be_bytes());
        graph.extend_from_slice(&NO_PARENT.to_be_bytes());
        graph.extend_from_slice(&(generation << 2).to_be_bytes());
        graph.extend_from_slice(&0_u32.to_be_bytes());
    }
    graph.extend_from_slice(&[0; 20]);
    let info = git_dir.join("objects/info");
    std::fs::create_dir_all(&info).expect("objects/info");
    std::fs::write(info.join("commit-graph"), graph).expect("plant commit-graph");
}

/// The host's `git --version`, for assertion messages.
#[must_use]
pub fn git_version() -> String {
    std::process::Command::new("git")
        .arg("--version")
        .output()
        .map_or_else(
            |error| format!("git --version failed: {error}"),
            |output| String::from_utf8_lossy(&output.stdout).trim().to_owned(),
        )
}

/// The environment git reads that could change whether it loads a planted
/// graph (a config injected through the environment, a redirected
/// repository); the control removes all of them.
const CONTROL_ENV_REMOVED: &[&str] = &[
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_GRAFT_FILE",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_DIR",
    "GIT_COMMON_DIR",
    "GIT_WORK_TREE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_INDEX_FILE",
    "GIT_SHALLOW_FILE",
];

#[cfg(windows)]
const NULL_DEVICE: &str = "NUL";
#[cfg(not(windows))]
const NULL_DEVICE: &str = "/dev/null";

/// The positive control of a forged-commit-graph test (hub #7386): whether
/// plain, unhardened git in `repo` is fooled by the planted graph into
/// answering that `source` is an ancestor of `forged`. Hermetic: no system or
/// global config (`GIT_CONFIG_NOSYSTEM`, `GIT_CONFIG_GLOBAL` at the null
/// device), no config or repository redirection from the environment, and an
/// explicit `core.commitGraph=true`, so the answer depends on the host's git
/// binary alone.
///
/// A host whose git still is not fooled cannot demonstrate the attack; the
/// test then still asserts the hardened answer (correct either way) and this
/// records, on stderr, that the control was not demonstrable and why, with
/// the git version. It never fails the test, so a correct host is never red,
/// and the hardened assertion is never skipped.
#[must_use]
pub fn plain_git_is_fooled(repo: &Path, source: &str, forged: &str) -> bool {
    let mut command = std::process::Command::new("git");
    for name in CONTROL_ENV_REMOVED {
        command.env_remove(name);
    }
    let output = command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", NULL_DEVICE)
        .args(["-c", "core.commitGraph=true"])
        .args(["merge-base", "--is-ancestor", source, forged])
        .current_dir(repo)
        .output();
    match output {
        Ok(output) if output.status.success() => true,
        result => {
            let detail = match result {
                Ok(output) => format!(
                    "exit {:?}, stderr {:?}",
                    output.status.code(),
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
                Err(error) => format!("could not run git: {error}"),
            };
            eprintln!(
                "forged commit-graph positive control NOT DEMONSTRABLE on this host ({}): \
                 plain git is not fooled ({detail}); only the hardened answer was checked",
                git_version()
            );
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::plant;

    #[test]
    fn plant_writes_a_two_commit_graph_with_the_expected_layout() {
        let temp = tempfile::tempdir().unwrap();
        let (source, forged, tree) = ("1".repeat(40), "2".repeat(40), "3".repeat(40));
        plant(temp.path(), &source, &forged, &tree);
        let graph = std::fs::read(temp.path().join("objects/info/commit-graph")).unwrap();
        // Header, three chunks plus terminator, fanout, two ids, two commit
        // records and the checksum.
        assert_eq!(graph.len(), 8 + 4 * 12 + 1024 + 2 * 20 + 2 * 36 + 20);
        assert_eq!(&graph[..8], b"CGPH\x01\x01\x03\x00");
    }
}
