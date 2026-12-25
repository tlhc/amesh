use super::*;

fn pragma(hub: &Hub, name: &str) -> i64 {
    hub.db
        .pragma_query_value(None, name, |row| row.get(0))
        .unwrap()
}

fn holds(file: &[u8], text: &[u8]) -> bool {
    file.windows(text.len()).any(|window| window == text)
}

/* 200 jobs that ended long enough ago for the next sweep to delete them; the history of
the first has expired as well */
fn ended_jobs(hub: &mut Hub) {
    let now = now_unix();
    let ended = now - JOB_KEEP_SECS - 60;
    for n in 0..200 {
        let id = format!("job-{n}");
        let finished_at = if n == 0 {
            now - job_history::KEEP_SECS - 60
        } else {
            ended
        };
        let job: Job = serde_json::from_value(json!({"job_id": id, "title": "t",
            "prompt": format!("gone-{n} {}", "x".repeat(4000)), "path": "/tmp",
            "backend": "pi", "state": "done", "finished_at": finished_at}))
        .unwrap();
        hub.jobs.insert(id, job);
    }
    persist(hub).unwrap();
    hub.db
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
}

/* free pages that no sweep made; returns how many */
fn junk(hub: &Hub) -> i64 {
    hub.db
        .execute_batch("CREATE TABLE junk(body TEXT);")
        .unwrap();
    for _ in 0..50 {
        hub.db
            .execute("INSERT INTO junk VALUES (?1)", ["x".repeat(4000)])
            .unwrap();
    }
    hub.db.execute("DELETE FROM junk", []).unwrap();
    let free = pragma(hub, "freelist_count");
    assert!(free > 10, "{free} free pages to start from");
    free
}

/* the ticks that follow a sweep, until they have nothing left to do */
fn give_back(hub: &mut Hub) {
    for _ in 0..10_000 {
        if !hub.reclaim {
            return;
        }
        reclaim_step(hub);
    }
    panic!("the ticks never finished giving pages back");
}

#[test]
fn the_state_file_gives_back_what_a_sweep_deletes() {
    let path = temp_state("vacuum");
    let mut hub = Hub::open(&path).unwrap();
    let baseline = pragma(&hub, "page_count");
    let baseline_bytes = baseline as u64 * pragma(&hub, "page_size") as u64;
    ended_jobs(&mut hub);
    give_back(&mut hub);
    let full = pragma(&hub, "page_count");
    let size = fs::metadata(&path).unwrap().len();
    advance_jobs(&mut hub);
    assert!(hub.jobs.is_empty(), "the sweep deleted the ended jobs");
    assert!(
        job_history::read(&hub.db, "job-0", None).is_err(),
        "expired history survived the sweep"
    );
    assert!(
        job_history::read(&hub.db, "job-1", None).is_ok(),
        "the sweep deleted unexpired history"
    );
    assert!(
        hub.reclaim && pragma(&hub, "page_count") == full,
        "the sweep leaves the freed pages to the ticks"
    );
    give_back(&mut hub);
    let left = pragma(&hub, "page_count");
    assert!(
        pragma(&hub, "freelist_count") == 0 && (left - baseline) * 10 < full - baseline,
        "{left} of {full} pages kept after the sweep"
    );
    let now = fs::metadata(&path).unwrap().len();
    assert!(
        now.saturating_sub(baseline_bytes) * 10 < size - baseline_bytes,
        "the file itself shrinks: {now} of {size} bytes"
    );
    assert_eq!(pragma(&hub, "journal_size_limit"), WAL_LIMIT);
}

#[test]
fn a_step_whose_time_is_up_still_gives_back_one_page() {
    let path = temp_state("step");
    let mut hub = Hub::open(&path).unwrap();
    let free = junk(&hub);
    assert_eq!(reclaim(&mut hub.db, Duration::ZERO), Ok(true));
    assert_eq!(
        pragma(&hub, "freelist_count"),
        free - 1,
        "one page, and it stays given back"
    );
    assert_eq!(reclaim(&mut hub.db, Duration::from_secs(60)), Ok(true));
    assert_eq!(pragma(&hub, "freelist_count"), 0, "time for all of them");
    assert_eq!(
        reclaim(&mut hub.db, Duration::ZERO),
        Ok(false),
        "the log is written back and nothing is left"
    );
}

#[test]
fn a_reader_on_an_older_snapshot_keeps_the_ticks_waiting() {
    let path = temp_state("pinned");
    let mut hub = Hub::open(&path).unwrap();
    ended_jobs(&mut hub);
    let size = fs::metadata(&path).unwrap().len();
    let reader = Connection::open(&path).unwrap();
    reader
        .execute_batch("BEGIN; SELECT count(*) FROM jobs;")
        .unwrap();
    advance_jobs(&mut hub);
    for _ in 0..10_000 {
        if pragma(&hub, "freelist_count") == 0 {
            break;
        }
        reclaim_step(&mut hub);
    }
    for _ in 0..3 {
        reclaim_step(&mut hub);
    }
    assert!(
        hub.reclaim && fs::metadata(&path).unwrap().len() == size,
        "the log cannot be written back past the reader"
    );
    reader.execute_batch("ROLLBACK").unwrap();
    reclaim_step(&mut hub);
    assert!(!hub.reclaim, "released, the next tick finishes");
    assert!(fs::metadata(&path).unwrap().len() * 2 < size);
}

unsafe extern "C" fn refuse(_: *mut std::ffi::c_void) -> std::ffi::c_int {
    1
}

#[test]
fn a_step_that_cannot_commit_is_tried_again() {
    let path = temp_state("refused");
    let mut hub = Hub::open(&path).unwrap();
    let free = junk(&hub);
    hub.reclaim = true;
    unsafe {
        rusqlite::ffi::sqlite3_commit_hook(hub.db.handle(), Some(refuse), std::ptr::null_mut());
    }
    assert!(
        reclaim(&mut hub.db, Duration::ZERO).is_err(),
        "a step that stops early still reports the refused commit"
    );
    reclaim_step(&mut hub);
    assert!(
        hub.reclaim && pragma(&hub, "freelist_count") == free,
        "nothing went back, and the next tick tries again"
    );
    assert!(hub.db.is_autocommit(), "no transaction is left open");
    unsafe {
        rusqlite::ffi::sqlite3_commit_hook(hub.db.handle(), None, std::ptr::null_mut());
    }
    give_back(&mut hub);
    assert_eq!(pragma(&hub, "freelist_count"), 0);
}

#[test]
fn a_step_beside_another_writer_does_not_wait_for_it() {
    let path = temp_state("beside");
    let mut hub = Hub::open(&path).unwrap();
    let free = junk(&hub);
    hub.reclaim = true;
    let other = Connection::open(&path).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let started = std::time::Instant::now();
    reclaim_step(&mut hub);
    let took = started.elapsed();
    other.execute_batch("ROLLBACK").unwrap();
    assert!(
        took < Duration::from_secs(1) && hub.reclaim && pragma(&hub, "freelist_count") == free,
        "after {took:?}"
    );
    assert_eq!(
        pragma(&hub, "busy_timeout"),
        BUSY_MS as i64,
        "requests still wait for a writer"
    );
    give_back(&mut hub);
    assert_eq!(pragma(&hub, "freelist_count"), 0);
}

#[test]
fn a_log_the_last_run_left_is_written_back_after_a_start() {
    let path = temp_state("unwritten");
    let mut hub = Hub::open(&path).unwrap();
    ended_jobs(&mut hub);
    let size = fs::metadata(&path).unwrap().len();
    advance_jobs(&mut hub);
    for _ in 0..10_000 {
        if pragma(&hub, "freelist_count") == 0 {
            break;
        }
        reclaim_step(&mut hub);
    }
    assert!(
        hub.reclaim,
        "the pages went back, the log is still to write"
    );
    /* a second connection keeps the closing one from writing the log back, which leaves the
    file as a killed process would */
    let other = Connection::open(&path).unwrap();
    other
        .query_row("SELECT count(*) FROM jobs", [], |row| row.get::<_, i64>(0))
        .unwrap();
    drop(hub);
    let mut hub = Hub::open(&path).unwrap();
    assert!(
        pragma(&hub, "freelist_count") == 0 && fs::metadata(&path).unwrap().len() == size,
        "nothing free, and the file as long as the last run left it"
    );
    give_back(&mut hub);
    assert!(fs::metadata(&path).unwrap().len() * 2 < size);
}

#[test]
fn a_file_that_cannot_give_pages_back_in_steps_stops_the_ticks() {
    let path = temp_state("plain-steps");
    let mut hub = Hub::open(&path).unwrap();
    hub.db
        .execute_batch("PRAGMA auto_vacuum=NONE; VACUUM;")
        .unwrap();
    let free = junk(&hub);
    hub.reclaim = true;
    reclaim_step(&mut hub);
    assert!(!hub.reclaim && pragma(&hub, "freelist_count") == free);
}

#[test]
fn a_whole_rebuild_leaves_the_ticks_only_the_log() {
    let path = temp_state("rebuilt");
    let mut hub = Hub::open(&path).unwrap();
    junk(&hub);
    hub.reclaim = true;
    compact(&hub.db).unwrap();
    reclaim_step(&mut hub);
    assert!(!hub.reclaim && pragma(&hub, "freelist_count") == 0);
}

#[test]
fn expired_history_alone_leaves_pages_to_the_ticks() {
    let path = temp_state("history");
    let mut hub = Hub::open(&path).unwrap();
    give_back(&mut hub);
    hub.db
        .execute(
            "INSERT INTO job_history(job_id,circle,title,created_at,state,finished_at)
             VALUES ('job-old','c','t',1,'done',1)",
            [],
        )
        .unwrap();
    advance_jobs(&mut hub);
    assert!(job_history::read(&hub.db, "job-old", None).is_err());
    assert!(hub.reclaim);
}

#[tokio::test]
async fn gc_gives_the_pages_back_at_once() {
    let (app, inner, path) = test_app_with_hub();
    ended_jobs(&mut *inner.lock().await);
    let size = fs::metadata(&path).unwrap().len();
    let (status, _) = json_req(app, "POST", "/gc", json!({"apply": true})).await;
    assert_eq!(status, StatusCode::OK);
    let hub = inner.lock().await;
    assert!(hub.jobs.is_empty() && pragma(&hub, "freelist_count") == 0);
    assert!(
        fs::metadata(&path).unwrap().len() * 2 < size,
        "the file itself shrinks"
    );
    assert!(!holds(&fs::read(&path).unwrap(), b"gone-17 "));
}

#[tokio::test]
async fn the_scheduler_gives_pages_back_on_its_ticks() {
    let path = temp_state("ticks");
    let app = App {
        inner: Arc::new(Shared::new(Hub::open(&path).unwrap())),
        token: None,
        state_path: path.to_path_buf(),
    };
    ended_jobs(&mut *app.inner.lock().await);
    let size = fs::metadata(&path).unwrap().len();
    let scheduler = run_scheduler(app.clone(), Duration::from_millis(5), || {});
    let given_back = async {
        loop {
            tokio::time::sleep(Duration::from_millis(5)).await;
            let hub = app.inner.lock().await;
            if hub.jobs.is_empty() && !hub.reclaim {
                break;
            }
        }
    };
    tokio::select! {
        _ = scheduler => panic!("scheduler stopped"),
        done = tokio::time::timeout(Duration::from_secs(20), given_back) => {
            done.expect("the ticks never gave the pages back")
        }
    }
    let hub = app.inner.lock().await;
    assert_eq!(pragma(&hub, "freelist_count"), 0);
    assert!(fs::metadata(&path).unwrap().len() * 2 < size);
}

#[tokio::test]
async fn a_job_ack_wakeup_gives_no_pages_back() {
    let path = temp_state("wakes");
    let app = App {
        inner: Arc::new(Shared::new(Hub::open(&path).unwrap())),
        token: None,
        state_path: path.to_path_buf(),
    };
    let (wakes, free) = {
        let mut hub = app.inner.lock().await;
        let free = junk(&hub);
        hub.reclaim = true;
        (hub.job_acks.clone(), free)
    };
    let scheduler = run_scheduler(app.clone(), Duration::from_secs(60), || {});
    tokio::pin!(scheduler);
    for _ in 0..20 {
        wakes.notify_one();
        assert!(futures_util::poll!(&mut scheduler).is_pending());
    }
    let hub = app.inner.lock().await;
    assert!(
        hub.reclaim && pragma(&hub, "freelist_count") == free,
        "only the periodic tick gives pages back"
    );
}

/* every commit waits for the disk, and the hooks wait only seconds for a first start */
#[test]
fn a_new_state_file_is_set_up_in_one_commit() {
    let path = temp_state("setup");
    let _db = open_db(&path, now_unix()).unwrap();
    let wal = fs::read(path.with_extension("db-wal")).unwrap();
    let word = |at: usize| u32::from_be_bytes(wal[at..at + 4].try_into().unwrap());
    /* a header of 32 bytes, then frames of 24 bytes and a page; only the last frame of a
    commit gives the size of the file */
    let frame = 24 + word(8) as usize;
    let commits = (32..wal.len())
        .step_by(frame)
        .filter(|at| word(at + 4) != 0)
        .count();
    assert_eq!(commits, 1);
}

#[test]
fn a_new_state_file_gives_pages_back_in_steps() {
    let path = temp_state("new");
    let mut hub = Hub::open(&path).unwrap();
    assert_eq!(pragma(&hub, "auto_vacuum"), 2);
    assert_eq!(pragma(&hub, "freelist_count"), 0);
    reclaim_step(&mut hub);
    assert!(!hub.reclaim, "one tick finds nothing left to do");
}

#[test]
fn a_state_file_with_plain_pages_is_switched_once() {
    let path = temp_state("plain");
    let rows: Vec<String> = (0..50)
        .map(|n| format!("kept-{n} {}", "x".repeat(4000)))
        .collect();
    {
        let db = Connection::open(&path).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE kept(body TEXT);")
            .unwrap();
        for row in &rows {
            db.execute("INSERT INTO kept VALUES (?1)", [row]).unwrap();
        }
    }
    let hub = Hub::open(&path).unwrap();
    assert_eq!(pragma(&hub, "auto_vacuum"), 2);
    let kept: Vec<String> = hub
        .db
        .prepare("SELECT body FROM kept ORDER BY rowid")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(kept, rows, "the rows come through the switch");
    drop(hub);
    /* switching again would need the write lock another connection now holds */
    let other = Connection::open(&path).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let started = std::time::Instant::now();
    let again = open_db(&path, now_unix());
    let took = started.elapsed();
    other.execute_batch("ROLLBACK").unwrap();
    assert!(
        again.is_ok() && took < Duration::from_secs(2),
        "reopened after {took:?}: {:?}",
        again.err()
    );
}

#[test]
fn a_file_left_in_full_auto_vacuum_is_switched_to_steps() {
    let path = temp_state("full");
    {
        let db = Connection::open(&path).unwrap();
        db.execute_batch("PRAGMA auto_vacuum=FULL; PRAGMA journal_mode=WAL; CREATE TABLE t(x);")
            .unwrap();
    }
    let hub = Hub::open(&path).unwrap();
    assert_eq!(pragma(&hub, "auto_vacuum"), 2);
}

#[test]
fn free_pages_the_last_run_left_go_back_in_steps() {
    let path = temp_state("left");
    let free = junk(&Hub::open(&path).unwrap());
    let mut hub = Hub::open(&path).unwrap();
    assert!(
        hub.reclaim && pragma(&hub, "freelist_count") == free,
        "the start leaves them to the ticks"
    );
    give_back(&mut hub);
    assert_eq!(pragma(&hub, "freelist_count"), 0);
}

#[test]
fn an_older_state_file_is_compacted_once() {
    let path = temp_state("compact");
    {
        let db = Connection::open(&path).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE junk(body TEXT);")
            .unwrap();
        for n in 0..200 {
            let row = format!("gone-{n} {}", "x".repeat(4000));
            db.execute("INSERT INTO junk VALUES (?1)", [row]).unwrap();
        }
        db.execute("DELETE FROM junk", []).unwrap();
    }
    let before = fs::metadata(&path).unwrap().len();
    let hub = Hub::open(&path).unwrap();
    let after = fs::metadata(&path).unwrap().len();
    let empty = Hub::open(&temp_state("empty")).unwrap();
    let baseline = (pragma(&empty, "page_count") + 1) as u64 * pragma(&empty, "page_size") as u64;
    assert!(
        after.saturating_sub(baseline) * 10 < before - baseline,
        "{after} of {before} bytes, {baseline} bytes for empty tables and the junk table"
    );
    let wal = fs::metadata(path.with_extension("db-wal")).map_or(0, |meta| meta.len());
    assert_eq!(wal, 0, "the log is cut back after the compaction");
    let text = fs::read(&path).unwrap();
    assert!(
        !holds(&text, b"gone-17 "),
        "deleted rows are no longer readable in the file"
    );
    assert_eq!(pragma(&hub, "auto_vacuum"), 2, "compacted and switched");
    drop(hub);
    /* compacting again would need the write lock another connection now holds */
    let other = Connection::open(&path).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let started = std::time::Instant::now();
    let again = open_db(&path, now_unix());
    let took = started.elapsed();
    other.execute_batch("ROLLBACK").unwrap();
    assert!(
        again.is_ok() && took < Duration::from_secs(2),
        "reopened after {took:?}: {:?}",
        again.err()
    );
}

#[test]
fn a_compacted_state_file_opens_beside_another_writer() {
    let path = temp_state("writer");
    drop(Hub::open(&path).unwrap());
    let other = Connection::open(&path).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let started = std::time::Instant::now();
    let opened = open_db(&path, now_unix());
    let took = started.elapsed();
    other.execute_batch("ROLLBACK").unwrap();
    assert!(
        opened.is_ok() && took < Duration::from_secs(2),
        "{:?} after {took:?}",
        opened.err()
    );
}

#[test]
fn a_log_a_reader_still_holds_is_reported_not_cut() {
    let path = temp_state("reader");
    let db = open_db(&path, now_unix()).unwrap();
    db.busy_timeout(Duration::from_millis(50)).unwrap();
    let reader = Connection::open(&path).unwrap();
    reader
        .execute_batch("BEGIN; SELECT count(*) FROM peers;")
        .unwrap();
    db.execute_batch("CREATE TABLE later(x); INSERT INTO later VALUES (1);")
        .unwrap();
    let held = cut_back_log(&db);
    assert!(
        held.as_ref().is_err_and(|error| error.contains("in use")),
        "{held:?}"
    );
    reader.execute_batch("ROLLBACK").unwrap();
    assert_eq!(cut_back_log(&db), Ok(()));
    let wal = fs::metadata(path.with_extension("db-wal")).map_or(0, |meta| meta.len());
    assert_eq!(wal, 0, "released, the log is cut back");
}
