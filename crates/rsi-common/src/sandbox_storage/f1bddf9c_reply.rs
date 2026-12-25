// Frozen fixture (#6134): the opted-in reply (`include_proof_detail: true`) a
// daemon at f1bddf9c emits, with every report section and optional field
// present. `f1bddf9c_reply_decodes_unchanged` re-encodes it through the current
// types byte for byte, which proves it is that emitter's output. Never edit it
// to follow the live contract: a test that stops decoding it is a
// cross-version break.

pub(super) const F1BDDF9C_REPLY: &str = r#"
{
  "version": 2,
  "report": {
    "version": 1,
    "dry_run": false,
    "enabled": true,
    "config": {
      "enabled": true,
      "ttl_secs": 21600,
      "interval_secs": 3600,
      "high_watermark_pct": 85,
      "low_watermark_pct": 75,
      "max_candidates": 64
    },
    "pressure_active_before": true,
    "pressure_active_after": false,
    "filesystem_before": {
      "total_bytes": 1000,
      "available_bytes": 100,
      "used_bytes": 900,
      "used_percent": 90
    },
    "filesystem_after": {
      "total_bytes": 1000,
      "available_bytes": 300,
      "used_bytes": 700,
      "used_percent": 70
    },
    "candidates_considered": 9,
    "eligible_candidates": 2,
    "skip_counts": {
      "fresh_or_invalid_timestamp": 3,
      "live_consumer": 2,
      "target_unrecognized_content": 1,
      "byte_budget": 1
    },
    "would_reclaim_count": 0,
    "would_reclaim_bytes": 0,
    "staged_count": 2,
    "staged_bytes": 200,
    "newly_staged_count": 2,
    "newly_staged_bytes": 200,
    "recovered_count": 1,
    "recovered_bytes": 10,
    "pending_count": 0,
    "pending_bytes": 0,
    "fully_removed_count": 2,
    "reclaimed_bytes": 200,
    "stopped_at_low_watermark": true,
    "candidate_budget_exhausted": false,
    "stop_reason": "low_watermark"
  },
  "candidate_sweep": {
    "cycle_before": 3,
    "cycle_after": 3,
    "cursor_before": {
      "updated_at": "2026-11-06T12:00:00.000000000Z",
      "session_id": "00000000-0000-4000-8000-000000000001"
    },
    "cursor_after": {
      "updated_at": "2026-11-06T12:00:01.000000000Z",
      "session_id": "00000000-0000-4000-8000-000000000002"
    },
    "upper_bound": {
      "updated_at": "2026-11-06T12:00:02.000000000Z",
      "session_id": "00000000-0000-4000-8000-000000000003"
    },
    "page_key_digest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "reserved": true,
    "wrapped": false
  },
  "recovery_sweep": {
    "cycle_before": 7,
    "cycle_after": 8,
    "cursor_before": "ff",
    "cursor_after": "00",
    "reserved": true,
    "wrapped": true,
    "entries_deleted": 12,
    "residual_entries": 4,
    "legacy_migrated": 1,
    "nonprogress_count": 1,
    "intent_sweep": {
      "cycle_before": 7,
      "cycle_after": 7,
      "cursor_before": 41,
      "cursor_after": 42,
      "upper_bound": 48,
      "page_key_digest": "sha256:1111111111111111111111111111111111111111111111111111111111111111",
      "reserved": true,
      "wrapped": false
    },
    "intent_counts": {
      "prepared": 2,
      "staged": 1,
      "deleting": 1,
      "completed": 9,
      "abandoned": 3,
      "stuck": {
        "prepared": 1,
        "staged": 0,
        "deleting": 1,
        "older_than_secs": 3600,
        "oldest_age_secs": 7200,
        "reason": "residual_intent_not_settled"
      }
    }
  },
  "pass_contention": "store_busy",
  "refusals": [
    {
      "session_id": "00000000-0000-4000-8000-0000000000a1",
      "custody_id": "00000000-0000-4000-8000-0000000000b1",
      "reason": "live_consumer",
      "check": "live_consumer:enabled_wake"
    },
    {
      "session_id": "00000000-0000-4000-8000-0000000000a2",
      "custody_id": "00000000-0000-4000-8000-0000000000b2",
      "reason": "target_unrecognized_content",
      "check": "target_entry_unrecognized:lander"
    }
  ],
  "shared_target": {
    "outcome": "live_consumer",
    "check": "process_uses_target:4242",
    "idle_secs": 120,
    "min_idle_secs": 1800,
    "measured_bytes": 4096,
    "measured_truncated": true,
    "reclaimed_bytes": 0,
    "staged_pending": false
  },
  "stray_targets": {
    "total_count": 1,
    "total_measured_bytes": 8192,
    "reclaimed_bytes": 0,
    "entries": [
      {
        "name": "fixture",
        "kind": "detached",
        "session_id": "00000000-0000-4000-8000-0000000000c1",
        "outcome": "unreadable",
        "check": "stray_custody_unproven",
        "process_scan": {
          "refusal": "refused_unprovable_resident",
          "attempts": 1,
          "elapsed_millis": 12,
          "collection_complete": true,
          "blocker_count": 1,
          "blockers_truncated": false,
          "blockers": [
            {
              "pid": 423,
              "name": "loginwindow",
              "name_truncated": false,
              "name_errno": null,
              "platform_binary": true,
              "platform_binary_errno": null,
              "metadata_identity_verified": true,
              "proof": "environment_withheld_or_empty",
              "operation": "env",
              "errno": null
            }
          ]
        },
        "idle_secs": 90000,
        "measured_bytes": 8192,
        "measured_truncated": false,
        "reclaimed_bytes": 0,
        "staged_pending": false
      }
    ]
  },
  "build_targets": {
    "total_count": 3,
    "live_bytes": 1024,
    "reclaimable_bytes": 0,
    "kept_bytes": 23622320128,
    "entries": [
      {
        "name": "rsi-build-0001",
        "state": "kept",
        "reason": "not_provable_safe",
        "unproven_proof": "filesystem_boundary",
        "unproven_detail": "mount_id_unavailable",
        "unproven_path": "/Volumes/build/below",
        "idle_secs": 3600,
        "bytes": 11811160064,
        "bytes_truncated": true,
        "worktree": "/Users/op/.rsi-seed/sandboxes/a"
      },
      {
        "name": "rsi-build-0002",
        "state": "kept",
        "reason": "not_provable_safe",
        "unproven_proof": "recheck_job_inventory",
        "idle_secs": 3600,
        "bytes": 11811160064,
        "job_id": "0b7e7a52-6d8f-4b5e-9a39-2f1f1f1f1f1f"
      },
      {
        "name": "rsi-build-0003",
        "state": "live",
        "reason": "job_running",
        "bytes": 1024
      }
    ]
  },
  "idle_scratch_targets": {
    "reclaimed_bytes": 512,
    "entries": [
      {
        "kind": "compile_probe",
        "name": "compile-probe",
        "outcome": "reclaimed",
        "reason": "idle_past_floor",
        "idle_secs": 7200,
        "min_idle_secs": 3600,
        "measured_bytes": 512,
        "measured_truncated": false,
        "reclaimed_bytes": 512
      },
      {
        "kind": "library_qa",
        "name": "rsi-build-0004",
        "outcome": "fresh",
        "reason": "idle_below_floor",
        "idle_secs": 60,
        "min_idle_secs": 3600,
        "measured_bytes": 2048,
        "measured_truncated": false,
        "reclaimed_bytes": 0
      }
    ]
  },
  "computed_at": "2026-11-06T12:00:03.000000000Z",
  "age_ms": 250
}
"#;

#[cfg(test)]
mod tests {
    use super::super::tests::{decode_wire, deployed_decode, f1bddf9c_reply};
    use super::super::*;

    /// #6134: a report from the baseline emitter decodes, validates and keeps
    /// its meaning: re-encoding it gives the same JSON, and its default
    /// projection still decodes with the deployed 5e6ac480 reader.
    #[test]
    fn f1bddf9c_reply_decodes_unchanged() {
        let reply = f1bddf9c_reply();
        let decoded = decode_wire(reply.clone());
        assert_eq!(serde_json::to_value(&decoded).unwrap(), reply);
        let v2 = decoded.v2().unwrap();
        assert_eq!(
            v2.pass_contention,
            Some(SandboxBuildCacheReclaimPassContentionV2::StoreBusy)
        );
        assert_eq!(
            v2.report.stop_reason,
            SandboxBuildCacheReclaimStopReason::LowWatermark
        );
        let targets = v2.build_targets.as_ref().unwrap();
        assert_eq!(
            targets.entries[0].unproven_detail,
            Some(UnprovenDetail::MountIdUnavailable)
        );
        assert_eq!(
            targets.entries[1].unproven_proof,
            Some(UnprovenProof::RecheckJobInventory)
        );
        assert_eq!(targets.entries[2].state, SandboxBuildTargetState::Live);
        let stray = &v2.stray_targets.as_ref().unwrap().entries[0];
        assert_eq!(stray.kind, SandboxStrayTargetKind::Detached);
        let scan = stray.process_scan.as_ref().unwrap();
        assert_eq!(
            scan.refusal,
            SandboxStrayProcessRefusal::RefusedUnprovableResident
        );
        assert_eq!(
            scan.blockers[0].proof,
            SandboxStrayProcessProof::EnvironmentWithheldOrEmpty
        );
        let idle = &v2.idle_scratch_targets.as_ref().unwrap().entries;
        assert_eq!(idle[1].kind, SandboxIdleScratchKind::LibraryQa);
        assert_eq!(idle[1].outcome, SandboxSharedTargetReclaimOutcome::Fresh);

        let default_reply = serde_json::to_value(decoded.for_reader(false)).unwrap();
        assert!(deployed_decode(default_reply).is_ok());
    }

    /// #6210's `allocation_lock_held` detail reaches only readers that opt in
    /// (each of them decodes a token it does not know as `unknown`); the
    /// default reply leaves it out for the deployed 5e6ac480 reader.
    #[test]
    fn allocation_lock_held_detail_reaches_only_opted_in_readers() {
        let mut reply = f1bddf9c_reply();
        reply["build_targets"]["entries"][0]["unproven_proof"] = serde_json::json!("root_open");
        reply["build_targets"]["entries"][0]["unproven_detail"] =
            serde_json::json!("allocation_lock_held");
        let decoded = decode_wire(reply.clone());
        assert_eq!(serde_json::to_value(&decoded).unwrap(), reply);

        let default_reply = serde_json::to_value(decoded.for_reader(false)).unwrap();
        let entry = &default_reply["build_targets"]["entries"][0];
        assert_eq!(entry["unproven_proof"], "root_open");
        assert!(entry.get("unproven_detail").is_none());
        assert!(deployed_decode(default_reply).is_ok());
    }
}
