use std::sync::OnceLock;

static ENABLED: OnceLock<bool> = OnceLock::new();

#[inline]
pub fn enabled() -> bool {
    *ENABLED.get_or_init(|| {
        // SEEDD_PROFILE or SEED_PROFILE turns profiling on.
        let keys = ["SEEDD_PROFILE", "SEED_PROFILE"];
        for key in keys {
            if let Ok(value) = rsi_common::identity::env_var(key) {
                if !value.is_empty() && value != "0" {
                    return true;
                }
            }
        }
        false
    })
}
