use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use conary_core::op::Repo;

use super::*;
use crate::sim::{Call, Hub};

const DAY: i64 = 24 * 3600 * 1000;

fn open(dir: &Path) -> Cache {
    Cache::open(dir).unwrap()
}

fn limited(dir: &Path, cap: u64) -> Cache {
    Cache::open_with(
        dir,
        Limits {
            cap,
            ..Limits::default()
        },
    )
    .unwrap()
}

fn sql<T: rusqlite::types::FromSql>(cache: &Cache, query: &str) -> T {
    cache.run(|c| c.query_row(query, [], |r| r.get(0))).unwrap()
}

fn audit() -> Audit {
    Audit::new("tester", "a test's change").unwrap()
}

#[test]
fn keeps_each_url_s_answer_to_itself_and_each_scope_apart() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open(dir.path());
    let (ledger, flow) = (cache.etags(Scope::Ledger), cache.etags(Scope::Flow));
    assert_eq!(ledger.get("https://x/a"), None);
    ledger.put("https://x/a", "W/\"1\"", b"[1]").unwrap();
    ledger.put("https://x/b", "W/\"2\"", b"[2]\n[3]").unwrap();
    assert_eq!(
        ledger.get("https://x/a"),
        Some(("W/\"1\"".into(), b"[1]".to_vec()))
    );
    assert_eq!(
        ledger.get("https://x/b"),
        Some(("W/\"2\"".into(), b"[2]\n[3]".to_vec()))
    );
    ledger.put("https://x/a", "W/\"4\"", b"[4]").unwrap();
    assert_eq!(
        ledger.get("https://x/a"),
        Some(("W/\"4\"".into(), b"[4]".to_vec()))
    );
    // The flow's are its own, in the one database.
    assert_eq!(flow.get("https://x/a"), None);
    flow.put("https://x/a", "\"f\"", b"f").unwrap();
    assert_eq!(flow.get("https://x/a").unwrap().0, "\"f\"");
    assert_eq!(ledger.get("https://x/a").unwrap().0, "W/\"4\"");
}

#[test]
fn an_etag_that_cant_go_back_isnt_kept_or_given() {
    let dir = tempfile::tempdir().unwrap();
    let etags = open(dir.path()).etags(Scope::Ledger);
    for etag in ["", "\"a\rb\"", "\"a\tb\"", "\"\u{e9}\"", "\"a\nb\""] {
        etags.put("https://x/put", etag, b"[1]").unwrap();
        assert_eq!(etags.get("https://x/put"), None, "{etag:?}");
    }
    // One written there by something else is no entry.
    etags
        .cache()
        .run(|c| {
            c.execute(
                "INSERT INTO etags (scope, url, etag, updated_at, last_used_at, size_bytes, body)
             VALUES ('ledger', 'https://x/bad', ?1, ?2, ?2, ?3, x'5b315d')",
                rusqlite::params!["\"1\x07\"", now_ms(), 13 + 4 + 3],
            )
        })
        .unwrap();
    assert_eq!(etags.get("https://x/bad"), None);
}

// Writers at once, in one process or many, each keep a whole answer: none
// fails, and what's read is one writer's whole.
#[test]
fn writers_at_once_each_keep_a_whole_answer() {
    let dir = tempfile::tempdir().unwrap();
    let url = "https://x/pulls";
    std::thread::scope(|s| {
        for w in 0..8 {
            // A handle each, as processes have.
            let etags = open(dir.path()).etags(Scope::Ledger);
            s.spawn(move || {
                for i in 0..200 {
                    let n = format!("{w}-{i}");
                    let body = n.repeat(500);
                    etags
                        .put(url, &format!("\"{n}\""), body.as_bytes())
                        .unwrap();
                }
            });
        }
    });
    let etags = open(dir.path()).etags(Scope::Ledger);
    let (etag, body) = etags.get(url).unwrap();
    let n = etag.trim_matches('"');
    assert_eq!(body, n.repeat(500).into_bytes());
    assert_eq!(sql::<i64>(etags.cache(), "SELECT count(*) FROM etags"), 1);
}

/// An entry no read has used for 14 days is no entry, and goes at the next
/// upkeep; one read since stays, as reading it counts as using it.
#[test]
fn an_entry_unused_for_fourteen_days_expires() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open(dir.path());
    assert_eq!(cache.limits().ttl, Duration::from_secs(14 * 24 * 3600));
    let etags = cache.etags(Scope::Flow);
    let start = now_ms();
    etags.put_at("https://x/old", "\"1\"", b"1", start).unwrap();
    etags
        .put_at("https://x/read", "\"2\"", b"2", start)
        .unwrap();
    // Read on the 10th day: its 14 days start again.
    assert!(etags.get_at("https://x/read", start + 10 * DAY).is_some());
    let later = start + 14 * DAY + 60_000;
    assert_eq!(etags.get_at("https://x/old", later), None);
    assert!(etags.get_at("https://x/read", later).is_some());
    // Just inside 14 days is kept.
    etags
        .put_at("https://x/young", "\"3\"", b"3", start)
        .unwrap();
    assert!(
        etags
            .get_at("https://x/young", start + 14 * DAY - 60_000)
            .is_some()
    );

    // Upkeep drops it from the database, by the index, and the total
    // follows.
    let pruned = cache.prune_at(start + 50 * DAY).unwrap();
    assert_eq!(pruned.expired, 3);
    assert_eq!(sql::<i64>(&cache, "SELECT count(*) FROM etags"), 0);
    assert_eq!(sql::<i64>(&cache, "SELECT bytes FROM etags_total"), 0);
}

/// Over the cap, the least recently used go until nine tenths of it is
/// left, whichever scope they're in; what was read lately stays.
#[test]
fn over_the_cap_the_least_recently_used_are_evicted() {
    let dir = tempfile::tempdir().unwrap();
    // Each entry is 100 bytes: URL, ETag and body.
    let cache = limited(dir.path(), 1000);
    let etags = cache.etags(Scope::Ledger);
    let url = |i: usize| format!("https://x/{i:02}");
    let put = |i: usize, at: i64| {
        let url = url(i);
        let etag = "\"e\"";
        let body = vec![b'x'; 100 - url.len() - etag.len()];
        etags.put_at(&url, etag, &body, at).unwrap();
    };
    let t = now_ms();
    for i in 0..10 {
        put(i, t + i64::try_from(i).unwrap());
    }
    assert_eq!(sql::<i64>(&cache, "SELECT bytes FROM etags_total"), 1000);
    // Entry 0 is read past the touch interval, so 1 is now the least recently used.
    let later = t + etags::TOUCH_INTERVAL_MS;
    assert!(etags.get_at(&url(0), later).is_some());
    put(10, later + 100);
    let left: Vec<String> = cache
        .etag_entries(None, 100)
        .unwrap()
        .into_iter()
        .map(|e| e.url)
        .collect();
    // 1,100 bytes went to 900: 1 and 2 evicted, 0 kept for its read.
    assert_eq!(left.len(), 9, "{left:?}");
    assert!(left.contains(&url(0)));
    assert!(
        !left.contains(&url(1)) && !left.contains(&url(2)),
        "{left:?}"
    );
    assert!(left.contains(&url(10)));
    let total: i64 = sql(&cache, "SELECT bytes FROM etags_total");
    let summed: i64 = sql(&cache, "SELECT sum(size_bytes) FROM etags");
    assert_eq!((total, summed), (900, 900));
}

#[test]
fn the_default_cap_is_512_mib() {
    assert_eq!(Limits::default().cap, 512 * 1024 * 1024);
}

/// An entry's size is its bytes, which the database checks, so the cap is
/// what's really kept.
#[test]
fn an_entry_s_size_is_checked_by_the_database() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open(dir.path());
    let wrong = cache.run(|c| {
        c.execute(
            "INSERT INTO etags (scope, url, etag, updated_at, last_used_at, size_bytes, body)
             VALUES ('flow', 'u', 'e', 0, 0, 1, x'00')",
            [],
        )
    });
    assert_eq!(
        wrong.unwrap_err().sqlite_error_code(),
        Some(ErrorCode::ConstraintViolation)
    );
}

fn repo(name: &str) -> Repo {
    name.parse().unwrap()
}

/// A repository named in two cases is one key and one row: asked in either
/// spelling, it costs one call.
#[test]
fn a_repository_named_in_two_cases_is_one_merge_base() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open(dir.path());
    let (a, b, c) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
    let gh = Hub::new("FieldmouseWorks/burrow", &c);
    gh.change(&a, &c, "a");
    gh.change(&b, &c, "b");
    let upper = repo("FieldmouseWorks/burrow");
    let lower = repo("fieldmouseworks/burrow");
    assert_eq!(
        MergeBases::new(Some(&cache))
            .get(&gh, &upper, &a, &b)
            .unwrap(),
        c
    );
    // Another run, another spelling: from the cache.
    assert_eq!(
        MergeBases::new(Some(&cache))
            .get(&gh, &lower, &a, &b)
            .unwrap(),
        c
    );
    assert_eq!(gh.count(Call::MergeBase), 1);
    assert_eq!(sql::<i64>(&cache, "SELECT count(*) FROM merge_bases"), 1);

    // The key itself is without case: a row in one spelling is the row of
    // every other, whatever wrote it.
    let raw = |spelling: &str| {
        cache.run(|conn| {
            conn.execute(
                "INSERT INTO merge_bases (repo, base, head, merge_base, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 0)",
                [spelling, &b, &a, &c],
            )
        })
    };
    raw("Some/Repo").unwrap();
    assert_eq!(
        raw("some/REPO").unwrap_err().sqlite_error_code(),
        Some(ErrorCode::ConstraintViolation)
    );
    assert_eq!(cache.merge_base(&repo("SOME/repo"), &b, &a), Some(c));
}

/// Only whole commit ids go in: the database refuses another.
#[test]
fn a_merge_base_is_only_ever_whole_commit_ids() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open(dir.path());
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    let r = repo("o/r");
    for bad in ["c".repeat(39), "C".repeat(40), "g".repeat(40)] {
        assert!(!cache.keep_merge_base(&r, &a, &b, &bad, 0), "{bad}");
        let raw = cache.run(|conn| {
            conn.execute(
                "INSERT INTO merge_bases (repo, base, head, merge_base, updated_at)
                 VALUES ('o/r', ?1, ?2, ?3, 0)",
                [&a, &b, &bad],
            )
        });
        assert!(raw.is_err(), "{bad}");
    }
    assert_eq!(cache.merge_base(&r, &a, &b), None);
}

/// Without a cache, a run still asks each pair once.
#[test]
fn without_a_cache_a_run_asks_each_merge_base_once() {
    let c = "c".repeat(40);
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    let gh = Hub::new("o/r", &c);
    gh.change(&a, &c, "a");
    gh.change(&b, &c, "b");
    let mut bases = MergeBases::new(None);
    bases.get(&gh, &repo("o/r"), &a, &b).unwrap();
    bases.get(&gh, &repo("O/R"), &a, &b).unwrap();
    assert_eq!(gh.count(Call::MergeBase), 1);
}

#[test]
fn the_cache_is_tagged_its_reader_s_alone_and_in_wal_mode() {
    let dir = tempfile::tempdir().unwrap();
    let at = dir.path().join("cache");
    fs::create_dir(&at).unwrap();
    fs::set_permissions(&at, fs::Permissions::from_mode(0o755)).unwrap();
    let cache = open(&at);
    let mode = fs::metadata(&at).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    let tag = fs::read_to_string(at.join(TAG)).unwrap();
    assert_eq!(tag.lines().next(), Some(SIGNATURE));
    assert_eq!(SIGNATURE, "Signature: 8a477f597d28d172789f06886806bc55");
    let pragma = |name: &str| -> String {
        cache
            .run(|c| c.pragma_query_value(None, name, |r| r.get::<_, rusqlite::types::Value>(0)))
            .map(|v| match v {
                rusqlite::types::Value::Integer(n) => n.to_string(),
                rusqlite::types::Value::Text(s) => s,
                other => format!("{other:?}"),
            })
            .unwrap()
    };
    assert_eq!(pragma("journal_mode"), "wal");
    // NORMAL, INCREMENTAL, five seconds.
    assert_eq!(pragma("synchronous"), "1");
    assert_eq!(pragma("auto_vacuum"), "2");
    assert_eq!(pragma("busy_timeout"), "5000");
    assert_eq!(pragma("user_version"), SCHEMA.to_string());
}

/// A tag already there is left as it is.
#[test]
fn a_tag_already_there_is_left_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let theirs = format!("{SIGNATURE}\n# kept by someone else\n");
    fs::write(dir.path().join(TAG), &theirs).unwrap();
    open(dir.path());
    assert_eq!(fs::read_to_string(dir.path().join(TAG)).unwrap(), theirs);
}

/// The cache's directory is the one given, or `cache` in its reader's own,
/// which is never tagged itself.
#[test]
fn the_cache_dir_given_wins_and_otherwise_it_is_beside_its_reader() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("ledger");
    let elsewhere = dir.path().join("elsewhere");
    fs::create_dir(&home).unwrap();
    assert_eq!(Cache::dir(None, &home), home.join(DIR));
    assert_eq!(Cache::dir(Some(&elsewhere), &home), elsewhere);

    let given = Cache::open_for(Some(&elsewhere), &home).unwrap();
    assert_eq!(given.path(), elsewhere.join(DB));
    assert!(elsewhere.join(DB).is_file() && elsewhere.join(TAG).is_file());
    assert!(!home.join(DIR).exists());

    let default = Cache::open_for(None, &home).unwrap();
    assert_eq!(default.path(), home.join(DIR).join(DB));
    assert!(home.join(DIR).join(TAG).is_file());
    assert!(
        !home.join(TAG).exists(),
        "the reader's own directory is tagged"
    );
}

/// A cache that can't be opened isn't used.
#[test]
fn a_cache_that_cant_be_opened_is_none() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join(DIR), "not a directory").unwrap();
    let opened = Cache::open_for(None, dir.path());
    assert!(opened.is_err());
    assert!(kept(opened, "test").is_none());
}

/// A file that isn't a database, or is a damaged one, is made again empty
/// at open: the cache works, and nothing fails.
#[test]
fn a_corrupt_database_is_made_again_at_open() {
    for garbage in [
        b"not a database at all, just some bytes".repeat(200),
        // A database's header, then garbage where its pages were.
        [b"SQLite format 3\0".as_slice(), &[0xff; 4096]].concat(),
    ] {
        let dir = tempfile::tempdir().unwrap();
        {
            let etags = open(dir.path()).etags(Scope::Flow);
            etags.put("https://x/a", "\"1\"", b"1").unwrap();
        }
        fs::write(dir.path().join(DB), &garbage).unwrap();
        for leftover in ["-wal", "-shm"] {
            _ = fs::remove_file(dir.path().join(format!("{DB}{leftover}")));
        }
        let cache = open(dir.path());
        let etags = cache.etags(Scope::Flow);
        assert_eq!(etags.get("https://x/a"), None);
        etags.put("https://x/a", "\"2\"", b"2").unwrap();
        assert_eq!(etags.get("https://x/a").unwrap().0, "\"2\"");
        assert_eq!(sql::<i64>(&cache, "PRAGMA user_version"), SCHEMA);
    }
}

/// A database made by another schema, older or newer, is made again empty
/// in place, and a handle another process kept open goes on with it.
#[test]
fn a_database_of_another_schema_is_made_again() {
    for other in [0, SCHEMA - 1, SCHEMA + 1, 99] {
        let dir = tempfile::tempdir().unwrap();
        let kept_open = open(dir.path());
        kept_open
            .etags(Scope::Ledger)
            .put("https://x/a", "\"1\"", b"1")
            .unwrap();
        kept_open
            .run(|c| c.pragma_update(None, "user_version", other))
            .unwrap();
        // Another table of the other schema's, which goes too.
        kept_open
            .run(|c| c.execute_batch("CREATE TABLE theirs (x)"))
            .unwrap();

        let cache = open(dir.path());
        assert_eq!(sql::<i64>(&cache, "PRAGMA user_version"), SCHEMA, "{other}");
        assert_eq!(sql::<i64>(&cache, "SELECT count(*) FROM etags"), 0);
        let theirs: i64 = sql(
            &cache,
            "SELECT count(*) FROM sqlite_schema WHERE name = 'theirs'",
        );
        assert_eq!(theirs, 0, "{other}");
        // The handle kept open reads and writes the new one.
        let etags = kept_open.etags(Scope::Ledger);
        assert_eq!(etags.get("https://x/a"), None);
        etags.put("https://x/b", "\"2\"", b"2").unwrap();
        assert!(cache.etags(Scope::Ledger).get("https://x/b").is_some());
    }
}

/// A table of the schema missing, though the version says it's this one's:
/// made again.
#[test]
fn a_database_missing_a_table_is_made_again() {
    let dir = tempfile::tempdir().unwrap();
    open(dir.path())
        .run(|c| c.execute_batch("DROP TABLE merge_bases"))
        .unwrap();
    let cache = open(dir.path());
    assert_eq!(sql::<i64>(&cache, "SELECT count(*) FROM merge_bases"), 0);
}

/// A cache kept open, as conaryd's is, whose file is damaged under it, or
/// removed: its next use or upkeep makes it again, and it goes on.
#[test]
fn a_cache_kept_open_heals_when_its_file_goes_bad_under_it() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open(dir.path());
    let etags = cache.etags(Scope::Flow);
    etags.put("https://x/a", "\"1\"", b"1").unwrap();

    // Removed: the upkeep at the next pass opens a new one.
    fs::remove_file(dir.path().join(DB)).unwrap();
    cache.upkeep();
    assert!(dir.path().join(DB).is_file());
    etags.put("https://x/b", "\"2\"", b"2").unwrap();
    assert!(
        open(dir.path())
            .etags(Scope::Flow)
            .get("https://x/b")
            .is_some()
    );

    // Damaged in place: a use fails on it, and it's made again.
    cache
        .run(|c| c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)"))
        .unwrap();
    let len = fs::metadata(dir.path().join(DB)).unwrap().len();
    fs::write(
        dir.path().join(DB),
        vec![0xa5; usize::try_from(len).unwrap()],
    )
    .unwrap();
    _ = fs::remove_file(dir.path().join(format!("{DB}-wal")));
    _ = fs::remove_file(dir.path().join(format!("{DB}-shm")));
    cache.upkeep();
    etags.put("https://x/c", "\"3\"", b"3").unwrap();
    assert_eq!(etags.get("https://x/c").unwrap().0, "\"3\"");
    assert_eq!(sql::<i64>(&cache, "PRAGMA user_version"), SCHEMA);
}

/// A database whose header and schema read but whose pages are damaged
/// opens as it is; the first use that meets the damage makes it again, and
/// that use and every one after works.
#[test]
fn a_database_damaged_past_its_first_page_is_made_again_when_used() {
    use std::io::{Seek, SeekFrom, Write};
    let dir = tempfile::tempdir().unwrap();
    {
        let cache = open(dir.path());
        let etags = cache.etags(Scope::Ledger);
        for i in 0..200 {
            etags
                .put(&format!("https://x/{i}"), "\"1\"", &[b'x'; 500])
                .unwrap();
        }
        cache
            .run(|c| c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)"))
            .unwrap();
    }
    let page: u64 = 4096;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .open(dir.path().join(DB))
        .unwrap();
    let len = file.metadata().unwrap().len();
    assert!(len > 4 * page, "{len}");
    file.seek(SeekFrom::Start(page)).unwrap();
    file.write_all(&vec![0xa5; usize::try_from(len - page).unwrap()])
        .unwrap();
    drop(file);

    let cache = Cache::open_with(
        dir.path(),
        Limits {
            // Nothing for its upkeep at open to delete, so it reads no page
            // of the table: the damage is met at the first use.
            ttl: Duration::from_secs(u64::MAX / 2000),
            cap: u64::MAX / 2,
        },
    )
    .unwrap();
    let etags = cache.etags(Scope::Ledger);
    etags.put("https://x/new", "\"2\"", b"2").unwrap();
    assert_eq!(etags.get("https://x/new").unwrap().0, "\"2\"");
    assert_eq!(etags.get("https://x/5"), None);
    assert_eq!(sql::<i64>(&cache, "SELECT count(*) FROM etags"), 1);
}

/// What came before the database is retired at open: the merge bases'
/// file moved into it, the stores of a file per answer removed, but only
/// ones that say they're caches, and never the cache itself.
#[test]
fn what_came_before_is_retired() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let (a, b, c) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
    fs::write(
        home.join("merge-bases"),
        format!(
            "FieldmouseWorks/burrow {a} {b} {c}\nbroken line\no/r {a} {b} {}",
            "c".repeat(20)
        ),
    )
    .unwrap();
    for store in ["etags", "flow-etags"] {
        fs::create_dir(home.join(store)).unwrap();
        fs::write(home.join(store).join(TAG), format!("{SIGNATURE}\n")).unwrap();
        fs::write(home.join(store).join("a".repeat(40)), "\"1\"\n[1]").unwrap();
    }
    // Not a cache: left.
    let theirs = dir.path().join("other");
    fs::create_dir(&theirs).unwrap();
    fs::create_dir(theirs.join("etags")).unwrap();
    fs::write(theirs.join("etags").join("keep"), "x").unwrap();

    let cache = Cache::open_for(None, home).unwrap();
    assert!(!home.join("merge-bases").exists());
    assert!(!home.join("etags").exists() && !home.join("flow-etags").exists());
    assert_eq!(
        cache.merge_base(&repo("fieldmouseworks/BURROW"), &a, &b),
        Some(c)
    );
    assert_eq!(sql::<i64>(&cache, "SELECT count(*) FROM merge_bases"), 1);
    Cache::open_for(None, &theirs).unwrap();
    assert!(theirs.join("etags").join("keep").exists());

    // A cache given the old store's place is never removed as one.
    let given = home.join("etags");
    let cache = Cache::open_for(Some(&given), home).unwrap();
    cache
        .etags(Scope::Ledger)
        .put("https://x/a", "\"1\"", b"1")
        .unwrap();
    let again = Cache::open_for(Some(&given), home).unwrap();
    assert!(again.etags(Scope::Ledger).get("https://x/a").is_some());
}

/// With no cache, the merge bases' file stays for the next open to move.
#[test]
fn the_merge_bases_file_stays_until_it_can_be_moved() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    fs::write(home.join("merge-bases"), "o/r x y z\n").unwrap();
    fs::write(home.join(DIR), "not a directory").unwrap();
    assert!(Cache::open_for(None, home).is_err());
    assert!(home.join("merge-bases").exists());
}

#[test]
fn a_change_by_hand_needs_an_actor_and_a_one_line_reason() {
    assert!(Audit::new("me", " ").unwrap_err().refused());
    assert!(Audit::new(" ", "why").unwrap_err().refused());
    assert!(Audit::new("me", "two\nlines").unwrap_err().refused());
    assert!(Audit::new("me", &"x".repeat(1001)).unwrap_err().refused());
    assert!(Audit::new("me", "a stale entry").is_ok());
}

/// Every change by hand is audited with its actor, action, target and
/// reason, in the transaction that made it; a clear never clears the audit.
#[test]
fn changes_by_hand_are_audited_and_the_audit_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open(dir.path());
    let etags = cache.etags(Scope::Flow);
    let (a, b, c) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
    etags.put("https://x/a", "\"1\"", b"1").unwrap();
    etags.put("https://x/b", "\"2\"", b"2").unwrap();
    assert!(cache.keep_merge_base(&repo("o/r"), &a, &b, &c, 0));

    // Reading by hand isn't a use.
    let before = cache
        .etag_entry(Scope::Flow, "https://x/a")
        .unwrap()
        .unwrap();
    std::thread::sleep(Duration::from_millis(5));
    let again = cache
        .etag_entry(Scope::Flow, "https://x/a")
        .unwrap()
        .unwrap();
    assert_eq!(before.0.last_used_at, again.0.last_used_at);
    assert_eq!(again.1, b"1");

    let by = Audit::new("operator", "a stale entry").unwrap();
    assert_eq!(
        cache.delete_etag(Scope::Flow, "https://x/a", &by).unwrap(),
        1
    );
    assert_eq!(etags.get("https://x/a"), None);
    assert_eq!(
        cache
            .delete_etag(Scope::Ledger, "https://x/b", &by)
            .unwrap(),
        0
    );
    assert_eq!(
        cache
            .delete_merge_base(&repo("O/R"), &a, &b, &audit())
            .unwrap(),
        1
    );
    assert!(
        cache
            .delete_merge_base(&repo("o/r"), "nope", &b, &audit())
            .unwrap_err()
            .refused()
    );
    assert_eq!(cache.prune(&audit()).unwrap(), Pruned::default());
    assert_eq!(
        cache.clear(Table::All, &audit()).unwrap(),
        Cleared {
            etags: 1,
            merge_bases: 0
        }
    );

    let log = cache.audit_entries(10).unwrap();
    let actions: Vec<(&str, &str, &str)> = log
        .iter()
        .map(|e| (e.action.as_str(), e.target.as_str(), e.summary.as_str()))
        .collect();
    assert_eq!(
        actions,
        [
            (
                "clear",
                "etags merge_bases",
                "1 etag entries and 0 merge bases deleted"
            ),
            (
                "prune",
                "etags",
                "0 expired and 0 evicted etag entries deleted"
            ),
            (
                "delete",
                &*format!("merge_bases O/R {a} {b}"),
                "1 merge bases deleted"
            ),
            (
                "delete",
                "etags ledger https://x/b",
                "0 etag entries deleted"
            ),
            ("delete", "etags flow https://x/a", "1 etag entries deleted"),
        ]
    );
    let first = log.last().unwrap();
    assert_eq!(
        (first.actor.as_str(), first.reason.as_str()),
        ("operator", "a stale entry")
    );
    assert_eq!(cache.stats().unwrap().audit, 5);

    // The database keeps it: no row of it changes or goes.
    for change in [
        "UPDATE cache_audit SET reason = 'x'",
        "DELETE FROM cache_audit",
    ] {
        let refused = cache.run(|c| c.execute(change, []));
        assert_eq!(
            refused.unwrap_err().sqlite_error_code(),
            Some(ErrorCode::ConstraintViolation),
            "{change}"
        );
    }
    assert_eq!(cache.audit_entries(10).unwrap().len(), 5);
}

/// A prune by hand drops what upkeep would, past the TTL and over the cap.
#[test]
fn a_prune_by_hand_drops_what_upkeep_would() {
    let dir = tempfile::tempdir().unwrap();
    let cache = limited(dir.path(), 100);
    let etags = cache.etags(Scope::Ledger);
    let t = now_ms();
    etags
        .put_at("https://x/old", "\"1\"", b"1", t - 15 * DAY)
        .unwrap();
    etags.put_at("https://x/new", "\"2\"", b"2", t).unwrap();
    assert_eq!(
        cache.prune(&audit()).unwrap(),
        Pruned {
            expired: 1,
            evicted: 0
        }
    );
    // A cap made smaller than what's kept: opening keeps to it.
    let small = limited(dir.path(), 10);
    assert_eq!(small.stats().unwrap().etags.entries, 0);
    assert_eq!(small.prune(&audit()).unwrap(), Pruned::default());
}

#[test]
fn stats_say_what_s_kept_and_where() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open(dir.path());
    cache
        .etags(Scope::Ledger)
        .put("u1", "\"1\"", b"12")
        .unwrap();
    cache.etags(Scope::Flow).put("u2", "\"2\"", b"345").unwrap();
    let stats = cache.stats().unwrap();
    assert_eq!(stats.path, dir.path().join(DB).display().to_string());
    assert_eq!(stats.schema, SCHEMA);
    assert_eq!(
        (stats.etags.entries, stats.etags.ledger, stats.etags.flow),
        (2, 1, 1)
    );
    assert_eq!(stats.etags.bytes, (2 + 3 + 2) + (2 + 3 + 3));
    assert_eq!(stats.ttl_secs, 14 * 24 * 3600);
    assert_eq!(stats.cap_bytes, 512 * 1024 * 1024);
}

/// A prune or a clear gives the pages it freed back to the file system:
/// the file shrinks, nothing left on its free list.
#[test]
fn what_s_dropped_is_given_back_to_the_file_system() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open(dir.path());
    let etags = cache.etags(Scope::Flow);
    for i in 0..200 {
        etags
            .put(&format!("https://x/{i}"), "\"1\"", &[b'x'; 5000])
            .unwrap();
    }
    let full = cache.stats().unwrap().file_bytes;
    assert!(full > 200 * 5000, "{full}");
    cache.clear(Table::Etags, &audit()).unwrap();
    let stats = cache.stats().unwrap();
    assert_eq!(stats.free_bytes, 0);
    assert!(
        stats.file_bytes < full / 10,
        "{} of {full}",
        stats.file_bytes
    );

    // Upkeep's prune, too.
    let t = now_ms();
    for i in 0..200 {
        etags
            .put_at(
                &format!("https://x/{i}"),
                "\"1\"",
                &[b'x'; 5000],
                t - 20 * DAY,
            )
            .unwrap();
    }
    assert_eq!(cache.prune_at(t).unwrap().expired, 200);
    assert_eq!(cache.stats().unwrap().free_bytes, 0);
}

/// Processes opening the cache at once, on an empty directory or on a
/// database of another schema, each get a cache that works: none fails to
/// open, so none goes without one.
#[test]
fn opens_at_once_each_get_a_working_cache() {
    for other in [None, Some(SCHEMA + 1)] {
        let dir = tempfile::tempdir().unwrap();
        if let Some(other) = other {
            let cache = open(dir.path());
            cache
                .run(|c| c.pragma_update(None, "user_version", other))
                .unwrap();
        }
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|s| {
            let barrier = &barrier;
            let opened: Vec<_> = (0..8)
                .map(|i| {
                    let dir = dir.path();
                    s.spawn(move || {
                        barrier.wait();
                        let t0 = std::time::Instant::now();
                        let cache = Cache::open(dir).map_err(|e| {
                            format!("open({other:?}) after {:?}: {e}", t0.elapsed())
                        })?;
                        let etags = cache.etags(Scope::Ledger);
                        let url = format!("https://x/{i}");
                        etags
                            .put(&url, "\"1\"", b"1")
                            .map_err(|e| format!("put({other:?}) after {:?}: {e}", t0.elapsed()))?;
                        etags.get(&url).ok_or("not kept".to_owned())
                    })
                })
                .collect();
            for o in opened {
                o.join().unwrap().unwrap();
            }
        });
        let cache = open(dir.path());
        assert_eq!(sql::<i64>(&cache, "PRAGMA user_version"), SCHEMA);
    }
}

/// Concurrent opens into an already-tagged directory (empty DB, rollback-journal
/// DB needing WAL + schema rebuild + VACUUM, or corrupt DB needing recreation)
/// never hit `SQLITE_BUSY` / `"database is locked"` when threads arrive together.
#[test]
fn opens_at_once_behind_barrier_serialize_init_and_healing() {
    #[derive(Clone, Copy, Debug)]
    enum Initial {
        EmptyTagged,
        LegacyDeleteJournal,
        Corrupt,
    }
    for initial in [
        Initial::EmptyTagged,
        Initial::LegacyDeleteJournal,
        Initial::Corrupt,
    ] {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(TAG), TAGGED).unwrap();
        match initial {
            Initial::EmptyTagged => {}
            Initial::LegacyDeleteJournal => {
                let conn = Connection::open(dir.path().join(DB)).unwrap();
                conn.pragma_update(None, "auto_vacuum", "NONE").unwrap();
                conn.pragma_update(None, "journal_mode", "DELETE").unwrap();
                conn.execute_batch("CREATE TABLE old_t (x INTEGER); INSERT INTO old_t VALUES (1);")
                    .unwrap();
            }
            Initial::Corrupt => {
                fs::write(dir.path().join(DB), b"not a sqlite database".repeat(128)).unwrap();
            }
        }
        let n = 16;
        let barrier = std::sync::Barrier::new(n);
        std::thread::scope(|s| {
            let barrier = &barrier;
            let opened: Vec<_> = (0..n)
                .map(|i| {
                    let dir = dir.path();
                    s.spawn(move || {
                        barrier.wait();
                        let t0 = std::time::Instant::now();
                        let cache = Cache::open(dir).map_err(|e| {
                            format!("{initial:?} thread {i} open after {:?}: {e}", t0.elapsed())
                        })?;
                        let etags = cache.etags(Scope::Ledger);
                        let url = format!("https://x/{i}");
                        etags.put(&url, "\"1\"", b"1").map_err(|e| {
                            format!("{initial:?} thread {i} put after {:?}: {e}", t0.elapsed())
                        })?;
                        etags
                            .get(&url)
                            .ok_or_else(|| format!("{initial:?} thread {i} not kept"))
                    })
                })
                .collect();
            for o in opened {
                o.join().unwrap().unwrap();
            }
        });
        let cache = open(dir.path());
        assert_eq!(sql::<i64>(&cache, "PRAGMA user_version"), SCHEMA);
        assert_eq!(sql::<i64>(&cache, "PRAGMA auto_vacuum"), 2);
        assert_eq!(sql::<String>(&cache, "PRAGMA journal_mode"), "wal");
    }
}

/// A directory already its reader's alone isn't changed: no chmod, so one
/// another user owns, already so, opens as it is. A chmod would clear the
/// sticky bit.
#[test]
fn a_cache_already_its_readers_alone_is_left_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let at = dir.path().join("cache");
    fs::create_dir(&at).unwrap();
    fs::set_permissions(&at, fs::Permissions::from_mode(0o1700)).unwrap();
    open(&at);
    let mode = fs::metadata(&at).unwrap().permissions().mode();
    assert_eq!(mode & 0o7777, 0o1700, "chmod-ed: {mode:o}");
}

/// Hot cache hits within an hour stay read-only (no `UPDATE` or WAL write
/// lock); once an entry is at least an hour old, a hit refreshes `last_used_at`.
#[test]
fn etag_get_only_updates_last_used_at_after_one_hour() {
    let dir = tempfile::tempdir().unwrap();
    let cache = open(dir.path());
    let etags = cache.etags(Scope::Flow);
    let t0 = now_ms();
    etags.put_at("https://x/hot", "\"1\"", b"[1]", t0).unwrap();

    // Hold an exclusive write lock on a sibling connection: a hot read under
    // 1h must succeed without attempting any SQLite write.
    let writer = Connection::open(dir.path().join(DB)).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert_eq!(
        etags.get_at("https://x/hot", t0 + etags::TOUCH_INTERVAL_MS - 1),
        Some(("\"1\"".into(), b"[1]".to_vec()))
    );
    writer.execute_batch("ROLLBACK").unwrap();
    assert_eq!(
        cache
            .etag_entry(Scope::Flow, "https://x/hot")
            .unwrap()
            .unwrap()
            .0
            .last_used_at,
        t0
    );

    // At exactly 1h elapsed, reading refreshes `last_used_at`.
    let t1 = t0 + etags::TOUCH_INTERVAL_MS;
    assert_eq!(
        etags.get_at("https://x/hot", t1),
        Some(("\"1\"".into(), b"[1]".to_vec()))
    );
    assert_eq!(
        cache
            .etag_entry(Scope::Flow, "https://x/hot")
            .unwrap()
            .unwrap()
            .0
            .last_used_at,
        t1
    );

    // Subsequent reads within the next hour leave `last_used_at` at `t1`.
    assert!(etags.get_at("https://x/hot", t1 + 60_000).is_some());
    assert_eq!(
        cache
            .etag_entry(Scope::Flow, "https://x/hot")
            .unwrap()
            .unwrap()
            .0
            .last_used_at,
        t1
    );
}

/// `cache.db` and its SQLite sidecars are created mode `0600`, widened files
/// are tightened, and symlinked or hard-linked files/directories are refused.
#[test]
fn cache_db_and_sidecars_are_private_and_refuse_symlinks_and_hardlinks() {
    let dir = tempfile::tempdir().unwrap();
    let at = dir.path().join("cache");
    let cache = open(&at);
    cache
        .etags(Scope::Flow)
        .put("https://x/a", "\"1\"", b"1")
        .unwrap();
    for suffix in private::DB_SUFFIXES {
        let path = private::db_file(&at.join(DB), suffix);
        if path.exists() {
            let mode = fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{}: {mode:o}", path.display());
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        }
    }
    drop(cache);

    // Reopening tightens widened db and sidecar files back to 0600.
    let _reopened = open(&at);
    for suffix in private::DB_SUFFIXES {
        let path = private::db_file(&at.join(DB), suffix);
        if path.exists() {
            let mode = fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "after reopen {}: {mode:o}", path.display());
        }
    }

    // A symlinked cache directory is refused.
    let target_dir = dir.path().join("real-dir");
    fs::create_dir(&target_dir).unwrap();
    let link_dir = dir.path().join("link-dir");
    std::os::unix::fs::symlink(&target_dir, &link_dir).unwrap();
    let err = Cache::open(&link_dir).err().expect("symlink dir refused");
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
    assert!(!target_dir.join(DB).exists());

    // A symlinked cache.db or sidecar is refused without touching target.
    for suffix in ["", "-wal", "-shm"] {
        let d = tempfile::tempdir().unwrap();
        let outside = d.path().join("outside");
        let planted = private::db_file(&d.path().join(DB), suffix);
        std::os::unix::fs::symlink(&outside, &planted).unwrap();
        let err = Cache::open(d.path()).err().expect("symlink db refused");
        assert_eq!(
            err.kind(),
            io::ErrorKind::PermissionDenied,
            "suffix={suffix}: {err}"
        );
        assert!(!outside.exists(), "followed symlink for suffix={suffix}");
    }

    // A hard-linked cache.db is refused.
    let hd = tempfile::tempdir().unwrap();
    let _c = open(hd.path());
    fs::hard_link(hd.path().join(DB), hd.path().join("other")).unwrap();
    let err = Cache::open(hd.path()).err().expect("hardlink refused");
    assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
}
