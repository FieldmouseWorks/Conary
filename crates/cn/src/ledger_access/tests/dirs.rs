use super::*;

#[test]
fn unshared_directories_are_closed_without_acls() {
    let (_root, dir, _) = ledger();
    permissions(dir.join("cache"), 0o700);
    let top_x = dir.join("x");
    let top_y = top_x.join("y");
    std::fs::create_dir_all(&top_y).unwrap();
    permissions(&top_x, 0o755);
    std::fs::write(top_y.join("f"), "data").unwrap();
    let train = dir.join("train");
    let sub = train.join("sub");
    let nested = sub.join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    permissions(&train, 0o755);
    permissions(&sub, 0o755);
    std::fs::write(nested.join("f"), "data").unwrap();

    run(&dir);

    assert_eq!(mode(&top_x), 0o700, "top-level unshared dir closed");
    assert_eq!(mode(&sub), 0o700, "subdir inside train closed");
    assert_eq!(mode(&train), 0o755, "train itself stays shared");
    assert_eq!(mode(&dir.join("cache")), 0o700, "cache stays 0700");
}

#[test]
fn all_conary_writable_and_private_dirs_follow_declared_layout() {
    let (_root, dir, _) = ledger();
    for d in conary_core::layout::WRITABLE_DIRS {
        let p = dir.join(d);
        if !p.exists() {
            std::fs::create_dir(&p).unwrap();
        }
        permissions(&p, 0o755);
        let child = p.join("item");
        std::fs::write(&child, "data").unwrap();
        permissions(&child, 0o644);
    }
    for d in conary_core::layout::PRIVATE_DIRS {
        let p = dir.join(d);
        if !p.exists() {
            std::fs::create_dir(&p).unwrap();
        }
        permissions(&p, 0o755);
        let child = p.join("entry");
        std::fs::write(&child, "private").unwrap();
        permissions(&child, 0o644);
    }
    run(&dir);
    for d in conary_core::layout::WRITABLE_DIRS {
        assert_eq!(mode(&dir.join(d)), 0o755, "writable dir {d} stays shared");
    }
    for d in conary_core::layout::PRIVATE_DIRS {
        assert_eq!(mode(&dir.join(d)), 0o700, "private dir {d} closed to 0700");
        assert_eq!(
            mode(&dir.join(d).join("entry")),
            0o600,
            "entry inside private dir {d} closed to 0600"
        );
    }
}
