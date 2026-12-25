//! #6888: pinned seam observers the gate host compiles out.
//!
//! The lander's name closure (`test_impact`) reads sources without evaluating
//! platform cfg, so it can pin (#6720) a leaf-crate test that the Linux gate build
//! compiles out: one under `#[cfg(all(test, not(unix)))] mod x { .. }`, or under a
//! `#[cfg(all(test, target_os = "macos"))] mod tests;` declared in another file,
//! child modules included. Its libtest filter selects no test, and the gate
//! refuses it after the build. The gate instead asks the verified tool's claim
//! inventory (`resolve-fix-claims`), which applies the selector's cfg evaluation
//! (the same one the queue's derivation uses), and drops each observer the
//! receipt lists in `host_gated`. A missing tool, a failed probe, a receipt for
//! another candidate or an older receipt without the field drops nothing: the
//! selection is then exactly what it was before.
use std::collections::BTreeSet;

/// The `resolve-fix-claims` arguments that ask about `observers` (`(test,
/// package)`) at `candidate`; `None` when there is nothing to ask.
pub fn probe_args(
    worktree: &str,
    candidate: &str,
    observers: &BTreeSet<(String, String)>,
) -> Option<Vec<String>> {
    if observers.is_empty() {
        return None;
    }
    let names: BTreeSet<&str> = observers.iter().map(|(name, _)| name.as_str()).collect();
    let mut args: Vec<String> = [
        "resolve-fix-claims",
        "--repo",
        worktree,
        "--source",
        candidate,
        "--candidate",
        candidate,
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    for name in names {
        args.extend(["--claim".to_owned(), name.to_owned()]);
    }
    Some(args)
}

#[derive(serde::Deserialize)]
struct Receipt {
    candidate: String,
    #[serde(default)]
    host_gated: Vec<String>,
}

/// Drop from `observers` each one the probe (its exit code and stdout, `None`
/// when no verified tool ran) proves compiled out on the gate host, as the
/// library filter `PACKAGE=test(=NAME)` in the receipt's `host_gated`. Returns
/// the gate-log lines, one per dropped observer, each ending in a newline.
pub fn drop_gated(
    observers: &mut BTreeSet<(String, String)>,
    candidate: &str,
    probe: Option<(Option<i32>, &[u8])>,
) -> String {
    let Some((Some(0), stdout)) = probe else {
        return String::new();
    };
    let gated = match serde_json::from_slice::<Receipt>(stdout) {
        Ok(receipt) if receipt.candidate == candidate => receipt.host_gated,
        _ => return String::new(),
    };
    let mut lines = String::new();
    observers.retain(|(name, package)| {
        let keep = !gated.contains(&format!("{package}=test(={name})"));
        if !keep {
            lines.push_str(&format!(
                "host_gated_observer_dropped={package}={name} reason=compiled-out-on-gate-host\n"
            ));
        }
        keep
    });
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    const CANDIDATE: &str = "0123456789abcdef0123456789abcdef01234567";

    fn observers() -> BTreeSet<(String, String)> {
        [
            (
                "project_files::write::unsupported_tests::refuses",
                "rsid-ops",
            ),
            ("recovery_attestation::tests::legacy::unbound", "rsid-ops"),
            ("project_files::write::tests::writes", "rsid-ops"),
            // The same name in another package, where it is live.
            (
                "project_files::write::unsupported_tests::refuses",
                "rsid-jobs",
            ),
        ]
        .into_iter()
        .map(|(name, package)| (name.to_owned(), package.to_owned()))
        .collect()
    }

    fn receipt(candidate: &str) -> String {
        serde_json::json!({
            "source": candidate,
            "candidate": candidate,
            "filters": ["rsid-ops=test(=project_files::write::tests::writes)"],
            "unresolved": [
                "project_files::write::unsupported_tests::refuses",
                "recovery_attestation::tests::legacy::unbound",
            ],
            "host_gated": [
                "rsid-ops=test(=project_files::write::unsupported_tests::refuses)",
                "rsid-ops=test(=recovery_attestation::tests::legacy::unbound)",
            ],
        })
        .to_string()
    }

    #[test]
    fn probe_asks_each_observer_name_once_at_the_candidate() {
        assert_eq!(probe_args("/w", CANDIDATE, &BTreeSet::new()), None);
        let args = probe_args("/w", CANDIDATE, &observers()).unwrap();
        assert_eq!(
            &args[..7],
            [
                "resolve-fix-claims",
                "--repo",
                "/w",
                "--source",
                CANDIDATE,
                "--candidate",
                CANDIDATE
            ]
        );
        let claims: Vec<&str> = args[7..].iter().map(String::as_str).collect();
        assert_eq!(
            claims,
            [
                "--claim",
                "project_files::write::tests::writes",
                "--claim",
                "project_files::write::unsupported_tests::refuses",
                "--claim",
                "recovery_attestation::tests::legacy::unbound",
            ]
        );
    }

    #[test]
    fn host_gated_observers_are_dropped_and_live_ones_stay_selected() {
        let mut selected = observers();
        let stdout = receipt(CANDIDATE);
        let lines = drop_gated(&mut selected, CANDIDATE, Some((Some(0), stdout.as_bytes())));
        assert_eq!(
            selected,
            BTreeSet::from([
                (
                    "project_files::write::tests::writes".to_owned(),
                    "rsid-ops".to_owned()
                ),
                (
                    "project_files::write::unsupported_tests::refuses".to_owned(),
                    "rsid-jobs".to_owned()
                ),
            ])
        );
        assert_eq!(
            lines,
            "host_gated_observer_dropped=rsid-ops=project_files::write::unsupported_tests::refuses reason=compiled-out-on-gate-host\nhost_gated_observer_dropped=rsid-ops=recovery_attestation::tests::legacy::unbound reason=compiled-out-on-gate-host\n"
        );
    }

    #[test]
    fn any_doubt_about_the_probe_keeps_every_observer() {
        let stdout = receipt(CANDIDATE);
        let other = receipt("fedcba9876543210fedcba9876543210fedcba98");
        let legacy = serde_json::json!({
            "source": CANDIDATE, "candidate": CANDIDATE, "filters": [], "unresolved": [],
        })
        .to_string();
        for probe in [
            None,
            Some((Some(2), stdout.as_bytes())),
            Some((None, stdout.as_bytes())),
            Some((Some(0), b"not json".as_slice())),
            Some((Some(0), other.as_bytes())),
            Some((Some(0), legacy.as_bytes())),
        ] {
            let mut selected = observers();
            assert_eq!(drop_gated(&mut selected, CANDIDATE, probe), "");
            assert_eq!(selected, observers());
        }
    }
}
