//! Explicit bounded result shape for delegated storage diagnostics (#6038).

use super::{
    OPERATOR_METHOD_NOT_DELEGABLE, OPERATOR_RESULT_MAX_BYTES, OperatorCallResultV1,
    STORAGE_CONTROL_OPERATOR_METHODS,
};
use crate::sandbox_storage::SandboxBuildCacheReclaimReportWire;
use serde_json::{Value, json};

const INVALID_RESULT: &str = "manager_v2_operator_result_invalid";

impl OperatorCallResultV1 {
    /// Explicit delegated storage projection (#6038). Keep the full computation's
    /// counters and sweep evidence, but share the receipt's byte budget among
    /// ordered prefixes of its diagnostic lists. Never changes reclaim inputs.
    pub fn storage_projection(
        method: &str,
        report: SandboxBuildCacheReclaimReportWire,
    ) -> Result<Self, &'static str> {
        const MAX_SAMPLES_PER_LIST: usize = 16;
        if !STORAGE_CONTROL_OPERATOR_METHODS.contains(&method) {
            return Err(OPERATOR_METHOD_NOT_DELEGABLE);
        }
        let refusal_count: u64 = report
            .report()
            .skip_counts
            .values()
            .map(|n| u64::from(*n))
            .sum();
        let mut projection = serde_json::to_value(report).map_err(|_| INVALID_RESULT)?;
        projection["projection_version"] = json!(1);
        projection["sampling"] = json!({});
        // The full wire omits an empty refusal sample even when skip counters
        // are nonzero. Still expose its omitted count in the delegated projection.
        if projection.get("refusals").is_none() {
            projection["refusals"] = json!([]);
        }
        let mut lists = Vec::new();
        for (name, pointer, byte_key) in [
            ("build_targets", "/build_targets/entries", "bytes"),
            ("stray_targets", "/stray_targets/entries", "measured_bytes"),
            (
                "idle_scratch_targets",
                "/idle_scratch_targets/entries",
                "measured_bytes",
            ),
            ("refusals", "/refusals", ""),
        ] {
            let Some(value) = projection.pointer_mut(pointer) else {
                continue;
            };
            let Some(entries) = value.as_array_mut() else {
                continue;
            };
            let mut entries = std::mem::take(entries);
            if !byte_key.is_empty() {
                // A deterministic largest-first prefix of the same candidates the
                // underlying pass reports, including kept and live entries.
                entries.sort_by(|a, b| {
                    b[byte_key]
                        .as_u64()
                        .unwrap_or(0)
                        .cmp(&a[byte_key].as_u64().unwrap_or(0))
                        .then_with(|| a["name"].as_str().cmp(&b["name"].as_str()))
                });
            }
            for entry in &mut entries {
                // The delegated compact entries identify targets by allocation
                // name; full paths and per-process diagnostics stay operator-side.
                if let Some(object) = entry.as_object_mut() {
                    object.remove("worktree");
                    object.remove("process_scan");
                }
            }
            let available_count = entries.len() as u64;
            let total_count = if name == "refusals" {
                refusal_count.max(available_count)
            } else {
                projection[name]["total_count"]
                    .as_u64()
                    .unwrap_or(available_count)
            };
            projection["sampling"][name] = json!({
                "total_count": total_count,
                "available_count": available_count,
                "returned_count": 0,
                "omitted_count": total_count,
                "truncated": total_count > 0,
            });
            lists.push((name, pointer, entries));
        }
        let mut result = OperatorCallResultV1::Scalar {
            method: method.into(),
            result: projection,
        };
        // Fixed totals must fit on their own. The general refuse-never-truncate
        // validator is unchanged, including for every other delegated method.
        result.validate()?;
        for index in 0..MAX_SAMPLES_PER_LIST {
            for (name, pointer, entries) in &mut lists {
                let Some(entry) = entries.get(index) else {
                    continue;
                };
                let OperatorCallResultV1::Scalar {
                    result: projection, ..
                } = &mut result
                else {
                    unreachable!()
                };
                let list = projection
                    .pointer_mut(pointer)
                    .and_then(Value::as_array_mut)
                    .expect("known storage list");
                // If its previous entry did not fit, retain a prefix rather than
                // letting smaller later entries hide the largest candidate.
                if list.len() != index {
                    continue;
                }
                list.push(entry.clone());
                update_storage_sampling(projection, name, index + 1);
                if serde_json::to_vec(&result)
                    .map_err(|_| INVALID_RESULT)?
                    .len()
                    > OPERATOR_RESULT_MAX_BYTES
                {
                    let OperatorCallResultV1::Scalar {
                        result: projection, ..
                    } = &mut result
                    else {
                        unreachable!()
                    };
                    projection
                        .pointer_mut(pointer)
                        .and_then(Value::as_array_mut)
                        .expect("known storage list")
                        .pop();
                    update_storage_sampling(projection, name, index);
                }
            }
        }
        result.validate()?;
        Ok(result)
    }
}

fn update_storage_sampling(projection: &mut Value, name: &str, returned: usize) {
    let sampling = &mut projection["sampling"][name];
    let omitted = sampling["total_count"]
        .as_u64()
        .unwrap_or(0)
        .saturating_sub(returned as u64);
    sampling["returned_count"] = json!(returned);
    sampling["omitted_count"] = json!(omitted);
    sampling["truncated"] = json!(omitted > 0);
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::sandbox_storage::*;
    use uuid::Uuid;

    fn report() -> SandboxBuildCacheReclaimReportWire {
        let targets = SandboxBuildTargetsV1 {
            total_count: 320,
            live_bytes: 123456,
            reclaimable_bytes: 234567,
            kept_bytes: 345678,
            entries: (0..64)
                .map(|i| SandboxBuildTargetV1 {
                    name: format!("target-{i:04}"),
                    state: SandboxBuildTargetState::Kept,
                    reason: if i % 2 == 0 {
                        "dirty_git_worktree"
                    } else {
                        "unpublished_git_history"
                    }
                    .into(),
                    unproven_proof: None,
                    unproven_detail: None,
                    unproven_path: None,
                    idle_secs: Some(99999),
                    bytes: Some(i * 4096),
                    bytes_truncated: false,
                    worktree: Some(format!("/{}", "owner/".repeat(600))),
                    job_id: None,
                })
                .collect(),
        };
        let filesystem = json!({
            "total_bytes": 100, "available_bytes": 10, "used_bytes": 90, "used_percent": 90,
        });
        serde_json::from_value::<SandboxBuildCacheReclaimReportWire>(json!({
            "version": 2,
            "report": {
                "version": 1, "dry_run": true, "enabled": true,
                "config": {
                    "enabled": true, "ttl_secs": 21600, "interval_secs": 3600,
                    "high_watermark_pct": 85, "low_watermark_pct": 75, "max_candidates": 320,
                },
                "pressure_active_before": true, "pressure_active_after": true,
                "filesystem_before": filesystem, "filesystem_after": filesystem,
                "candidates_considered": 320, "eligible_candidates": 80,
                "skip_counts": {"live_consumer": 80, "target_absent": 160},
                "would_reclaim_count": 0, "would_reclaim_bytes": 0,
                "staged_count": 0, "staged_bytes": 0,
                "newly_staged_count": 0, "newly_staged_bytes": 0,
                "recovered_count": 0, "recovered_bytes": 0,
                "pending_count": 0, "pending_bytes": 0,
                "fully_removed_count": 0, "reclaimed_bytes": 0,
                "stopped_at_low_watermark": false, "candidate_budget_exhausted": false,
                "stop_reason": "all_refused",
            },
            "candidate_sweep": {
                "cycle_before": 0, "cycle_after": 0, "cursor_before": null,
                "cursor_after": null, "upper_bound": null,
                "page_key_digest": format!("sha256:{}", "0".repeat(64)),
                "reserved": false, "wrapped": false,
            },
            "recovery_sweep": SandboxTargetRecoverySweepV2::default(),
            "pass_contention": null,
            "build_targets": targets,
            "refusals": (0..80).map(|_| SandboxBuildCacheReclaimRefusalV2 {
                session_id: Uuid::new_v4(), custody_id: Uuid::new_v4(),
                reason: SandboxBuildCacheReclaimSkipReason::LiveConsumer,
                check: "held_by_consumer".into(),
            }).collect::<Vec<_>>(),
        }))
        .unwrap()
        .validate_wire()
        .unwrap()
    }

    #[test]
    fn storage_projection_budgets_escaped_entries_and_preserves_ordered_prefixes() {
        let mut wire = report();
        let SandboxBuildCacheReclaimReportWire::V2(report) = &mut wire else {
            unreachable!()
        };
        for entry in &mut report.build_targets.as_mut().unwrap().entries {
            entry.name = format!("{}{}", "\u{1}".repeat(240), entry.name);
        }
        report.stray_targets = Some(SandboxStrayTargetsV1 {
            total_count: 320,
            total_measured_bytes: 987654321,
            reclaimed_bytes: 0,
            entries: (0..64)
                .map(|i| SandboxStrayTargetV1 {
                    name: format!("{}-{i:03}", "\u{2}".repeat(240)),
                    kind: SandboxStrayTargetKind::Detached,
                    session_id: Some(Uuid::new_v4().to_string()),
                    outcome: SandboxSharedTargetReclaimOutcome::WouldReclaim,
                    check: None,
                    process_scan: None,
                    idle_secs: Some(99999),
                    measured_bytes: i * 4096,
                    measured_truncated: false,
                    reclaimed_bytes: 0,
                    staged_pending: false,
                })
                .collect(),
            incomplete_count: 0,
        });
        wire.clone().validate_wire().unwrap();
        let result =
            OperatorCallResultV1::storage_projection("RunSandboxBuildCacheReclaim", wire).unwrap();
        result.validate().unwrap();
        let OperatorCallResultV1::Scalar { result, .. } = result else {
            unreachable!()
        };
        assert_eq!(result["stray_targets"]["total_measured_bytes"], 987654321);
        for (name, key) in [
            ("build_targets", "bytes"),
            ("stray_targets", "measured_bytes"),
        ] {
            let entries = result[name]["entries"].as_array().unwrap();
            assert!(!entries.is_empty());
            // Byte budget, rather than only a row bound, must stop this sample.
            assert!(entries.len() < 16);
            assert!(
                entries
                    .windows(2)
                    .all(|pair| pair[0][key].as_u64() >= pair[1][key].as_u64())
            );
            assert_eq!(
                result["sampling"][name]["omitted_count"],
                320 - entries.len()
            );
            assert_eq!(result["sampling"][name]["truncated"], true);
        }
    }

    #[test]
    fn storage_projection_counts_skips_without_samples_and_stays_storage_only() {
        let mut wire = report();
        let SandboxBuildCacheReclaimReportWire::V2(report) = &mut wire else {
            unreachable!()
        };
        report.refusals.clear();
        report.build_targets.as_mut().unwrap().entries.clear();
        assert_eq!(
            OperatorCallResultV1::storage_projection("ListSessions", wire.clone()),
            Err(OPERATOR_METHOD_NOT_DELEGABLE),
        );
        let result =
            OperatorCallResultV1::storage_projection("GetSandboxStorageStatus", wire).unwrap();
        result.validate().unwrap();
        let OperatorCallResultV1::Scalar { result, .. } = result else {
            unreachable!()
        };
        assert_eq!(result["sampling"]["refusals"]["omitted_count"], 240);
        assert_eq!(result["sampling"]["refusals"]["returned_count"], 0);
        assert_eq!(result["sampling"]["build_targets"]["omitted_count"], 320);
        assert_eq!(
            result["report"]["skip_counts"],
            json!({"live_consumer": 80, "target_absent": 160})
        );
    }
}
