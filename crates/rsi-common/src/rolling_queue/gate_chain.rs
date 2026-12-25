//! #8521: names the lander's gate-only run and the queue's shadow lane share.

use std::path::{Path, PathBuf};

pub const GATE_ONLY_ON_ARG: &str = "--gate-only-on";
pub const GATE_ONLY_FROM_ARG: &str = "--gate-only-from";
pub const GATE_ONLY_ROOT_SUFFIX: &str = "-gate-only";
pub const GATE_ONLY_OUTCOME: &str = "gate_only";
pub const GATE_ONLY_GREEN_LINE: &str = "gate_only=green";
pub const GATE_ONLY_PARENT_REF: &str = "refs/seed/gate-only-parent";
pub const SHADOW_VERDICT_EVENT: &str = "shadow_verdict";
pub const GATE_VERDICT_EVENT: &str = "gate_verdict";
pub const VERDICT_GREEN: &str = "green";
pub const VERDICT_RED: &str = "red";
pub const VERDICT_NONE: &str = "none";

const IDENTITY_PREFIX: &str = "gate_identity ";
const NOTE_SUFFIX: &str = ".candidate";

fn is_object_id(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateIdentity {
    pub tree: String,
    pub base: String,
    pub candidate: String,
}

impl GateIdentity {
    /// Format: `gate_identity tree=<40-hex> base=<40-hex> candidate=<40-hex>`
    #[must_use]
    pub fn line(&self) -> String {
        format!(
            "{IDENTITY_PREFIX}tree={} base={} candidate={}",
            self.tree, self.base, self.candidate
        )
    }

    #[must_use]
    pub fn parse(line: &str) -> Option<Self> {
        let mut fields = line.strip_prefix(IDENTITY_PREFIX)?.split(' ');
        let mut field = |key: &str| {
            fields
                .next()?
                .strip_prefix(key)?
                .strip_prefix('=')
                .filter(|value| is_object_id(value))
                .map(str::to_owned)
        };
        let identity = Self {
            tree: field("tree")?,
            base: field("base")?,
            candidate: field("candidate")?,
        };
        fields.next().is_none().then_some(identity)
    }

    #[must_use]
    pub fn last_in(stdout: &str) -> Option<Self> {
        stdout.lines().rev().find_map(Self::parse)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateNote {
    pub candidate: String,
    pub base: String,
    pub repo: PathBuf,
}

fn note_path(dir: &Path, source: &str) -> Option<PathBuf> {
    is_object_id(source).then(|| dir.join(format!("{source}{NOTE_SUFFIX}")))
}

/// Format: three lines, `candidate=<40-hex>`, `base=<40-hex>`, `repo=<absolute path>`
pub fn write_candidate_note(dir: &Path, source: &str, note: &CandidateNote) -> std::io::Result<()> {
    let path = note_path(dir, source)
        .ok_or_else(|| std::io::Error::other("the source is not a full commit id"))?;
    std::fs::create_dir_all(dir)?;
    let temp = dir.join(format!(".{source}{NOTE_SUFFIX}.tmp"));
    let body = format!(
        "candidate={}\nbase={}\nrepo={}\n",
        note.candidate,
        note.base,
        note.repo.display()
    );
    std::fs::write(&temp, body)?;
    std::fs::rename(&temp, path)
}

#[must_use]
pub fn read_candidate_note(dir: &Path, source: &str) -> Option<CandidateNote> {
    let text = std::fs::read_to_string(note_path(dir, source)?).ok()?;
    let mut lines = text.lines();
    let mut field = |key: &str| lines.next()?.strip_prefix(key)?.strip_prefix('=');
    let candidate = field("candidate").filter(|value| is_object_id(value))?;
    let base = field("base").filter(|value| is_object_id(value))?;
    let repo = PathBuf::from(field("repo")?);
    repo.is_absolute().then(|| CandidateNote {
        candidate: candidate.to_owned(),
        base: base.to_owned(),
        repo,
    })
}

pub fn clear_candidate_note(dir: &Path, source: &str) {
    if let Some(path) = note_path(dir, source) {
        let _ = std::fs::remove_file(path);
    }
}

#[must_use]
pub fn gate_only_root(root: &Path) -> PathBuf {
    let mut name = root
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_default();
    name.push(GATE_ONLY_ROOT_SUFFIX);
    root.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TREE: &str = "1111111111111111111111111111111111111111";
    const BASE: &str = "2222222222222222222222222222222222222222";
    const CANDIDATE: &str = "3333333333333333333333333333333333333333";

    fn identity() -> GateIdentity {
        GateIdentity {
            tree: TREE.into(),
            base: BASE.into(),
            candidate: CANDIDATE.into(),
        }
    }

    #[test]
    fn the_last_gate_identity_line_is_the_one_read_back_8521() {
        let later = GateIdentity {
            tree: BASE.into(),
            ..identity()
        };
        let stdout = format!(
            "gate_scratch=disk\n{}\ngate_timing=x\n{}\npublication_status=published\n",
            identity().line(),
            later.line()
        );
        assert_eq!(GateIdentity::last_in(&stdout), Some(later));
        assert_eq!(GateIdentity::parse(&identity().line()), Some(identity()));
    }

    #[test]
    fn a_malformed_gate_identity_line_names_no_gate_8521() {
        for line in [
            "gate_identity tree=abc base=def candidate=012".to_owned(),
            format!("gate_identity base={BASE} tree={TREE} candidate={CANDIDATE}"),
            format!("{} extra=1", identity().line()),
            format!("x{}", identity().line()),
        ] {
            assert_eq!(GateIdentity::parse(&line), None, "{line}");
        }
    }

    #[test]
    fn a_candidate_note_round_trips_and_is_cleared_by_source_8521() {
        let dir = tempfile::tempdir().unwrap();
        let note = CandidateNote {
            candidate: CANDIDATE.into(),
            base: BASE.into(),
            repo: dir.path().join("private"),
        };
        write_candidate_note(dir.path(), TREE, &note).unwrap();
        assert_eq!(read_candidate_note(dir.path(), TREE), Some(note.clone()));
        assert_eq!(read_candidate_note(dir.path(), BASE), None);
        assert!(write_candidate_note(dir.path(), "../escape", &note).is_err());
        clear_candidate_note(dir.path(), TREE);
        assert_eq!(read_candidate_note(dir.path(), TREE), None);
    }

    #[test]
    fn the_gate_only_root_is_a_sibling_of_the_real_root_8521() {
        let real = Path::new("/var/cache/rsi/candidate-receipts");
        let side = gate_only_root(real);
        assert_eq!(
            side,
            Path::new("/var/cache/rsi/candidate-receipts-gate-only")
        );
        assert!(!side.starts_with(real));
    }
}
