use std::collections::BTreeSet;
use std::fs::{self, DirEntry};
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::credential_file_guard::CREDENTIAL_FILE_REFUSAL;
use crate::credential_guard::credential_print_refusal;

const CORPUS_DIRS: [&str; 2] = ["scripts", "tools"];
const SHELL_INTERPRETERS: [&str; 4] = ["sh", "bash", "zsh", "dash"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    CredentialFile,
    OtherRefusal,
    Allowed,
}

#[derive(Debug, Default)]
struct Report {
    files: usize,
    lines: usize,
    refused: Vec<(Verdict, String)>,
}

impl Report {
    fn count(&self, verdict: Verdict) -> usize {
        self.refused.iter().filter(|(v, _)| *v == verdict).count()
    }

    fn render(&self) -> String {
        let mut out = String::new();
        for (verdict, line) in &self.refused {
            let label = match verdict {
                Verdict::CredentialFile => "credential-file",
                Verdict::OtherRefusal | Verdict::Allowed => "other",
            };
            out.push_str(&format!("{label}\t{line}\n"));
        }
        let credential = self.count(Verdict::CredentialFile);
        let other = self.count(Verdict::OtherRefusal);
        out.push_str(&format!(
            "files={}\nlines={}\ncredential_file_refusals={credential}\nother_refusals={other}\nallowed={}\n",
            self.files,
            self.lines,
            self.lines - credential - other,
        ));
        out
    }
}

fn classify(line: &str) -> Verdict {
    match credential_print_refusal(line) {
        None => Verdict::Allowed,
        Some(reason) if reason == CREDENTIAL_FILE_REFUSAL => Verdict::CredentialFile,
        Some(_) => Verdict::OtherRefusal,
    }
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn shebang_names_shell(first_line: &str) -> bool {
    let Some(rest) = first_line.strip_prefix("#!") else {
        return false;
    };
    let mut words = rest.split_whitespace();
    let Some(program) = words.next().map(basename) else {
        return false;
    };
    let interpreter = if program == "env" {
        words.find(|word| !word.starts_with('-')).map(basename)
    } else {
        Some(program)
    };
    interpreter.is_some_and(|name| SHELL_INTERPRETERS.contains(&name))
}

fn is_shell_script(path: &Path, text: &str) -> bool {
    let named_sh = path.extension().is_some_and(|ext| ext == "sh");
    named_sh || shebang_names_shell(text.lines().next().unwrap_or(""))
}

fn visit_entry(entry: &DirEntry, out: &mut Vec<PathBuf>) -> io::Result<()> {
    let kind = entry.file_type()?;
    if kind.is_symlink() {
        return Ok(());
    }
    if kind.is_file() {
        out.push(entry.path());
        return Ok(());
    }
    if !kind.is_dir() || entry.file_name() == ".git" {
        return Ok(());
    }
    collect_files(&entry.path(), out)
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    let mut entries = fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(DirEntry::file_name);
    entries.iter().try_for_each(|entry| visit_entry(entry, out))
}

fn corpus_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
}

fn build_report(root: &Path) -> io::Result<Report> {
    let mut paths = Vec::new();
    for dir in CORPUS_DIRS {
        let dir = root.join(dir);
        if dir.is_dir() {
            collect_files(&dir, &mut paths)?;
        }
    }
    let mut lines = BTreeSet::new();
    let mut files = 0;
    for path in &paths {
        let text = String::from_utf8_lossy(&fs::read(path)?).into_owned();
        if !is_shell_script(path, &text) {
            continue;
        }
        files += 1;
        lines.extend(corpus_lines(&text).map(str::to_owned));
    }
    let refused = lines
        .iter()
        .map(|line| (classify(line), line.clone()))
        .filter(|(verdict, _)| *verdict != Verdict::Allowed)
        .collect();
    Ok(Report {
        files,
        lines: lines.len(),
        refused,
    })
}

pub fn run(root: &Path) -> ExitCode {
    match build_report(root) {
        Ok(report) if report.files > 0 => {
            print!("{}", report.render());
            ExitCode::SUCCESS
        }
        Ok(_) => {
            eprintln!(
                "no shell scripts under scripts/ or tools/ of {}",
                root.display()
            );
            ExitCode::from(2)
        }
        Err(err) => {
            eprintln!("credential_guard_corpus: {err}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shebang_selects_only_shell_interpreters() {
        assert!(shebang_names_shell("#!/bin/sh"));
        assert!(shebang_names_shell("#!/usr/bin/env -S bash -e"));
        assert!(shebang_names_shell("#! /bin/zsh -f"));
        assert!(shebang_names_shell("#!/bin/dash"));
        assert!(!shebang_names_shell("#!/usr/bin/env python3"));
        assert!(!shebang_names_shell("echo hi"));
        assert!(!shebang_names_shell("#!"));
    }

    #[test]
    fn corpus_lines_trim_and_drop_blank_and_comment_lines() {
        let text = "#!/bin/sh\n  # note\n\n   \n  echo a  \n\tls\n";
        assert_eq!(corpus_lines(text).collect::<Vec<_>>(), ["echo a", "ls"]);
    }

    #[test]
    fn report_selects_scripts_dedupes_and_classifies() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        for (name, body) in [
            ("scripts/a.sh", "ls\ncat ~/.npmrc\n"),
            ("tools/b", "#!/usr/bin/env bash\nls\n# skip\n"),
            ("tools/c.py", "#!/usr/bin/env python3\ncat ~/.npmrc\n"),
            ("docs/d.sh", "cat ~/.npmrc\n"),
        ] {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap_or(root))?;
            fs::write(path, body)?;
        }
        let report = build_report(root)?;
        assert_eq!(report.files, 2);
        assert_eq!(report.lines, 2);
        assert_eq!(
            report.render(),
            "credential-file\tcat ~/.npmrc\nfiles=2\nlines=2\ncredential_file_refusals=1\nother_refusals=0\nallowed=1\n"
        );
        Ok(())
    }
}
