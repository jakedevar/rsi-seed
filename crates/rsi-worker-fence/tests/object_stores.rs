#![cfg(target_os = "linux")]
use rsi_common::worker_fs_isolation::{FsAccess, FsGrant, SessionFsPolicy};
use rsi_worker_fence::landlock::{
    LandlockFence, bind_object_store, kernel_abi, reserve_object_stores,
};
use std::fs;
use std::path::Path;

#[test]
fn only_own_objects_and_never_write_or_execute() {
    if kernel_abi().unwrap_or(0) < 3 {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let base = home.join("object-stores");
    assert!(reserve_object_stores(&base));
    let make = |key: &str| {
        let root = home.join(key);
        let objects = base.join(key.repeat(64)).join("repo/objects");
        fs::create_dir_all(&objects).unwrap();
        let bare = objects.parent().unwrap();
        fs::create_dir_all(bare.join("refs/heads")).unwrap();
        for name in ["HEAD", "config", "refs/heads/main"] {
            fs::write(bare.join(name), "private").unwrap();
        }
        fs::create_dir_all(root.join(".git/objects/info")).unwrap();
        fs::write(objects.join("blob"), key).unwrap();
        fs::copy("/usr/bin/true", objects.join("executable")).unwrap();
        assert!(bind_object_store(&root, &objects));
        (root, objects)
    };
    let (a, first) = make("a");
    let (b, second) = make("b");
    let grant = |path: &Path, source: &str| FsGrant {
        path: path.to_owned(),
        access: FsAccess::Rw,
        source: source.into(),
    };
    for (root, own, other) in [(&a, &first, &second), (&b, &second, &first)] {
        assert!(!bind_object_store(root, other));
        fs::write(
            root.join(".git/objects/info/alternates"),
            other.as_os_str().as_encoded_bytes(),
        )
        .unwrap();
        let mut policy = SessionFsPolicy {
            grants: vec![grant(root, "sandbox")],
            ..Default::default()
        };
        let fence = LandlockFence::from_policy(&policy).unwrap();
        fence
            .run_confined(|| {
                fs::write(root.join("ok"), "ok").unwrap();
                assert!(fs::read(own.join("blob")).is_ok());
                assert!(fs::read_dir(own).is_ok());
                let bare = own.parent().unwrap();
                assert_eq!(
                    fs::read_dir(bare).unwrap_err().kind(),
                    std::io::ErrorKind::PermissionDenied
                );
                for name in ["HEAD", "config", "refs/heads/main"] {
                    assert_eq!(
                        fs::read(bare.join(name)).unwrap_err().kind(),
                        std::io::ErrorKind::PermissionDenied
                    );
                }
                assert!(fs::read(other.join("blob")).is_err());
                for path in [own, other] {
                    assert!(fs::write(path.join("new"), "x").is_err());
                    assert!(fs::write(path.join("blob"), "x").is_err());
                    assert!(fs::remove_file(path.join("blob")).is_err());
                    assert!(fs::hard_link(path.join("blob"), root.join("link")).is_err());
                }
            })
            .unwrap();
        let mut command = std::process::Command::new(own.join("executable"));
        for path in [&base, own, other, &home] {
            policy.grants.push(grant(path, "extra"));
            assert!(LandlockFence::from_policy(&policy).is_err());
            policy.grants.pop();
        }
        // Grant the loader so EACCES proves the file itself lacks EXECUTE.
        for path in ["/usr", "/lib64", "/lib"] {
            policy.grants.push(FsGrant {
                access: FsAccess::Ro,
                ..grant(Path::new(path), "system")
            });
        }
        LandlockFence::from_policy(&policy)
            .unwrap()
            .confine_std(&mut command);
        assert_eq!(
            command.output().unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }
}
