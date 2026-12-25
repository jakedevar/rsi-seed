use std::fs;
use std::path::{Path, PathBuf};

use super::*;

const A: &str = "aaaaaaaaaaaaaaaa";

fn unit(profile: &str, package: Option<&str>, hash: &str, layout: Layout) -> Option<ArtifactUnit> {
    Some(ArtifactUnit {
        profile: PathBuf::from(profile),
        package: package.map(str::to_owned),
        hash: hash.to_owned(),
        layout,
    })
}

#[test]
fn unit_hashes_are_read_from_cargo_names() {
    assert_eq!(unit_hash(&format!("librsi_common-{A}.rlib"), true), Some(A));
    assert_eq!(unit_hash(&format!("rsid-{A}"), true), Some(A));
    assert_eq!(unit_hash(&format!("rsid-{A}.d"), true), Some(A));
    assert_eq!(unit_hash(&format!("rsi-lander-{A}"), false), Some(A));
    assert_eq!(unit_hash(&format!("a-b-c-{A}.rmeta"), true), Some(A));
    assert_eq!(
        unit_hash(
            "probe_app-3625d1d30f45c9f5.probe_app.56832c4978e65e4a-cgu.0.rcgu.dwo",
            true
        ),
        Some("3625d1d30f45c9f5")
    );
    for not_a_unit in [
        "rsid",
        "libserde.rlib",
        "deps-0123456789abcde",
        "x-0123456789abcdeg.rlib",
        "x-0123456789ABCDEF.rlib",
        "x-0123456789abcdef0",
        "x-0123456789abcdeé",
    ] {
        assert_eq!(unit_hash(not_a_unit, true), None, "{not_a_unit}");
    }
    assert_eq!(unit_hash(&format!("rsid-{A}.d"), false), None);
    assert!(is_unit_hash(A));
    assert!(!is_unit_hash("aaaaaaaaaaaaaaa"));
    assert!(!is_unit_hash("AAAAAAAAAAAAAAAA"));
}

#[test]
fn build_entries_tell_a_flat_unit_from_a_per_unit_package_directory() {
    assert_eq!(
        classify_build_entry(&format!("rsid-store-{A}")),
        Some(BuildEntry::FlatUnit {
            package: "rsid-store",
            hash: A
        })
    );
    assert_eq!(
        classify_build_entry("rsid-store"),
        Some(BuildEntry::PackageDir("rsid-store"))
    );
    assert_eq!(
        classify_build_entry("probe_app"),
        Some(BuildEntry::PackageDir("probe_app"))
    );
    for neither in ["", ".hidden", "a.b", "x y"] {
        assert_eq!(classify_build_entry(neither), None, "{neither:?}");
    }
    assert!(is_build_script_output("build_script_build"));
    assert!(is_build_script_output(&format!("build_script_build-{A}")));
    assert!(is_build_script_output("build-script-build"));
    assert!(!is_build_script_output(&format!("librsid-{A}.rlib")));
    assert_eq!(
        PROFILE_DIRS,
        [".fingerprint", "build", "deps", "examples", "incremental"]
    );
}

#[test]
fn flat_layout_artifacts_from_a_real_cargo_are_attributed() {
    let t = "/t/target-old/debug";
    for (path, package, hash) in [
        (
            "/t/target-old/debug/deps/libprobe_dep-036d0788499ec267.rlib",
            None,
            "036d0788499ec267",
        ),
        (
            "/t/target-old/debug/deps/probe_app-7f4eb940de7b08c4",
            None,
            "7f4eb940de7b08c4",
        ),
        (
            "/t/target-old/debug/build/probe-app-2018fb177ab2433d/build-script-build",
            Some("probe-app"),
            "2018fb177ab2433d",
        ),
        (
            "/t/target-old/debug/build/probe-app-2018fb177ab2433d/build_script_build-2018fb177ab2433d",
            Some("probe-app"),
            "2018fb177ab2433d",
        ),
        (
            "/t/target-old/debug/build/probe-app-5d90fdd54f6481c8/out",
            Some("probe-app"),
            "5d90fdd54f6481c8",
        ),
        (
            "/t/target-old/debug/.fingerprint/probe-app-5d90fdd54f6481c8",
            Some("probe-app"),
            "5d90fdd54f6481c8",
        ),
        (
            "/t/target-old/debug/examples/demo-0123456789abcdef",
            None,
            "0123456789abcdef",
        ),
    ] {
        assert_eq!(
            artifact_unit(Path::new(path)),
            unit(t, package, hash, Layout::Flat),
            "{path}"
        );
    }
    assert_eq!(
        artifact_unit(Path::new("/t/target-old/debug/probe-app")),
        None
    );
}

#[test]
fn per_unit_layout_artifacts_from_a_real_cargo_are_attributed() {
    let t = "/t/target-new/debug";
    for (path, package, hash) in [
        (
            "/t/target-new/debug/build/probe-dep/c6127dfd9510e7e7/out/libprobe_dep-c6127dfd9510e7e7.rlib",
            "probe-dep",
            "c6127dfd9510e7e7",
        ),
        (
            "/t/target-new/debug/build/probe-app/d5b1d836c83fdde5/out/build_script_build",
            "probe-app",
            "d5b1d836c83fdde5",
        ),
        (
            "/t/target-new/debug/build/probe-app/076e4cb9869ab80a/out",
            "probe-app",
            "076e4cb9869ab80a",
        ),
        (
            "/t/target-new/debug/build/probe-app/bc787a08897c0ed6/out/probe_app-bc787a08897c0ed6",
            "probe-app",
            "bc787a08897c0ed6",
        ),
        (
            "/t/target-new/debug/build/probe-app/8de7171ec75b944e/out/probe_app",
            "probe-app",
            "8de7171ec75b944e",
        ),
        (
            "/t/target-new/debug/build/probe-app/076e4cb9869ab80a",
            "probe-app",
            "076e4cb9869ab80a",
        ),
        (
            "/t/target-new/debug/build/build/076e4cb9869ab80a/out/libbuild-076e4cb9869ab80a.rlib",
            "build",
            "076e4cb9869ab80a",
        ),
        (
            "/t/target-new/debug/build/deps/076e4cb9869ab80a/out/libdeps-076e4cb9869ab80a.rlib",
            "deps",
            "076e4cb9869ab80a",
        ),
    ] {
        assert_eq!(
            artifact_unit(Path::new(path)),
            unit(t, Some(package), hash, Layout::PerUnit),
            "{path}"
        );
    }
    assert_eq!(
        artifact_unit(Path::new("/t/target-new/debug/build/probe-app")),
        None
    );
    assert_eq!(
        artifact_unit(Path::new("/t/target-new/debug/build/probe-app/out")),
        None
    );
}

#[test]
fn a_target_root_that_looks_like_a_unit_does_not_capture_the_artifact() {
    assert_eq!(
        artifact_unit(Path::new(&format!(
            "/srv/build/rsi-build-bc182fe8697ffb8b/debug/deps/librsid-{A}.rlib"
        ))),
        unit(
            "/srv/build/rsi-build-bc182fe8697ffb8b/debug",
            None,
            A,
            Layout::Flat
        )
    );
    assert_eq!(
        artifact_unit(Path::new(&format!(
            "/srv/build/rsi-build-bc182fe8697ffb8b/debug/build/rsid/{A}/out/rsid"
        ))),
        unit(
            "/srv/build/rsi-build-bc182fe8697ffb8b/debug",
            Some("rsid"),
            A,
            Layout::PerUnit
        )
    );
    assert_eq!(
        artifact_unit(Path::new(&format!("build/rsid/{A}/out/rsid"))),
        unit("", Some("rsid"), A, Layout::PerUnit)
    );
}

fn mkdir(path: &Path) {
    fs::create_dir_all(path).expect("directory");
}

#[test]
fn per_unit_directories_are_listed_and_flat_ones_are_not() {
    let root = tempfile::tempdir().expect("tempdir");
    let build = root.path().join("debug/build");
    assert_eq!(
        read_per_unit_dirs(&build).expect("absent build"),
        Vec::new()
    );
    mkdir(&build.join("probe-app/076e4cb9869ab80a/run"));
    mkdir(&build.join("probe-app/2b9cd2b9d7230b85/out"));
    mkdir(&build.join("probe-dep/c6127dfd9510e7e7/fingerprint"));
    mkdir(&build.join(format!("probe-app-{A}/out")));
    mkdir(&build.join("probe-app/not-a-hash"));
    fs::write(build.join("probe-dep/0123456789abcdef"), b"a file").expect("file");
    fs::write(build.join("stray"), b"a file").expect("file");
    #[cfg(unix)]
    std::os::unix::fs::symlink(build.join("probe-app"), build.join("linked")).expect("symlink");

    let units = read_per_unit_dirs(&build).expect("read");

    let found: Vec<(&str, &str)> = units
        .iter()
        .map(|unit| (unit.package.as_str(), unit.hash.as_str()))
        .collect();
    assert_eq!(
        found,
        [
            ("probe-app", "076e4cb9869ab80a"),
            ("probe-app", "2b9cd2b9d7230b85"),
            ("probe-dep", "c6127dfd9510e7e7"),
        ]
    );
    assert_eq!(units[0].path, build.join("probe-app/076e4cb9869ab80a"));
}

#[test]
fn a_flat_profile_has_no_per_unit_units_and_its_compile_output_is_deps() {
    let root = tempfile::tempdir().expect("tempdir");
    let profile = root.path().join("debug");
    mkdir(&profile.join("deps"));
    mkdir(&profile.join(format!(".fingerprint/rsid-{A}")));
    mkdir(&profile.join(format!("build/rsid-{A}/out")));

    assert!(!has_per_unit_units(&profile));
    assert_eq!(
        compile_out_dirs(&profile).expect("read"),
        [profile.join("deps")]
    );
    assert!(is_compile_out_dir(&profile, &profile.join("deps")));
    assert!(!is_compile_out_dir(
        &profile,
        &profile.join(format!("build/rsid-{A}/out"))
    ));
}

#[test]
fn a_per_unit_profile_lists_compile_units_and_skips_build_script_runs() {
    const RUN: &str = "bbbbbbbbbbbbbbbb";
    const DOCTEST: &str = "cccccccccccccccc";
    let root = tempfile::tempdir().expect("tempdir");
    let profile = root.path().join("debug");
    assert!(!has_per_unit_units(&profile));
    mkdir(&profile.join(format!("build/rsid/{DOCTEST}/out")));
    assert!(
        !has_per_unit_units(&profile),
        "a unit without a fingerprint"
    );
    mkdir(&profile.join(format!("build/rsid/{A}/fingerprint")));
    mkdir(&profile.join(format!("build/rsid/{A}/out")));
    mkdir(&profile.join(format!("build/rsid/{RUN}/fingerprint")));
    mkdir(&profile.join(format!("build/rsid/{RUN}/out")));
    mkdir(&profile.join(format!("build/rsid/{RUN}/run")));

    assert!(has_per_unit_units(&profile));
    assert_eq!(
        compile_out_dirs(&profile).expect("read"),
        [
            profile.join(format!("build/rsid/{A}/out")),
            profile.join(format!("build/rsid/{DOCTEST}/out")),
        ]
    );
    assert!(!is_compile_out_dir(
        &profile,
        &profile.join(format!("build/rsid/{RUN}/out"))
    ));
    assert!(!is_compile_out_dir(
        &profile,
        &profile.join(format!("build/rsid/{A}/fingerprint"))
    ));
    assert!(!is_compile_out_dir(
        &root.path().join("release"),
        &profile.join("deps")
    ));
}

#[cfg(unix)]
#[test]
fn a_symlinked_build_directory_is_not_read_as_per_unit_units() {
    let root = tempfile::tempdir().expect("tempdir");
    let elsewhere = root.path().join("elsewhere");
    mkdir(&elsewhere.join(format!("rsid/{A}/fingerprint")));
    mkdir(&elsewhere.join(format!("rsid/{A}/out")));
    let profile = root.path().join("debug");
    mkdir(&profile);
    std::os::unix::fs::symlink(&elsewhere, profile.join("build")).expect("symlink");

    assert!(!has_per_unit_units(&profile));
    assert_eq!(
        compile_out_dirs(&profile).expect("read"),
        Vec::<PathBuf>::new()
    );
}

#[cfg(unix)]
#[test]
fn a_linked_build_directory_lists_no_per_unit_units_7839() {
    let root = tempfile::tempdir().expect("tempdir");
    let other = root.path().join("other-target/debug/build");
    mkdir(&other.join(format!("rsid/{A}/fingerprint")));
    mkdir(&other.join("rsid/bbbbbbbbbbbbbbbb/fingerprint"));
    let profile = root.path().join("target/debug");
    mkdir(&profile);
    std::os::unix::fs::symlink(&other, profile.join("build")).expect("symlink");

    assert_eq!(
        read_per_unit_dirs(&profile.join("build")).expect("read"),
        Vec::new()
    );
    assert_eq!(read_per_unit_dirs(&other).expect("read").len(), 2);
}
