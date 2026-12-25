//! Laptop #1051 (hub #7165 follow-up): the hub-side store read of the satellite
//! receipt attestation (`rsi_common::satellite_attestation`).
//!
//! The hub judges an attestation once, when it records the pulled report
//! ([`Store::record_satellite_report`]), and keeps the verdict in the intake row's
//! `outcome_json` (no schema change). What reads it back (the intake that
//! enqueues, and the landing-candidate check) lives in `rsid-jobs`
//! (`satellite::attestation`); both re-check it against the peer's current pin,
//! which only the store can read.

use super::Store;
use crate::error::Result;
use uuid::Uuid;

impl Store {
    /// The installation the operator pinned for `peer_id`'s link, when that peer
    /// is still one the hub acts on for reports (enabled, paired, read and
    /// dispatch enabled, with a declared scope). An accepted attestation counts
    /// only while this is still the installation that attested, so a peer
    /// re-paired or removed since the report was recorded reads as unattested.
    ///
    /// # Errors
    /// A store read failure.
    pub fn satellite_report_peer_pin(&self, peer_id: Uuid) -> Result<Option<Uuid>> {
        Ok(self.report_peer(peer_id)?.map(|(_, pin)| pin))
    }
}

#[cfg(test)]
mod tests {
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    use super::*;

    /// Laptop #1051: the pin an accepted attestation is re-checked against is
    /// the peer's current one, and a peer the hub no longer acts on has none
    /// (re-paired, disabled or never known: unattested).
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn the_peer_pin_is_the_current_one_and_a_disabled_peer_has_none_1051() {
        use rsi_common::satellite::{
            SatellitePeerConfigV1, SatellitePutPeerRequestV1, SatelliteUuidV1,
        };
        let store = Store::open_in_memory().expect("in-memory store");
        let (peer, pin) = (Uuid::new_v4(), Uuid::new_v4());
        store
            .put_satellite_peer(
                &SatellitePutPeerRequestV1 {
                    expected_registry_revision: 1,
                    peer: SatellitePeerConfigV1 {
                        peer_id: SatelliteUuidV1(peer),
                        label: "laptop".into(),
                        expected_installation_id: Some(SatelliteUuidV1(pin)),
                        enabled: true,
                        read_enabled: true,
                        dispatch_enabled: true,
                    },
                    repair_quarantine: false,
                },
                std::path::Path::new("/tmp/satellites"),
            )
            .unwrap();
        store
            .put_satellite_peer_scope_entries(2, peer, &[SatelliteUuidV1(Uuid::new_v4())], &[])
            .unwrap();
        assert_eq!(store.satellite_report_peer_pin(peer).unwrap(), Some(pin));
        assert_eq!(
            store.satellite_report_peer_pin(Uuid::new_v4()).unwrap(),
            None
        );
        // Re-paired: the pin is the new installation, not the one that attested.
        let repaired = Uuid::new_v4();
        store
            .conn
            .execute(
                "UPDATE satellite_peers SET expected_installation_id=?1 WHERE id=?2",
                rusqlite::params![repaired.to_string(), peer.to_string()],
            )
            .unwrap();
        assert_eq!(
            store.satellite_report_peer_pin(peer).unwrap(),
            Some(repaired)
        );
        // Disabled: the hub no longer acts on the peer, so it has no pin.
        store
            .conn
            .execute(
                "UPDATE satellite_peers SET enabled=0, read_enabled=0, launch_enabled=0,
                 dispatch_enabled=0 WHERE id=?1",
                rusqlite::params![peer.to_string()],
            )
            .unwrap();
        assert_eq!(store.satellite_report_peer_pin(peer).unwrap(), None);
    }
}
