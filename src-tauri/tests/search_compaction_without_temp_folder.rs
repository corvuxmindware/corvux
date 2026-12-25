//! The daily compaction of `search.db` must work without a temporary folder.
//!
//! `VACUUM` writes a scratch copy of the database to SQLite's temporary folder.
//! Android has none of the folders SQLite tries, so there it failed with
//! "disk I/O error" at every launch and the file never shrank (OnePlus 7,
//! 2026-12-22).
//!
//! One test in its own process: the temporary folder is a setting of the whole
//! process, so it would disturb other tests. SQLite falls back to `/tmp` on
//! Linux, so only Windows can show the failure; elsewhere this checks that
//! compaction works.

use corvux_lib::db::search_db::SearchDb;

#[test]
fn compaction_works_when_the_temp_folder_is_missing() {
    let dir = tempfile::tempdir().expect("db dir");
    let db = SearchDb::init(dir.path()).expect("open search.db");

    // More text than SQLite keeps in memory (about 2 MB) before it needs the
    // scratch file. Every note differs, so nothing is merged away.
    let notes: Vec<(String, String)> = (0..400)
        .map(|n| {
            let body: String = (0..1500).map(|w| format!("w{n}x{w} ")).collect();
            (format!("note-{n}.md"), body)
        })
        .collect();
    db.bulk_upsert(&notes).expect("index notes");
    for n in 0..200 {
        db.remove_note(&format!("note-{n}.md"))
            .expect("remove note");
    }

    let gone = dir.path().join("gone");
    std::fs::create_dir(&gone).expect("create temp folder");
    let other = sqlite::open(":memory:").expect("second connection");
    other
        .execute(format!(
            "PRAGMA temp_store_directory = '{}';",
            gone.display()
        ))
        .expect("choose the temp folder");
    std::fs::remove_dir(&gone).expect("remove temp folder");
    if cfg!(windows) {
        let direct = sqlite::open(dir.path().join("search.db")).expect("third connection");
        assert!(
            direct.execute("VACUUM;").is_err(),
            "premise: a plain VACUUM fails without a temporary folder"
        );
    }

    let file = dir.path().join("search.db");
    let before = std::fs::metadata(&file).expect("size before").len();
    db.run_maintenance().expect("compaction");
    drop(db);
    let after = std::fs::metadata(&file).expect("size after").len();

    assert!(after < before, "file did not shrink: {before} -> {after}");
    let db = SearchDb::init(dir.path()).expect("reopen");
    assert_eq!(db.note_count().expect("count"), 200);
    assert_eq!(db.search("w300x7").expect("search").len(), 1);
}
