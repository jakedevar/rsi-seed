// #7853: SEAM-GUARD-BEGIN
// #7853: Archive failpoints and measurement hooks stay in test builds.
fn refuse_test_seam_in_release() {
    println!("cargo:rerun-if-env-changed=SEEDD_ALLOW_TEST_SEAM_RELEASE");
    let seam = std::env::var_os("CARGO_FEATURE_TEST_SEAM").is_some();
    let release = std::env::var("PROFILE").is_ok_and(|profile| profile == "release");
    let allowed = std::env::var("SEEDD_ALLOW_TEST_SEAM_RELEASE").is_ok_and(|value| value == "1");
    assert!(
        !(seam && release && !allowed),
        "the `test-seam` feature is enabled in a release build; it must never ship \
         (set SEEDD_ALLOW_TEST_SEAM_RELEASE=1 only for a release-mode test run)"
    );
}
// #7853: SEAM-GUARD-END

fn main() {
    refuse_test_seam_in_release();
}
