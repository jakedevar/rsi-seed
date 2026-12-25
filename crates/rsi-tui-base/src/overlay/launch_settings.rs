//! The manager policy presets a launch offers (#4228 slice 4).
//! `rsi::overlay::launch_settings` re-exports them and keeps the settings side.
use rsi_common::harness_manager_presets::ManagerPolicyPreset;

/// Policy presets offered at launch, in cycle order. `Custom` policies stay
/// in the full editor (`:manager policy`).
pub const MANAGER_LAUNCH_PRESETS: [ManagerPolicyPreset; 3] = [
    ManagerPolicyPreset::Observe,
    ManagerPolicyPreset::Execute,
    ManagerPolicyPreset::FullProjectControl,
];

/// Preset a newly planned appointment starts with.
pub const DEFAULT_MANAGER_LAUNCH_PRESET: ManagerPolicyPreset = ManagerPolicyPreset::Execute;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_launch_preset_is_offered() {
        assert!(MANAGER_LAUNCH_PRESETS.contains(&DEFAULT_MANAGER_LAUNCH_PRESET));
    }
}
