use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;

const ME: fn() -> u32 = || rustix::process::getuid().as_raw();
const USER_OBJ: u16 = 0x01;
const USER: u16 = 0x02;
const MASK: u16 = 0x10;
const OTHER: u16 = 0x20;
const NO_ID: u32 = u32::MAX;
const FLOW: u32 = 4242;

fn permissions(path: impl AsRef<Path>, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn make_acl(user: u16, group: u16, other: u16, named: &[(u32, u16)], mask: u16) -> Acl {
    let mut entries = vec![
        Entry {
            tag: USER_OBJ,
            id: NO_ID,
            perm: user,
        },
        Entry {
            tag: GROUP_OBJ,
            id: NO_ID,
            perm: group,
        },
        Entry {
            tag: MASK,
            id: NO_ID,
            perm: mask & 7,
        },
        Entry {
            tag: OTHER,
            id: NO_ID,
            perm: other,
        },
    ];
    entries.extend(named.iter().map(|&(id, perm)| Entry {
        tag: USER,
        id,
        perm,
    }));
    entries.sort();
    Acl(entries)
}

fn encode_acl(acl: &Acl) -> Vec<u8> {
    let mut out = 2u32.to_le_bytes().to_vec();
    for e in &acl.0 {
        out.extend(e.tag.to_le_bytes());
        out.extend(e.perm.to_le_bytes());
        out.extend(e.id.to_le_bytes());
    }
    out
}

/// A ledger as Conary's writer leaves one, beside a file outside it.
fn ledger() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("conary");
    std::fs::create_dir(&dir).unwrap();
    for (name, mode) in [
        ("key", 0o600),
        ("key.pub", 0o644),
        ("ops.jsonl", 0o644),
        ("lock", 0o644),
        ("anchor", 0o644),
    ] {
        let path = dir.join(name);
        std::fs::write(&path, name).unwrap();
        permissions(&path, mode);
    }
    std::fs::create_dir(dir.join("cache")).unwrap();
    let outside = root.path().join("secret");
    std::fs::write(&outside, "secret").unwrap();
    permissions(&outside, 0o600);
    (root, dir, outside)
}

fn acl(path: &Path, name: &str) -> Option<Acl> {
    let path = path.to_str().unwrap();
    let mut buf = vec![0u8; 65536];
    match fs::lgetxattr(path, name, &mut buf[..]) {
        Ok(n) => Some(Acl::decode(&buf[..n]).unwrap()),
        Err(Errno::NODATA | Errno::NOTSUP) => None,
        Err(e) => panic!("{path}: {e}"),
    }
}

fn mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path)
        .unwrap()
        .permissions()
        .mode()
        & 0o7777
}

fn run(dir: &Path) {
    let mut said = Vec::new();
    let failed = set(dir, &Access { owner: ME() }, &mut |l| said.push(l));
    assert!(!failed, "{said:?}");
}

/// Pin `dir` and all of its entries at once, for TOCTOU tests that rename
/// between pinning and settling.
fn pin(dir: &Path) -> rustix::io::Result<Option<(Pinned, Vec<Pinned>)>> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = match fs::open(dir, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut entries = Vec::new();
    for_each_pinned(&fd, |entry| {
        entries.push(entry);
        Ok(())
    })?;
    Ok(Some((Pinned { name: None, fd }, entries)))
}

/// Settle a directory and entries already pinned by [`pin`].
fn apply(access: &Access, dir: &Pinned, entries: &[Pinned], say: &mut dyn FnMut(String)) -> bool {
    let mut failed = false;
    for p in std::iter::once(dir).chain(entries) {
        let name = p.name.as_deref().map_or(".".into(), CStr::to_string_lossy);
        failed |= settle(access, p, In::Ledger, &name, say);
    }
    failed
}

fn entries(acl: &Acl) -> Vec<(u16, u32, u16)> {
    acl.0.iter().map(|e| (e.tag, e.id, e.perm)).collect()
}

#[test]
fn an_acl_reads_back_as_decoded() {
    let a = make_acl(6, 4, 0, &[(FLOW, 6), (7, 4)], 6);
    assert_eq!(Acl::decode(&encode_acl(&a)), Some(a.clone()));
    assert_eq!(entries(&a)[1], (USER, 7, 4), "named users sorted by id");
    assert_eq!(Acl::decode(&[2, 0, 0, 0, 1]), None);
    assert_eq!(Acl::decode(&[1, 0, 0, 0]), None);
}

#[test]
fn uids_come_from_passwd() {
    let passwd = "root:x:0:0::/root:/bin/sh\ndev:x:1000:100::/home/dev:/bin/sh\n";
    assert_eq!(uid_of(passwd, "dev"), Some(1000));
    assert_eq!(uid_of(passwd, "conary"), None);
}

#[test]
fn an_acl_stripped_leaves_no_class_more_than_it_had() {
    let cache = make_acl(7, 5, 0, &[(FLOW, 7)], 0);
    assert_eq!(stripped(0o40700, &cache), 0o700);
    let key = make_acl(6, 0, 0, &[(FLOW, 4)], 4);
    assert_eq!(stripped(0o100640, &key), 0o600);
    let log = make_acl(6, 4, 4, &[(FLOW, 6)], 6);
    assert_eq!(stripped(0o102664, &log), 0o2644, "set-id bits stay");
    let plain = Acl(vec![
        Entry {
            tag: USER_OBJ,
            id: NO_ID,
            perm: 6,
        },
        Entry {
            tag: GROUP_OBJ,
            id: NO_ID,
            perm: 4,
        },
        Entry {
            tag: OTHER,
            id: NO_ID,
            perm: 0,
        },
    ]);
    assert_eq!(stripped(0o100640, &plain), 0o640);
}

#[test]
fn a_chmod_after_the_acl_was_read_stays() {
    let read = make_acl(6, 5, 4, &[(FLOW, 7)], 6);
    assert_eq!(stripped(0o100600, &read), 0o600, "the chmod isn't undone");
    assert_eq!(stripped(0o100664, &read), 0o644);
}

#[test]
fn a_directory_is_private_while_no_one_but_its_owner_has_a_bit() {
    assert!(private(0o40700));
    assert!(private(0o41700), "set-id and sticky bits aren't access");
    assert!(!private(0o40775));
    assert!(!private(0o40755));
    assert!(!private(0o40701));
    assert!(!private(0o40710));
}

#[test]
fn what_a_directory_holds_gets_no_class_it_can_not_reach() {
    assert_eq!(reach(0o40700), 0o700);
    assert_eq!(reach(0o40750), 0o770);
    assert_eq!(reach(0o40755), 0o777);
    assert_eq!(reach(0o40644), 0);
}

#[test]
fn layout_lists_and_classifications_agree_with_conary_core() {
    assert_eq!(WRITABLE, conary_core::layout::WRITABLE_FILES);
    assert_eq!(WRITABLE_DIRS, conary_core::layout::WRITABLE_DIRS);
    assert_eq!(
        layout::classify(layout::KEY_FILE),
        Some(EntryKind::SecretKey)
    );
    for w in layout::WRITABLE_FILES {
        assert_eq!(layout::classify(w), Some(EntryKind::WritableFile), "{w}");
    }
    for r in layout::REPLACED_FILES {
        assert_eq!(layout::classify(r), Some(EntryKind::ReplacedFile), "{r}");
    }
    for d in layout::WRITABLE_DIRS {
        assert_eq!(layout::classify(d), Some(EntryKind::WritableDir), "{d}");
    }
    for d in layout::PRIVATE_DIRS {
        assert_eq!(layout::classify(d), Some(EntryKind::PrivateDir), "{d}");
    }
}

#[test]
fn a_link_in_the_ledger_leads_its_access_nowhere() {
    let (_root, dir, outside) = ledger();
    for name in ["key", "lock"] {
        std::fs::remove_file(dir.join(name)).unwrap();
    }
    symlink(&outside, dir.join("key")).unwrap();
    symlink(dir.join("key"), dir.join("lock")).unwrap();
    run(&dir);
    assert_eq!(acl(&outside, ACCESS), None);
    assert_eq!(mode(&outside), 0o600);
    for name in ["key", "lock"] {
        assert!(dir.join(name).is_symlink(), "{name}");
    }
}

#[test]
fn a_name_swapped_for_a_link_after_it_was_pinned_changes_only_what_was_pinned() {
    let (_root, dir, outside) = ledger();
    let kept = dir.parent().unwrap().join("old-ops");
    std::fs::hard_link(dir.join("ops.jsonl"), &kept).unwrap();
    let (pinned, pins) = pin(&dir).unwrap().unwrap();
    let swap = dir.join(".swap");
    symlink(&outside, &swap).unwrap();
    std::fs::rename(&swap, dir.join("ops.jsonl")).unwrap();
    let mut said = Vec::new();
    assert!(
        !apply(&Access { owner: ME() }, &pinned, &pins, &mut |l| said
            .push(l)),
        "{said:?}"
    );
    assert_eq!(
        acl(&outside, ACCESS),
        None,
        "the link's target is untouched"
    );
    assert_eq!(mode(&outside), 0o600);
}

fn said(dir: &Path) -> (bool, Vec<String>) {
    let mut said = Vec::new();
    let failed = set(dir, &Access { owner: ME() }, &mut |l| said.push(l));
    (failed, said)
}

fn run_under_nofile_limit(test_name: &str, env_var: &str, dir: &Path, ignored: bool) {
    let module = module_path!()
        .split_once("::")
        .map_or(module_path!(), |(_, m)| m);
    let exact = format!("{module}::{test_name}");
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", &exact, "--test-threads=1", "--nocapture"]);
    if ignored {
        cmd.arg("--ignored");
    }
    let out = cmd.env(env_var, dir).output().unwrap();
    assert!(
        out.status.success(),
        "child failed ({}):\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

fn lower_nofile(limit: u64) {
    let mut rlim = rustix::process::getrlimit(rustix::process::Resource::Nofile);
    rlim.current = Some(rlim.current.map_or(limit, |c| c.min(limit)));
    rustix::process::setrlimit(rustix::process::Resource::Nofile, rlim).unwrap();
}

#[test]
fn large_directories_stay_under_nofile_limit() {
    const DIR_ENV: &str = "CONARY_LEDGER_ACCESS_NOFILE_DIR";
    const LIMIT: u64 = 64;
    const ENTRIES: usize = 128;
    if let Ok(dir) = std::env::var(DIR_ENV) {
        lower_nofile(LIMIT);
        let (failed, lines) = said(Path::new(&dir));
        assert!(!failed, "{lines:?}");
        assert!(lines.is_empty(), "{lines:?}");
        return;
    }
    let (_root, dir, _) = ledger();
    permissions(dir.join("cache"), 0o700);
    std::fs::create_dir(dir.join("train")).unwrap();
    for i in 0..ENTRIES {
        std::fs::write(dir.join(format!("extra-{i}")), "").unwrap();
        let entry = dir.join(format!("cache/h{i}"));
        std::fs::write(&entry, "cache").unwrap();
        permissions(&entry, 0o644);
        std::fs::write(dir.join(format!("train/r{i}.lock")), "").unwrap();
    }
    run_under_nofile_limit(
        "large_directories_stay_under_nofile_limit",
        DIR_ENV,
        &dir,
        false,
    );
    for i in 0..ENTRIES {
        assert_eq!(mode(&dir.join(format!("cache/h{i}"))), 0o600);
    }
}

fn list_names(d: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(d)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn dir_stat(d: &Path) -> Stat {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = fs::open(d, flags, Mode::empty()).unwrap();
    fs::fstat(&fd).unwrap()
}

fn said_with_lock(dir: &Path, lock_dir: &Path, timeout: Duration) -> (bool, Vec<String>) {
    let mut said = Vec::new();
    let failed = set_with_lock(dir, &Access { owner: ME() }, lock_dir, timeout, &mut |l| {
        said.push(l)
    });
    (failed, said)
}

#[test]
fn set_ignores_flock_held_on_ledger_directory() {
    use rustix::fs::FlockOperation;

    let (root, dir, _) = ledger();
    let before = list_names(&dir);
    let lock_dir = root.path().join("lock-dir");
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;

    for op in [FlockOperation::LockExclusive, FlockOperation::LockShared] {
        let held = fs::open(&dir, flags, Mode::empty()).unwrap();
        fs::flock(&held, op).unwrap();

        let (failed, lines) = said_with_lock(&dir, &lock_dir, Duration::from_secs(2));
        assert!(!failed, "flock on dir must not block set(): {lines:?}");
        assert!(lines.is_empty(), "{lines:?}");

        let (failed_default, lines_default) = said(&dir);
        assert!(
            !failed_default,
            "default set() must not block on dir flock: {lines_default:?}"
        );
        assert!(lines_default.is_empty(), "{lines_default:?}");
        drop(held);
    }

    assert_eq!(
        list_names(&dir),
        before,
        "locking must not leave extra files inside the ledger directory"
    );
    assert_eq!(mode(&lock_dir), 0o700);
    let lock_file = lock_dir.join(lock_file_name(&dir_stat(&dir)));
    assert_eq!(mode(&lock_file), 0o600);
}

#[test]
fn set_serializes_on_external_private_lock_and_adds_no_entries() {
    use std::sync::{
        Arc, Barrier,
        atomic::{AtomicBool, Ordering},
    };

    let (root, dir, _) = ledger();
    let before = list_names(&dir);
    let lock_dir = root.path().join("lock-dir");

    let held = acquire_lock(&lock_dir, &dir_stat(&dir), Duration::from_secs(1)).unwrap();

    let ready = Arc::new(Barrier::new(2));
    let ready_bg = Arc::clone(&ready);
    let finished = Arc::new(AtomicBool::new(false));
    let done = Arc::clone(&finished);
    let dir_bg = dir.clone();
    let lock_dir_bg = lock_dir.clone();
    let handle = std::thread::spawn(move || {
        ready_bg.wait();
        let res = said_with_lock(&dir_bg, &lock_dir_bg, Duration::from_secs(5));
        done.store(true, Ordering::SeqCst);
        res
    });

    ready.wait();
    std::thread::sleep(Duration::from_millis(150));
    assert!(
        !finished.load(Ordering::SeqCst),
        "set() must wait on the external private lock instead of racing"
    );

    drop(held);
    let (failed, lines) = handle.join().unwrap();
    assert!(!failed, "{lines:?}");
    assert!(lines.is_empty(), "{lines:?}");
    assert_eq!(
        list_names(&dir),
        before,
        "locking must not leave extra files inside the ledger directory"
    );
    assert_eq!(mode(&lock_dir), 0o700);
    assert_eq!(mode(&lock_dir.join(lock_file_name(&dir_stat(&dir)))), 0o600);
}

#[test]
fn set_times_out_promptly_when_external_lock_stays_held() {
    use std::time::Instant;

    let (root, dir, _) = ledger();
    let lock_dir = root.path().join("lock-dir");
    let held = acquire_lock(&lock_dir, &dir_stat(&dir), Duration::from_secs(1)).unwrap();

    let started = Instant::now();
    let (failed, lines) = said_with_lock(&dir, &lock_dir, Duration::from_millis(80));
    let elapsed = started.elapsed();

    drop(held);
    assert!(failed, "contended external lock must fail after bound");
    assert!(
        elapsed < Duration::from_secs(2),
        "lock timeout was not bounded: {elapsed:?}"
    );
    assert!(
        lines.iter().any(|l| l.contains("timed out")),
        "expected timeout diagnostic, got {lines:?}"
    );
}

#[test]
fn acquire_lock_rejects_non_private_or_symlinked_lock_paths() {
    let (root, dir, _) = ledger();
    let st = dir_stat(&dir);

    let wide_dir = root.path().join("wide-lock-dir");
    std::fs::create_dir(&wide_dir).unwrap();
    permissions(&wide_dir, 0o755);
    let (failed, lines) = said_with_lock(&dir, &wide_dir, Duration::from_millis(50));
    assert!(failed, "0755 lock dir must be rejected");
    assert!(
        lines
            .iter()
            .any(|l| l.contains("accessible to other users")),
        "{lines:?}"
    );

    let private_dir = root.path().join("private-lock-dir");
    std::fs::create_dir(&private_dir).unwrap();
    permissions(&private_dir, 0o700);
    let wide_file = private_dir.join(lock_file_name(&st));
    std::fs::write(&wide_file, "").unwrap();
    permissions(&wide_file, 0o644);
    let (failed, lines) = said_with_lock(&dir, &private_dir, Duration::from_millis(50));
    assert!(failed, "0644 lock file must be rejected");
    assert!(
        lines.iter().any(|l| l.contains("0600 regular file")),
        "{lines:?}"
    );

    let link_dir = root.path().join("link-lock-dir");
    symlink(&private_dir, &link_dir).unwrap();
    let (failed, _) = said_with_lock(&dir, &link_dir, Duration::from_millis(50));
    assert!(failed, "symlinked lock dir must be rejected");
}

#[test]
fn lock_dir_for_root_always_uses_run_and_ignores_env() {
    let tmp = tempfile::tempdir().unwrap();
    let fake_xdg = tmp.path().join("xdg");
    std::fs::create_dir(&fake_xdg).unwrap();
    permissions(&fake_xdg, 0o700);

    assert_eq!(
        lock_dir_for(0, Some(&fake_xdg), tmp.path()),
        PathBuf::from(ROOT_LOCK_DIR)
    );
    assert_eq!(
        lock_dir_for(0, None, tmp.path()),
        PathBuf::from(ROOT_LOCK_DIR)
    );

    let me = ME();
    if me != 0 {
        assert_eq!(
            lock_dir_for(me, Some(&fake_xdg), tmp.path()),
            fake_xdg.join("conary-access")
        );
        permissions(&fake_xdg, 0o755);
        assert_eq!(
            lock_dir_for(me, Some(&fake_xdg), tmp.path()),
            tmp.path().join(format!("conary-access-{me}"))
        );
    }
}

#[test]
fn ignore_missing_xattr_tolerates_enodata_and_enoent_only() {
    assert_eq!(ignore_missing_xattr(Ok(())), Ok(()));
    assert_eq!(ignore_missing_xattr(Err(Errno::NODATA)), Ok(()));
    assert_eq!(ignore_missing_xattr(Err(Errno::NOENT)), Ok(()));
    assert_eq!(ignore_missing_xattr(Err(Errno::PERM)), Err(Errno::PERM));
    assert_eq!(ignore_missing_xattr(Err(Errno::ACCESS)), Err(Errno::ACCESS));
}

#[test]
fn remove_xattr_and_unacl_tolerate_missing_attr_and_path() {
    let (root, dir, _) = ledger();
    let file = dir.join("cache/h1");
    std::fs::write(&file, "cache").unwrap();
    permissions(&file, 0o644);
    remove_xattr(file.to_str().unwrap(), "user.conary_missing_xattr").unwrap();
    remove_xattr(root.path().join("does-not-exist").to_str().unwrap(), ACCESS).unwrap();
    let (_, pins) = pin(&dir.join("cache")).unwrap().unwrap();
    let [h1] = &pins[..] else { panic!("{pins:?}") };
    let stale = make_acl(6, 4, 4, &[(ME(), 6)], 6);
    unacl(h1, Some(&stale), 0o700).unwrap();
    assert_eq!(acl(&file, ACCESS), None);
    assert_eq!(mode(&file), 0o600);
}

mod dirs;
