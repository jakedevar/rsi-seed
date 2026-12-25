//! Bounded aggregate draw counters for the TUI event loop (#332).
//!
//! Every `mark_dirty*` call records a [`DirtyReason`]; one draw consumes every
//! reason pending since the previous draw. Marks that arrive before the next
//! render opportunity coalesce into that one draw, so `marks >= draws` per
//! reason and `frames <= total marks + animation frames`. The key set is the
//! closed [`DirtyReason`] enum: no payloads, no per-frame log, no per-session
//! identity, memory independent of uptime.

use std::time::Instant;

/// Why the UI asked to be redrawn. A closed set: the metrics key space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirtyReason {
    /// A key press.
    Key,
    /// A mouse event.
    Mouse,
    /// A bracketed paste.
    Paste,
    /// A terminal resize.
    Resize,
    /// A daemon push notification.
    Push,
    /// A poll, fetch or other background result applied on the loop.
    Poll,
    /// A startup / reconnect bootstrap result.
    Bootstrap,
    /// A TTL expiry (notifications, the ESP flash).
    Expiry,
    /// The 1 s defensive repaint tick.
    Defensive,
    /// An internal mark that names no more specific reason.
    Other,
}

impl DirtyReason {
    /// Every reason, in the order snapshots list them.
    pub const ALL: [DirtyReason; 10] = [
        DirtyReason::Key,
        DirtyReason::Mouse,
        DirtyReason::Paste,
        DirtyReason::Resize,
        DirtyReason::Push,
        DirtyReason::Poll,
        DirtyReason::Bootstrap,
        DirtyReason::Expiry,
        DirtyReason::Defensive,
        DirtyReason::Other,
    ];

    /// Stable lowercase name used in the snapshot.
    pub const fn name(self) -> &'static str {
        match self {
            DirtyReason::Key => "key",
            DirtyReason::Mouse => "mouse",
            DirtyReason::Paste => "paste",
            DirtyReason::Resize => "resize",
            DirtyReason::Push => "push",
            DirtyReason::Poll => "poll",
            DirtyReason::Bootstrap => "bootstrap",
            DirtyReason::Expiry => "expiry",
            DirtyReason::Defensive => "defensive",
            DirtyReason::Other => "other",
        }
    }

    const fn index(self) -> usize {
        self as usize
    }
}

const REASONS: usize = DirtyReason::ALL.len();

/// One reason's counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReasonCounts {
    /// `mark_dirty*` calls with this reason.
    pub marks: u64,
    /// Draws that consumed at least one pending mark of this reason.
    pub draws: u64,
}

/// A point-in-time copy of the counters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawStatsSnapshot {
    /// Whole seconds since the counters started.
    pub window_secs: u64,
    /// Completed draws.
    pub frames: u64,
    /// Draws no pending mark asked for: the pacer's animation follow-ups.
    pub animation_frames: u64,
    /// Dirty draws that no `mark_dirty*` call explains (a direct
    /// `needs_redraw = true` write).
    pub unattributed_frames: u64,
    /// `(reason name, counts)` for every reason, in [`DirtyReason::ALL`] order.
    pub by_reason: Vec<(&'static str, ReasonCounts)>,
}

impl DrawStatsSnapshot {
    /// One JSON object, no payloads: what `SEED_DRAW_STATS_FILE` holds.
    pub fn to_json(&self) -> String {
        let reasons: Vec<String> = self
            .by_reason
            .iter()
            .map(|(name, counts)| {
                format!(
                    "\"{name}\":{{\"marks\":{},\"draws\":{}}}",
                    counts.marks, counts.draws
                )
            })
            .collect();
        format!(
            "{{\"window_secs\":{},\"frames\":{},\"animation_frames\":{},\"unattributed_frames\":{},\"by_reason\":{{{}}}}}",
            self.window_secs,
            self.frames,
            self.animation_frames,
            self.unattributed_frames,
            reasons.join(",")
        )
    }
}

/// The live counters. Single-threaded: owned by the event loop's `App`.
#[derive(Debug, Clone)]
pub struct DrawStats {
    started: Instant,
    counts: [ReasonCounts; REASONS],
    /// Reasons marked since the last draw, one bit per [`DirtyReason`].
    pending: u16,
    frames: u64,
    animation_frames: u64,
    unattributed_frames: u64,
}

impl Default for DrawStats {
    fn default() -> Self {
        Self::new()
    }
}

impl DrawStats {
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
            counts: [ReasonCounts::default(); REASONS],
            pending: 0,
            frames: 0,
            animation_frames: 0,
            unattributed_frames: 0,
        }
    }

    /// Record one `mark_dirty*` call.
    pub fn mark(&mut self, reason: DirtyReason) {
        let counts = &mut self.counts[reason.index()];
        counts.marks = counts.marks.saturating_add(1);
        self.pending |= 1 << reason.index();
    }

    /// Record one completed draw. `was_dirty` is `needs_redraw` before the
    /// draw: false means the pacer drew for an animation follow-up. Consumes
    /// every pending reason, so marks that coalesced before this draw count as
    /// one draw per distinct reason.
    pub fn record_draw(&mut self, was_dirty: bool) {
        self.frames = self.frames.saturating_add(1);
        let pending = std::mem::take(&mut self.pending);
        if pending == 0 {
            if was_dirty {
                self.unattributed_frames = self.unattributed_frames.saturating_add(1);
            } else {
                self.animation_frames = self.animation_frames.saturating_add(1);
            }
            return;
        }
        for reason in DirtyReason::ALL {
            if pending & (1 << reason.index()) != 0 {
                let counts = &mut self.counts[reason.index()];
                counts.draws = counts.draws.saturating_add(1);
            }
        }
    }

    pub fn snapshot(&self) -> DrawStatsSnapshot {
        DrawStatsSnapshot {
            window_secs: self.started.elapsed().as_secs(),
            frames: self.frames,
            animation_frames: self.animation_frames,
            unattributed_frames: self.unattributed_frames,
            by_reason: DirtyReason::ALL
                .iter()
                .map(|reason| (reason.name(), self.counts[reason.index()]))
                .collect(),
        }
    }
}

/// Write `snapshot` to `path` atomically (temp file in the same directory, then
/// rename), for scripts that observe a headless run. Best effort: a failure is
/// ignored so diagnostics never affect the UI.
///
/// Each call asks the old harness's property again
/// ([`write_snapshot_file_beside`]), so a path that became its property after
/// the start is not written.
pub fn write_snapshot_file(path: &std::path::Path, snapshot: &DrawStatsSnapshot) {
    write_snapshot_file_beside(path, snapshot, rsi_common::identity::old_harness_property());
}

/// [`write_snapshot_file`] against an explicit old-harness `property`.
///
/// Writes nothing, and says nothing, when `path` or its `<name>.tmp` is, lies
/// inside or holds property of the old harness, checked before the write and
/// again before the rename. A symlink at `<name>.tmp` is refused and left in
/// place (nothing is removed). The temp file is created with `create_new`
/// (`O_CREAT|O_EXCL`), which never opens through a link. A plain file left at
/// `<name>.tmp` by an earlier run is removed first. A refusal after the write
/// removes the temp file this call created, and only if it is still that file
/// (a plain file, same device and inode, not old-harness property); where
/// there is no device and inode to compare (not unix) nothing is removed.
pub fn write_snapshot_file_beside(
    path: &std::path::Path,
    snapshot: &DrawStatsSnapshot,
    property: &rsi_common::identity::old_harness::Property,
) {
    write_snapshot_after(path, snapshot, property, || {});
}

/// The write of [`write_snapshot_file_beside`]; `after_write` runs once the temp
/// file is written and closed, before the second check (a seam for tests that
/// change the tree at that moment).
fn write_snapshot_after(
    path: &std::path::Path,
    snapshot: &DrawStatsSnapshot,
    property: &rsi_common::identity::old_harness::Property,
    after_write: impl FnOnce(),
) {
    use std::io::Write;
    let Some(name) = path.file_name() else {
        return;
    };
    let mut tmp_name = name.to_os_string();
    tmp_name.push(".tmp");
    let tmp = path.with_file_name(tmp_name);
    if snapshot_refused(path, &tmp, property) || !clear_stale_tmp(&tmp) {
        return;
    }
    let Ok(mut file) = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
    else {
        return;
    };
    if file.write_all(snapshot.to_json().as_bytes()).is_err() {
        return;
    }
    let created = file.metadata().ok();
    drop(file);
    after_write();
    if snapshot_refused(path, &tmp, property) {
        remove_own_tmp(&tmp, created.as_ref(), property);
        return;
    }
    let _ = std::fs::rename(&tmp, path);
}

/// After a refusal past the write, removes the temp file this call created, and
/// only that: `tmp` must be neither old-harness property nor a symlink, and it
/// must still be the very file `create_new` made (same device and inode as
/// `created`). Anything else at `tmp` is left alone.
#[cfg(unix)]
fn remove_own_tmp(
    tmp: &std::path::Path,
    created: Option<&std::fs::Metadata>,
    property: &rsi_common::identity::old_harness::Property,
) {
    use std::os::unix::fs::MetadataExt;
    let Some(created) = created else {
        return;
    };
    let Ok(absolute) = std::path::absolute(tmp) else {
        return;
    };
    if property.overlaps(&absolute).is_some() {
        return;
    }
    let Ok(now) = tmp.symlink_metadata() else {
        return;
    };
    if !now.file_type().is_file() {
        return;
    }
    if (now.dev(), now.ino()) != (created.dev(), created.ino()) {
        return;
    }
    let _ = std::fs::remove_file(tmp);
}

/// Without a device and inode to compare, "still the file this call created"
/// cannot be proved, so nothing is removed. The temp file stays; the next call's
/// [`clear_stale_tmp`] removes a plain file left there.
#[cfg(not(unix))]
fn remove_own_tmp(
    _tmp: &std::path::Path,
    _created: Option<&std::fs::Metadata>,
    _property: &rsi_common::identity::old_harness::Property,
) {
}

/// Whether `path` or `tmp` is old-harness property, or `tmp` is a symlink.
fn snapshot_refused(
    path: &std::path::Path,
    tmp: &std::path::Path,
    property: &rsi_common::identity::old_harness::Property,
) -> bool {
    let (Ok(path_absolute), Ok(tmp_absolute)) =
        (std::path::absolute(path), std::path::absolute(tmp))
    else {
        return true;
    };
    if property.overlaps(&path_absolute).is_some() || property.overlaps(&tmp_absolute).is_some() {
        return true;
    }
    tmp.symlink_metadata()
        .is_ok_and(|meta| meta.file_type().is_symlink())
}

/// Removes a plain file left at `tmp`; `true` when nothing is left there.
/// Anything that is not a regular file (a symlink, a FIFO, a socket, a
/// directory) is left alone and answers `false`.
fn clear_stale_tmp(tmp: &std::path::Path) -> bool {
    match tmp.symlink_metadata() {
        Err(_) => true,
        Ok(meta) if !meta.file_type().is_file() => false,
        Ok(_) => std::fs::remove_file(tmp).is_ok(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts(stats: &DrawStats, reason: DirtyReason) -> ReasonCounts {
        stats.counts[reason.index()]
    }

    #[test]
    fn marks_before_one_draw_coalesce_into_one_frame_per_reason() {
        let mut stats = DrawStats::new();
        for _ in 0..50 {
            stats.mark(DirtyReason::Push);
        }
        for _ in 0..3 {
            stats.mark(DirtyReason::Key);
        }
        stats.record_draw(true);
        let snap = stats.snapshot();
        assert_eq!(snap.frames, 1, "53 marks, one render opportunity, one draw");
        assert_eq!(
            counts(&stats, DirtyReason::Push),
            ReasonCounts {
                marks: 50,
                draws: 1
            }
        );
        assert_eq!(
            counts(&stats, DirtyReason::Key),
            ReasonCounts { marks: 3, draws: 1 }
        );
        assert_eq!(snap.unattributed_frames, 0);
        assert_eq!(snap.animation_frames, 0);
    }

    #[test]
    fn a_draw_consumes_the_pending_reasons_so_the_next_draw_starts_clean() {
        let mut stats = DrawStats::new();
        stats.mark(DirtyReason::Resize);
        stats.record_draw(true);
        stats.mark(DirtyReason::Defensive);
        stats.record_draw(true);
        assert_eq!(
            counts(&stats, DirtyReason::Resize),
            ReasonCounts { marks: 1, draws: 1 }
        );
        assert_eq!(
            counts(&stats, DirtyReason::Defensive),
            ReasonCounts { marks: 1, draws: 1 }
        );
        assert_eq!(stats.snapshot().frames, 2);
    }

    #[test]
    fn a_draw_without_a_mark_is_animation_or_unattributed() {
        let mut stats = DrawStats::new();
        stats.record_draw(false);
        stats.record_draw(false);
        stats.record_draw(true);
        let snap = stats.snapshot();
        assert_eq!(snap.frames, 3);
        assert_eq!(snap.animation_frames, 2, "pacer follow-ups");
        assert_eq!(snap.unattributed_frames, 1, "dirty with no recorded mark");
        assert!(
            snap.by_reason
                .iter()
                .all(|(_, c)| c.marks == 0 && c.draws == 0)
        );
    }

    #[test]
    fn snapshot_key_set_is_the_closed_reason_enum() {
        let snap = DrawStats::new().snapshot();
        let names: Vec<&str> = snap.by_reason.iter().map(|(n, _)| *n).collect();
        assert_eq!(
            names,
            [
                "key",
                "mouse",
                "paste",
                "resize",
                "push",
                "poll",
                "bootstrap",
                "expiry",
                "defensive",
                "other"
            ]
        );
        let json: serde_json::Value = serde_json::from_str(&snap.to_json()).unwrap();
        assert_eq!(json["by_reason"]["defensive"]["marks"], 0);
        assert_eq!(json["frames"], 0);
    }

    #[test]
    fn snapshot_file_is_replaced_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("draws.json");
        let mut stats = DrawStats::new();
        stats.mark(DirtyReason::Key);
        stats.record_draw(true);
        write_snapshot_file(&path, &stats.snapshot());
        stats.record_draw(false);
        write_snapshot_file(&path, &stats.snapshot());
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(json["frames"], 2);
        assert!(!dir.path().join("draws.json.tmp").exists());
    }

    fn scratch(prefix: &str) -> tempfile::TempDir {
        tempfile::Builder::new().prefix(prefix).tempdir().unwrap()
    }

    /// No roots, and the platform temp dir is not an old home even when this
    /// test job runs inside an old harness sandbox (the same take-off
    /// `old_harness_property` makes for a test build).
    fn no_property() -> rsi_common::identity::old_harness::Property {
        rsi_common::identity::old_harness::Property::none()
            .without_what_holds(&[std::env::temp_dir()])
    }

    fn frames_in(path: &std::path::Path) -> u64 {
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        json["frames"].as_u64().unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn a_tmp_symlink_into_the_old_home_is_not_followed() {
        let old_home = scratch("seed-old-home-");
        let work = scratch("seed-draw-work-");
        let victim = old_home.path().join("victim.json");
        let path = work.path().join("draws.json");
        let tmp = work.path().join("draws.json.tmp");
        std::os::unix::fs::symlink(&victim, &tmp).unwrap();
        let mut stats = DrawStats::new();
        stats.record_draw(true);

        let old = no_property().with_root(old_home.path());
        write_snapshot_file_beside(&path, &stats.snapshot(), &old);

        assert!(!victim.exists(), "nothing is written through the link");
        assert!(!path.exists(), "nothing is renamed into place");
        assert!(tmp.symlink_metadata().unwrap().file_type().is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn a_tmp_symlink_is_refused_even_when_its_target_is_not_old_property() {
        let elsewhere = scratch("seed-draw-elsewhere-");
        let work = scratch("seed-draw-work-");
        let victim = elsewhere.path().join("victim.json");
        std::fs::write(&victim, "kept").unwrap();
        let path = work.path().join("draws.json");
        let tmp = work.path().join("draws.json.tmp");
        std::os::unix::fs::symlink(&victim, &tmp).unwrap();
        let mut stats = DrawStats::new();
        stats.record_draw(true);

        write_snapshot_file_beside(&path, &stats.snapshot(), &no_property());

        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "kept");
        assert!(!path.exists());
        assert!(tmp.symlink_metadata().unwrap().file_type().is_symlink());
    }

    #[test]
    fn a_plain_stale_tmp_is_replaced_and_the_write_goes_through() {
        let work = scratch("seed-draw-work-");
        let path = work.path().join("draws.json");
        std::fs::write(work.path().join("draws.json.tmp"), "stale").unwrap();
        let mut stats = DrawStats::new();
        stats.record_draw(true);

        write_snapshot_file_beside(&path, &stats.snapshot(), &no_property());

        assert_eq!(frames_in(&path), 1);
        assert!(!work.path().join("draws.json.tmp").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_socket_or_directory_at_tmp_is_never_unlinked_and_nothing_is_written() {
        use std::os::unix::fs::FileTypeExt;
        let work = crate::test_support::socket_tempdir().unwrap();
        let path = work.path().join("draws.json");
        let tmp = work.path().join("draws.json.tmp");
        let socket = std::os::unix::net::UnixListener::bind(&tmp).unwrap();

        write_snapshot_file_beside(&path, &stats_with_a_frame().snapshot(), &no_property());

        assert!(tmp.symlink_metadata().unwrap().file_type().is_socket());
        assert!(!path.exists(), "nothing is renamed into place");
        drop(socket);
        std::fs::remove_file(&tmp).unwrap();

        std::fs::create_dir(&tmp).unwrap();
        write_snapshot_file_beside(&path, &stats_with_a_frame().snapshot(), &no_property());
        assert!(tmp.is_dir(), "the directory is still there");
        assert!(!path.exists());

        std::fs::remove_dir(&tmp).unwrap();
        write_snapshot_file_beside(&path, &stats_with_a_frame().snapshot(), &no_property());
        assert_eq!(
            frames_in(&path),
            1,
            "with nothing at the temporary name the same call writes here: what refused was the socket and the directory, not the property list"
        );
        assert!(!tmp.exists());
    }

    #[test]
    fn a_path_that_becomes_old_property_after_the_start_is_refused_at_write_time() {
        let work = scratch("seed-draw-work-");
        let path = work.path().join("draws.json");
        let mut stats = DrawStats::new();
        stats.record_draw(true);
        write_snapshot_file_beside(&path, &stats.snapshot(), &no_property());
        assert_eq!(frames_in(&path), 1);

        stats.record_draw(true);
        let later = no_property().with_root(work.path());
        write_snapshot_file_beside(&path, &stats.snapshot(), &later);

        assert_eq!(frames_in(&path), 1, "the second snapshot is not written");
        assert!(!work.path().join("draws.json.tmp").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_swapped_for_a_link_into_the_old_home_is_refused_at_write_time() {
        let old_home = scratch("seed-old-home-");
        let work = scratch("seed-draw-work-");
        let live = work.path().join("live");
        std::fs::create_dir(&live).unwrap();
        let path = live.join("draws.json");
        let mut stats = DrawStats::new();
        stats.record_draw(true);
        let old = no_property().with_root(old_home.path());
        write_snapshot_file_beside(&path, &stats.snapshot(), &old);
        assert_eq!(frames_in(&path), 1);

        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&live).unwrap();
        std::os::unix::fs::symlink(old_home.path(), &live).unwrap();
        stats.record_draw(true);
        write_snapshot_file_beside(&path, &stats.snapshot(), &old);

        let entries = std::fs::read_dir(old_home.path()).unwrap().count();
        assert_eq!(entries, 0, "nothing is written into the old home");
    }

    #[cfg(unix)]
    fn stats_with_a_frame() -> DrawStats {
        let mut stats = DrawStats::new();
        stats.record_draw(true);
        stats
    }

    #[cfg(unix)]
    #[test]
    fn a_refusal_after_the_write_removes_the_temp_file_it_created() {
        let old_home = scratch("seed-old-home-");
        let work = scratch("seed-draw-work-");
        let path = work.path().join("draws.json");
        let tmp = work.path().join("draws.json.tmp");
        let target = old_home.path().join("their.json");
        std::fs::write(&target, "theirs").unwrap();
        let old = no_property().with_root(old_home.path());

        // The final path becomes a link into the old home once the temp is
        // written; the temp itself is still our plain file.
        write_snapshot_after(&path, &stats_with_a_frame().snapshot(), &old, || {
            assert!(tmp.exists(), "the temp file was written");
            std::os::unix::fs::symlink(&target, &path).unwrap();
        });

        assert!(!tmp.exists(), "our own temp file is removed");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "theirs");
        assert!(path.symlink_metadata().unwrap().file_type().is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn a_temp_file_swapped_for_a_link_after_the_write_is_left_in_place() {
        let elsewhere = scratch("seed-draw-elsewhere-");
        let work = scratch("seed-draw-work-");
        let victim = elsewhere.path().join("victim.json");
        std::fs::write(&victim, "kept").unwrap();
        let path = work.path().join("draws.json");
        let tmp = work.path().join("draws.json.tmp");

        write_snapshot_after(
            &path,
            &stats_with_a_frame().snapshot(),
            &no_property(),
            || {
                std::fs::remove_file(&tmp).unwrap();
                std::os::unix::fs::symlink(&victim, &tmp).unwrap();
            },
        );

        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "kept");
        assert!(tmp.symlink_metadata().unwrap().file_type().is_symlink());
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_temp_path_that_is_another_file_after_the_write_is_left_in_place() {
        let old_home = scratch("seed-old-home-");
        let work = scratch("seed-draw-work-");
        let path = work.path().join("draws.json");
        let tmp = work.path().join("draws.json.tmp");
        let other = work.path().join("other.json");
        let theirs = old_home.path().join("their.json");
        std::fs::write(&theirs, "theirs").unwrap();
        std::fs::write(&other, "not ours").unwrap();
        let old = no_property().with_root(old_home.path());

        write_snapshot_after(&path, &stats_with_a_frame().snapshot(), &old, || {
            std::fs::rename(&other, &tmp).unwrap();
            std::os::unix::fs::symlink(&theirs, &path).unwrap();
        });

        assert_eq!(std::fs::read_to_string(&tmp).unwrap(), "not ours");
    }

    #[cfg(unix)]
    #[test]
    fn a_temp_path_that_became_old_property_after_the_write_is_left_in_place() {
        let old_home = scratch("seed-old-home-");
        let work = scratch("seed-draw-work-");
        let live = work.path().join("live");
        std::fs::create_dir(&live).unwrap();
        let path = live.join("draws.json");
        let tmp = live.join("draws.json.tmp");
        let theirs = old_home.path().join("draws.json.tmp");
        std::fs::write(&theirs, "theirs").unwrap();
        let old = no_property().with_root(old_home.path());

        // The directory is swapped for a link into the old home once the temp
        // is written: the temp path now names the old harness's own file.
        write_snapshot_after(&path, &stats_with_a_frame().snapshot(), &old, || {
            std::fs::remove_file(&tmp).unwrap();
            std::fs::remove_dir(&live).unwrap();
            std::os::unix::fs::symlink(old_home.path(), &live).unwrap();
        });

        assert_eq!(std::fs::read_to_string(&theirs).unwrap(), "theirs");
        assert_eq!(std::fs::read_dir(old_home.path()).unwrap().count(), 1);
    }
}
