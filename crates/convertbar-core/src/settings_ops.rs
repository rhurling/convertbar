use rusqlite::params;

use crate::ctx::Ctx;
use crate::events::EventSinkExt;
use crate::types::Settings;

/// The output-filename suffix template applied to a preset the user has never
/// customized. Single source of truth for both the settings UI (`get_preset_suffix`)
/// and the conversion output-naming path (`commands::queue`), so an unconfigured
/// preset can never silently fall back to an empty (in-place re-encode) suffix.
pub const DEFAULT_SUFFIX_TEMPLATE: &str = ".{resolution}-{codec}";

/// The stored suffix template for `preset`, or [`DEFAULT_SUFFIX_TEMPLATE`] when the
/// preset has no row yet. An explicitly-stored empty string is preserved (a deliberate
/// in-place-encode choice) rather than treated as unset.
pub fn read_suffix_template(conn: &rusqlite::Connection, preset: &str) -> String {
    match conn.query_row(
        "SELECT suffix FROM preset_suffixes WHERE preset_name = ?1",
        params![preset],
        |row| row.get::<_, String>(0),
    ) {
        Ok(suffix) => suffix,
        Err(_) => DEFAULT_SUFFIX_TEMPLATE.to_string(),
    }
}

/// Persists `preset`'s output-filename suffix override (upserting `preset_suffixes`). Moved
/// from the desktop command layer so the server routes can call it too.
pub fn set_preset_suffix(ctx: &Ctx, preset: &str, suffix: &str) -> Result<(), String> {
    let conn = ctx.db.lock().map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO preset_suffixes (preset_name, suffix) VALUES (?1, ?2) ON CONFLICT(preset_name) DO UPDATE SET suffix = ?2",
        params![preset, suffix],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub const ALLOWED_KEYS: &[&str] = &[
    "preset",
    "cleanup_mode",
    "launch_at_login",
    "handbrake_path",
    "menubar_show_percent",
    "menubar_show_eta",
    "menubar_show_queue",
    "menubar_show_filename",
    "menubar_show_fps",
    "notifications_per_file",
    "notifications_errors_only",
    "notifications_queue_done",
    "skip_already_converted",
    "skip_by_source_media",
    "watch_skip_marker",
    "low_disk_min_gb",
    "remote_ram_disk_gb",
    "bad_source_action",
    "update_mode",
    "history_show_duration",
    "encode_priority",
    "post_convert_webhook_url",
    "post_convert_webhook_headers",
    "post_convert_webhook_body",
    "queue_drained_webhook_url",
    "queue_drained_webhook_headers",
    "queue_drained_webhook_body",
    "hook_path_map",
    "hook_timeout_seconds",
];

/// The RAM disk size in GB. Anything that is no number, or under 0, is 0 (off).
pub fn normalize_ram_disk_gb(value: &str) -> f64 {
    value
        .trim()
        .parse()
        .ok()
        .filter(|gb: &f64| gb.is_finite() && *gb > 0.0)
        .unwrap_or(0.0)
}

/// Coerce a stored `bad_source_action` to a known value. Anything other than an exact
/// "delete" reads as "trash": a corrupted, empty, or future value must never silently
/// escalate to permanent deletion.
pub fn normalize_bad_source_action(value: &str) -> &'static str {
    if value == "delete" {
        "delete"
    } else {
        "trash"
    }
}

/// Coerce a stored `cleanup_mode` to a known value. Exactly `"keep"` or `"delete"` pass
/// through; anything else — corrupted, empty, or written by a newer version — reads as
/// `"trash"`, which is what every pre-existing row already means. Sibling of
/// [`normalize_bad_source_action`].
pub fn normalize_cleanup_mode(value: &str) -> &'static str {
    match value {
        "keep" => "keep",
        "delete" => "delete",
        _ => "trash",
    }
}

/// The stored `cleanup_mode`, normalized. The single read path — `converter` and
/// `queue_ops` both go through this so no call site ever string-compares a raw column.
pub fn read_cleanup_mode(conn: &rusqlite::Connection) -> String {
    let raw: String = conn
        .query_row(
            "SELECT value FROM settings WHERE key = 'cleanup_mode'",
            [],
            |row| row.get(0),
        )
        .unwrap_or_default();
    normalize_cleanup_mode(&raw).to_string()
}

/// The stored `encode_priority`, normalized. The single read path, so no call site ever
/// string-compares a raw column. An absent row reads as `Normal`: core seeds no default for
/// this key, because the default is head-dependent (fresh desktop installs get `low`, the
/// server head gets `normal`) and core is head-agnostic.
pub fn read_encode_priority(conn: &rusqlite::Connection) -> crate::priority::EncodePriority {
    let raw: String = conn
        .query_row(
            "SELECT value FROM settings WHERE key = 'encode_priority'",
            [],
            |row| row.get(0),
        )
        .unwrap_or_default();
    crate::priority::normalize_encode_priority(&raw)
}

/// Reads every stored setting into a [`Settings`] snapshot, falling back to defaults for keys
/// that have no row yet. `launch_at_login` is the *stored* value here — on desktop the autostart
/// plugin is the actual source of truth, and the desktop wrapper overlays that on top.
pub fn get_settings(ctx: &Ctx) -> Result<Settings, String> {
    let conn = ctx.db.lock().map_err(|e| e.to_string())?;

    let mut stmt = conn
        .prepare("SELECT key, value FROM settings")
        .map_err(|e| e.to_string())?;

    let mut preset = String::new();
    let mut cleanup_mode = String::new();
    let mut launch_at_login = false;
    let mut handbrake_path = String::new();
    let mut menubar_show_percent = true;
    let mut menubar_show_eta = true;
    let mut menubar_show_queue = false;
    let mut menubar_show_filename = false;
    let mut menubar_show_fps = false;
    let mut notifications_per_file = true;
    let mut notifications_errors_only = false;
    let mut notifications_queue_done = true;
    let mut skip_already_converted = false;
    let mut skip_by_source_media = false;
    let mut watch_skip_marker = String::new();
    let mut low_disk_min_gb: f64 = 0.0;
    let mut remote_ram_disk_gb: f64 = 0.0;
    let mut bad_source_action = String::from("trash");
    // Stored raw: the coercion of an unknown value to Automatic is desktop-updater policy and
    // lives in the shell (`commands::settings::get_settings`), like `launch_at_login`.
    let mut update_mode = String::from("automatic");
    let mut history_show_duration = true;
    let mut encode_priority = String::from("normal");
    let mut post_convert_webhook_url = String::new();
    let mut post_convert_webhook_headers = String::new();
    let mut post_convert_webhook_body = String::new();
    let mut queue_drained_webhook_url = String::new();
    let mut queue_drained_webhook_headers = String::new();
    let mut queue_drained_webhook_body = String::new();
    let mut hook_path_map = String::new();
    let mut hook_timeout_seconds = String::from("30");

    let rows = stmt
        .query_map([], |row| {
            let key: String = row.get(0)?;
            let value: String = row.get(1)?;
            Ok((key, value))
        })
        .map_err(|e| e.to_string())?;

    for row in rows {
        let (key, value) = row.map_err(|e| e.to_string())?;
        match key.as_str() {
            "preset" => preset = value,
            "cleanup_mode" => cleanup_mode = normalize_cleanup_mode(&value).to_string(),
            "launch_at_login" => launch_at_login = value == "true",
            "handbrake_path" => handbrake_path = value,
            "menubar_show_percent" => menubar_show_percent = value == "true",
            "menubar_show_eta" => menubar_show_eta = value == "true",
            "menubar_show_queue" => menubar_show_queue = value == "true",
            "menubar_show_filename" => menubar_show_filename = value == "true",
            "menubar_show_fps" => menubar_show_fps = value == "true",
            "notifications_per_file" => notifications_per_file = value == "true",
            "notifications_errors_only" => notifications_errors_only = value == "true",
            "notifications_queue_done" => notifications_queue_done = value == "true",
            "skip_already_converted" => skip_already_converted = value == "true",
            "skip_by_source_media" => skip_by_source_media = value == "true",
            "watch_skip_marker" => watch_skip_marker = value,
            "low_disk_min_gb" => low_disk_min_gb = value.parse().unwrap_or(0.0),
            "remote_ram_disk_gb" => remote_ram_disk_gb = normalize_ram_disk_gb(&value),
            "bad_source_action" => {
                bad_source_action = normalize_bad_source_action(&value).to_string()
            }
            "update_mode" => update_mode = value,
            "history_show_duration" => history_show_duration = value == "true",
            "encode_priority" => {
                encode_priority = crate::priority::normalize_encode_priority(&value)
                    .as_str()
                    .to_string()
            }
            "post_convert_webhook_url" => post_convert_webhook_url = value,
            "post_convert_webhook_headers" => post_convert_webhook_headers = value,
            "post_convert_webhook_body" => post_convert_webhook_body = value,
            "queue_drained_webhook_url" => queue_drained_webhook_url = value,
            "queue_drained_webhook_headers" => queue_drained_webhook_headers = value,
            "queue_drained_webhook_body" => queue_drained_webhook_body = value,
            "hook_path_map" => hook_path_map = value,
            "hook_timeout_seconds" => hook_timeout_seconds = value,
            _ => {}
        }
    }

    Ok(Settings {
        preset,
        cleanup_mode,
        launch_at_login,
        handbrake_path,
        menubar_show_percent,
        menubar_show_eta,
        menubar_show_queue,
        menubar_show_filename,
        menubar_show_fps,
        notifications_per_file,
        notifications_errors_only,
        notifications_queue_done,
        skip_already_converted,
        skip_by_source_media,
        watch_skip_marker,
        low_disk_min_gb,
        remote_ram_disk_gb,
        bad_source_action,
        update_mode,
        history_show_duration,
        encode_priority,
        post_convert_webhook_url,
        post_convert_webhook_headers,
        post_convert_webhook_body,
        queue_drained_webhook_url,
        queue_drained_webhook_headers,
        queue_drained_webhook_body,
        hook_path_map,
        hook_timeout_seconds,
    })
}

/// Validates `key` against [`ALLOWED_KEYS`] and upserts it into the `settings` table. When
/// `key` is `watch_skip_marker`, also refreshes the running watcher's cached marker so it picks
/// up the change without a restart.
pub fn update_setting(ctx: &Ctx, key: &str, value: &str) -> Result<(), String> {
    if !ALLOWED_KEYS.contains(&key) {
        return Err(format!("Invalid setting key: {}", key));
    }
    {
        let conn = ctx.db.lock().map_err(|e| e.to_string())?;
        conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = ?2",
            params![key, value],
        )
        .map_err(|e| e.to_string())?;
    } // conn must be dropped before refresh_skip_marker: it re-locks ctx.db on this same thread,
      // and std::sync::Mutex is not reentrant — holding the guard here self-deadlocks.

    // Let the running watcher pick up a changed skip-marker name without a restart.
    if key == "watch_skip_marker" {
        crate::watcher::refresh_skip_marker(ctx);
    }

    // Switching to keep makes any queued or paused in-place job impossible (its output IS
    // its source). Drop them here, at the moment the user makes the choice, so no such job
    // can reach the converter and no error row is ever written. (An `encoding` in-place job
    // can't be reached here — that race is closed by process_queue's own backstop.)
    if key == "cleanup_mode" && normalize_cleanup_mode(value) == "keep" {
        let dropped = {
            let conn = ctx.db.lock().map_err(|e| e.to_string())?;
            crate::queue_ops::drop_queued_in_place_jobs(&conn)
        }; // guard released before the emit below — see the comment above.
        if dropped > 0 {
            ctx.events.emit_t("queue-updated", ());
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispose::RecordingDisposer;
    use crate::events::TestSink;
    use rusqlite::Connection;
    use std::sync::Arc;

    fn test_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        crate::db::init_db(&conn).unwrap();
        conn
    }

    /// Same harness as `queue_ops.rs`/`watcher.rs`'s tests: a `Ctx` backed by an in-memory DB, a
    /// `TestSink` for event assertions, and a `RecordingDisposer` (unused here, but required by
    /// `Ctx::new`).
    fn test_ctx(conn: Connection) -> (Arc<Ctx>, Arc<TestSink>, Arc<RecordingDisposer>) {
        let sink = Arc::new(TestSink::default());
        let disposer = Arc::new(RecordingDisposer::default());
        let ctx = Ctx::new(
            conn,
            sink.clone(),
            disposer.clone(),
            Arc::new(crate::handbrake::PanickingLocator),
            crate::hooks::HookSetup {
                runner: Arc::new(crate::hooks::RecordingHookRunner::default()),
                allow_stored_command: true,
            },
        );
        (ctx, sink, disposer)
    }

    #[test]
    fn update_setting_hands_the_connection_back_before_the_hooks_run() {
        // 1.0.0 hung here: `update_setting` held the db guard for its whole body while the
        // `watch_skip_marker` hook re-entered the same mutex via `watcher::refresh_skip_marker`
        // -> `read_skip_marker`. std's Mutex is not reentrant, so that is a self-deadlock rather
        // than a wait. The desktop shell adds more hooks after this returns (autostart sync,
        // `updater::on_mode_changed` -> `emit_state`), all of which re-acquire it too.
        //
        // Run on a worker thread with a bounded join so a regression fails loud instead of
        // hanging the suite — the sibling test below would simply never return.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (ctx, _sink, _d) = test_ctx(test_conn());
            let result = update_setting(&ctx, "watch_skip_marker", ".uploading");
            let _ = tx.send((result, ctx.db.try_lock().is_ok()));
        });
        let (result, lock_free) = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("update_setting deadlocked against its own post-write hook");
        result.unwrap();
        assert!(
            lock_free,
            "a hook running after the write would deadlock on a still-held connection"
        );

        // A failed write must not strand the connection either, or one bad write would hang every
        // later setting change for the rest of the process's life.
        let (ctx, _sink, _d) = test_ctx(Connection::open_in_memory().unwrap());
        assert!(
            update_setting(&ctx, "preset", "Fast 1080p30").is_err(),
            "no settings table: the write must fail"
        );
        assert!(
            ctx.db.try_lock().is_ok(),
            "a rejected write must still release the connection"
        );
    }

    #[test]
    fn switching_to_keep_drops_queued_in_place_jobs() {
        // Run on a worker thread with a bounded join, exactly like the sibling deadlock test
        // above (`update_setting_hands_the_connection_back_before_the_hooks_run`). This hook
        // re-locks ctx.db, so if the write scope's guard ever stops being dropped first, the
        // failure mode is a SELF-DEADLOCK — an unbounded hang that would freeze the whole
        // suite rather than fail. The timeout turns that into a legible failure.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (ctx, sink, _d) = test_ctx(test_conn());
            {
                let conn = ctx.db.lock().unwrap();
                // One in-place job (source == output) and one normal job.
                conn.execute(
                    "INSERT INTO jobs (id, source_path, output_path, preset, status, queue_order, created_at)
                     VALUES ('inplace', '/m/a.mp4', '/m/a.mp4', 'p', 'queued', 0, '2020-01-01T00:00:00Z')",
                    [],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO jobs (id, source_path, output_path, preset, status, queue_order, created_at)
                     VALUES ('normal', '/m/b.mp4', '/m/b-conv.mp4', 'p', 'queued', 1, '2020-01-01T00:00:00Z')",
                    [],
                )
                .unwrap();
                // Not byte-identical, but the same file once normalized (`//` and `/.` collapse
                // under Path comparison) — pins that the filter is is_in_place, not a raw
                // source_path = output_path string/SQL comparison.
                conn.execute(
                    "INSERT INTO jobs (id, source_path, output_path, preset, status, queue_order, created_at)
                     VALUES ('norm', '/m//c.mp4', '/m/./c.mp4', 'p', 'queued', 2, '2020-01-01T00:00:00Z')",
                    [],
                )
                .unwrap();
            }

            let result = update_setting(&ctx, "cleanup_mode", "keep");

            let ids: Vec<String> = ctx
                .db
                .lock()
                .unwrap()
                .prepare("SELECT id FROM jobs ORDER BY id")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            let emits = sink.payloads("queue-updated").len();
            let lock_free = ctx.db.try_lock().is_ok();
            let _ = tx.send((result, ids, emits, lock_free));
        });

        let (result, ids, emits, lock_free) = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("update_setting deadlocked against its own post-write hook");
        result.unwrap();
        assert_eq!(
            ids,
            vec!["normal".to_string()],
            "only the in-place job is dropped"
        );
        // The Queue panel must learn about the removal.
        assert_eq!(emits, 1);
        assert!(
            lock_free,
            "a hook running after the write must not strand the connection"
        );
    }

    // A 'paused' row is never inert: it is only ever written by `control::pause_conversion`,
    // which SIGSTOPs a LIVE child mid-encode (there is no "paused before it started" state, and
    // a crash-surviving paused row is requeued to 'queued' by `recover_interrupted_jobs` before
    // either head's boot-time drop runs). Deleting it here orphans that frozen encode: the
    // converter thread is still inside `child.wait()`, so when the user resumes — after
    // switching back to delete — the encode finishes and really does replace the source
    // in-place, while the completion UPDATE and `record_source_identity` both hit 0 rows. No
    // history row, no `(size, mtime)` fingerprint, so `fetch_skip_sets` never learns the file
    // was converted and a watched folder re-encodes it on the next scan, forever.
    //
    // Leaving the row alone is what makes both endings correct: resume under keep and
    // `process_queue`'s completion backstop discards the temp and deletes the row itself
    // (it re-reads cleanup_mode fresh); resume after switching back to delete and the job
    // completes with full bookkeeping. It also stops the Queue panel from emptying while the
    // frozen encode is still on the CPU.
    #[test]
    fn switching_to_keep_leaves_a_paused_in_place_job_alone() {
        let (ctx, sink, _d) = test_ctx(test_conn());
        {
            let conn = ctx.db.lock().unwrap();
            conn.execute(
                "INSERT INTO jobs (id, source_path, output_path, preset, status, queue_order, created_at)
                 VALUES ('inplace-paused', '/m/a.mp4', '/m/a.mp4', 'p', 'paused', 0, '2020-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
            // A non-in-place paused job must survive the switch untouched.
            conn.execute(
                "INSERT INTO jobs (id, source_path, output_path, preset, status, queue_order, created_at)
                 VALUES ('normal-paused', '/m/b.mp4', '/m/b-conv.mp4', 'p', 'paused', 1, '2020-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
            // A merely-queued in-place job HAS no process behind it, so it is still dropped —
            // this pins that the fix narrowed the status set rather than disabling the drop.
            conn.execute(
                "INSERT INTO jobs (id, source_path, output_path, preset, status, queue_order, created_at)
                 VALUES ('inplace-queued', '/m/c.mp4', '/m/c.mp4', 'p', 'queued', 2, '2020-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
        }

        update_setting(&ctx, "cleanup_mode", "keep").unwrap();

        let ids: Vec<String> = ctx
            .db
            .lock()
            .unwrap()
            .prepare("SELECT id FROM jobs ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            ids,
            vec!["inplace-paused".to_string(), "normal-paused".to_string()],
            "THE POINT OF THIS TEST: the paused in-place job's encode is frozen, not finished — \
             deleting its row strands the encode and loses the fingerprint that keeps a watched \
             folder from re-converting the file forever"
        );
        assert_eq!(
            sink.payloads("queue-updated").len(),
            1,
            "the queued in-place job really was dropped"
        );
    }

    #[test]
    fn switching_to_delete_leaves_queued_in_place_jobs_alone() {
        let (ctx, sink, _d) = test_ctx(test_conn());
        {
            let conn = ctx.db.lock().unwrap();
            conn.execute(
                "INSERT INTO jobs (id, source_path, output_path, preset, status, queue_order, created_at)
                 VALUES ('inplace', '/m/a.mp4', '/m/a.mp4', 'p', 'queued', 0, '2020-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
        }

        update_setting(&ctx, "cleanup_mode", "delete").unwrap();

        let conn = ctx.db.lock().unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM jobs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1, "in-place jobs are only impossible under keep");
        // NOTE: this does NOT reach (and so cannot pin) the `if dropped > 0` guard at :214 —
        // value is "delete" here, so the outer `key == "cleanup_mode" && ... == "keep"` gate
        // above it is false and the whole drop block, guard included, is never entered. This
        // assertion passes whether the guard exists or not. See
        // `switching_to_keep_with_nothing_to_drop_does_not_emit` below for a scenario that
        // actually enters the keep branch with dropped == 0.
        assert_eq!(sink.payloads("queue-updated").len(), 0);
    }

    #[test]
    fn switching_to_keep_with_nothing_to_drop_does_not_emit() {
        // Pins the `if dropped > 0` guard at :214 for real, unlike the sibling test above:
        // this writes "keep", so the gate at :209 IS true, the drop block runs, and
        // drop_queued_in_place_jobs genuinely returns 0 (the only queued job is NOT in-place).
        // A regression that deletes the guard (always emit) must turn this red.
        let (ctx, sink, _d) = test_ctx(test_conn());
        {
            let conn = ctx.db.lock().unwrap();
            conn.execute(
                "INSERT INTO jobs (id, source_path, output_path, preset, status, queue_order, created_at)
                 VALUES ('normal', '/m/b.mp4', '/m/b-conv.mp4', 'p', 'queued', 0, '2020-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
        }

        update_setting(&ctx, "cleanup_mode", "keep").unwrap();

        let conn = ctx.db.lock().unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM jobs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1, "the non-in-place job is untouched");
        assert_eq!(
            sink.payloads("queue-updated").len(),
            0,
            "dropped == 0 must not emit — the case switching_to_delete_... could not reach"
        );
    }

    #[test]
    fn update_mode_is_writable_but_the_internal_updater_keys_are_not() {
        // The Settings UI writes this key via update_setting; the three internal updater keys
        // deliberately are NOT writable this way, so the frontend cannot forge update policy.
        assert!(ALLOWED_KEYS.contains(&"update_mode"));
        assert!(!ALLOWED_KEYS.contains(&"update_skipped_version"));
        assert!(!ALLOWED_KEYS.contains(&"update_notified_version"));
        assert!(!ALLOWED_KEYS.contains(&"update_installed"));
    }

    #[test]
    fn history_show_duration_falls_back_to_true_when_the_row_is_absent() {
        // A DB whose settings row is missing must not silently invert the default. init_db
        // seeds the row, so only deleting it exposes the parser's fallback — and the
        // surrounding initializers are a mix of true and false, so the right value has to
        // be chosen deliberately rather than copied from a neighbour.
        let conn = test_conn();
        conn.execute(
            "DELETE FROM settings WHERE key = 'history_show_duration'",
            [],
        )
        .unwrap();
        let (ctx, _sink, _disposer) = test_ctx(conn);

        assert!(get_settings(&ctx).unwrap().history_show_duration);
    }

    #[test]
    fn a_fresh_db_reports_history_show_duration_true() {
        // The seeded row and the parser must AGREE. The db.rs test pins the stored literal
        // and the test above pins the fallback; this one pins what the frontend actually
        // receives on a first run, which is the claim the whole "defaults on" design rests on.
        let (ctx, _sink, _disposer) = test_ctx(test_conn());

        assert!(get_settings(&ctx).unwrap().history_show_duration);
    }

    #[test]
    fn history_show_duration_is_writable() {
        let (ctx, _sink, _disposer) = test_ctx(test_conn());

        update_setting(&ctx, "history_show_duration", "false").unwrap();

        assert!(!get_settings(&ctx).unwrap().history_show_duration);
    }

    #[test]
    fn update_setting_refreshes_the_watcher_skip_marker() {
        let (ctx, _sink, _d) = test_ctx(test_conn());
        update_setting(&ctx, "watch_skip_marker", ".uploading").unwrap();
        assert_eq!(
            ctx.watcher.skip_marker.lock().unwrap().as_deref(),
            Some(".uploading")
        );
    }

    #[test]
    fn read_suffix_template_returns_default_when_no_row() {
        let conn = test_conn();
        // A preset the user has never configured has no preset_suffixes row; it must
        // fall back to the default template, not to an empty (in-place) suffix.
        assert_eq!(
            read_suffix_template(&conn, "Never Configured Preset"),
            DEFAULT_SUFFIX_TEMPLATE
        );
    }

    #[test]
    fn read_suffix_template_preserves_an_explicit_empty_suffix() {
        let conn = test_conn();
        // An empty stored suffix is a deliberate in-place-encode choice, not "unset".
        conn.execute(
            "INSERT INTO preset_suffixes (preset_name, suffix) VALUES ('P', '')",
            [],
        )
        .unwrap();
        assert_eq!(read_suffix_template(&conn, "P"), "");
    }

    #[test]
    fn read_suffix_template_returns_the_stored_value() {
        let conn = test_conn();
        conn.execute(
            "INSERT INTO preset_suffixes (preset_name, suffix) VALUES ('P', '.custom')",
            [],
        )
        .unwrap();
        assert_eq!(read_suffix_template(&conn, "P"), ".custom");
    }

    #[test]
    fn set_preset_suffix_inserts_then_updates_on_conflict() {
        let (ctx, _sink, _d) = test_ctx(test_conn());

        set_preset_suffix(&ctx, "P", ".custom").unwrap();
        assert_eq!(
            read_suffix_template(&ctx.db.lock().unwrap(), "P"),
            ".custom"
        );

        // A second write for the same preset must update the existing row (ON CONFLICT), not
        // fail on the preset_suffixes UNIQUE constraint or insert a duplicate.
        set_preset_suffix(&ctx, "P", ".updated").unwrap();
        assert_eq!(
            read_suffix_template(&ctx.db.lock().unwrap(), "P"),
            ".updated"
        );
    }

    #[test]
    fn bad_source_action_is_writable_and_unknown_values_fall_back_to_trash() {
        assert!(
            ALLOWED_KEYS.contains(&"bad_source_action"),
            "the Settings UI writes this key via update_setting"
        );
        // Parse fallback: anything that is not exactly "delete" must read as "trash", so a
        // corrupted or future value can never silently upgrade to permanent deletion.
        assert_eq!(normalize_bad_source_action("delete"), "delete");
        assert_eq!(normalize_bad_source_action("trash"), "trash");
        assert_eq!(normalize_bad_source_action(""), "trash");
        assert_eq!(normalize_bad_source_action("DELETE"), "trash");
        assert_eq!(normalize_bad_source_action("nonsense"), "trash");
    }

    #[test]
    fn cleanup_mode_normalizes_to_three_known_values() {
        // Exact matches pass through; everything else reads as "trash". The fallback is
        // deliberately NOT "keep": it preserves the behavior every existing row already has,
        // and mirrors normalize_bad_source_action's convention.
        assert_eq!(normalize_cleanup_mode("keep"), "keep");
        assert_eq!(normalize_cleanup_mode("delete"), "delete");
        assert_eq!(normalize_cleanup_mode("trash"), "trash");
        assert_eq!(normalize_cleanup_mode(""), "trash");
        assert_eq!(normalize_cleanup_mode("KEEP"), "trash");
        assert_eq!(normalize_cleanup_mode("nonsense"), "trash");
    }

    #[test]
    fn read_encode_priority_defaults_to_normal_when_the_row_is_absent() {
        let conn = test_conn();
        // init_db deliberately does NOT seed this key: the default is head-dependent, and core
        // is head-agnostic. An absent row must therefore be the safe tier, not a panic.
        assert_eq!(
            crate::priority::EncodePriority::Normal,
            read_encode_priority(&conn)
        );
    }

    #[test]
    fn read_encode_priority_normalizes_what_it_reads() {
        let conn = test_conn();
        for (stored, expected) in [
            ("low", crate::priority::EncodePriority::Low),
            ("idle", crate::priority::EncodePriority::Idle),
            ("normal", crate::priority::EncodePriority::Normal),
            ("", crate::priority::EncodePriority::Normal),
            ("nice-19", crate::priority::EncodePriority::Normal),
        ] {
            conn.execute(
                "INSERT INTO settings (key, value) VALUES ('encode_priority', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = ?1",
                rusqlite::params![stored],
            )
            .unwrap();
            assert_eq!(
                expected,
                read_encode_priority(&conn),
                "stored {:?} must read as {:?}",
                stored,
                expected
            );
        }
    }

    #[test]
    fn get_settings_returns_a_normalized_encode_priority() {
        let (ctx, _sink, _d) = test_ctx(test_conn());

        // No row yet — the snapshot the UI renders must still be a value it can render.
        assert_eq!(get_settings(&ctx).unwrap().encode_priority, "normal");

        update_setting(&ctx, "encode_priority", "idle").unwrap();
        assert_eq!(get_settings(&ctx).unwrap().encode_priority, "idle");

        // A value written by a newer version must not reach the frontend as-is.
        ctx.db
            .lock()
            .unwrap()
            .execute(
                "UPDATE settings SET value = 'ultra-idle' WHERE key = 'encode_priority'",
                [],
            )
            .unwrap();
        assert_eq!(get_settings(&ctx).unwrap().encode_priority, "normal");
    }

    #[test]
    fn encode_priority_is_an_allowed_key() {
        let (ctx, _sink, _d) = test_ctx(test_conn());
        // update_setting validates the key against ALLOWED_KEYS and nothing else; a key missing
        // from that list is rejected outright, which would make the setting unwritable.
        assert!(update_setting(&ctx, "encode_priority", "low").is_ok());
    }

    #[test]
    fn read_cleanup_mode_normalizes_what_it_reads() {
        let conn = test_conn();
        // init_db seeds 'trash'.
        assert_eq!(read_cleanup_mode(&conn), "trash");

        conn.execute(
            "UPDATE settings SET value = 'keep' WHERE key = 'cleanup_mode'",
            [],
        )
        .unwrap();
        assert_eq!(read_cleanup_mode(&conn), "keep");

        // A corrupted row must never reach a call site as a raw string.
        conn.execute(
            "UPDATE settings SET value = 'garbage' WHERE key = 'cleanup_mode'",
            [],
        )
        .unwrap();
        assert_eq!(read_cleanup_mode(&conn), "trash");
    }

    #[test]
    fn get_settings_normalizes_cleanup_mode() {
        let (ctx, _sink, _d) = test_ctx(test_conn());

        // Default init_db value.
        let settings = get_settings(&ctx).unwrap();
        assert_eq!(settings.cleanup_mode, "trash");

        // Valid value passes through.
        ctx.db
            .lock()
            .unwrap()
            .execute(
                "UPDATE settings SET value = 'keep' WHERE key = 'cleanup_mode'",
                [],
            )
            .unwrap();
        let settings = get_settings(&ctx).unwrap();
        assert_eq!(settings.cleanup_mode, "keep");

        // Corrupted row: the Settings struct must never surface a raw garbage value.
        // It must normalize to trash, just like read_cleanup_mode does.
        ctx.db
            .lock()
            .unwrap()
            .execute(
                "UPDATE settings SET value = 'garbage' WHERE key = 'cleanup_mode'",
                [],
            )
            .unwrap();
        let settings = get_settings(&ctx).unwrap();
        assert_eq!(
            settings.cleanup_mode, "trash",
            "get_settings must normalize corrupted cleanup_mode to trash"
        );
    }

    #[test]
    fn hook_webhook_keys_are_writable_by_the_settings_ui() {
        let (ctx, _sink, _disp) = test_ctx(test_conn());
        for key in [
            "post_convert_webhook_url",
            "post_convert_webhook_headers",
            "post_convert_webhook_body",
            "queue_drained_webhook_url",
            "queue_drained_webhook_headers",
            "queue_drained_webhook_body",
            "hook_path_map",
            "hook_timeout_seconds",
        ] {
            assert!(
                ALLOWED_KEYS.contains(&key),
                "{key} is written by the Settings UI via update_setting"
            );
            assert!(
                update_setting(&ctx, key, "x").is_ok(),
                "{key} should be writable"
            );
        }
    }

    #[test]
    fn command_hook_keys_are_not_writable_over_the_api() {
        // This absence IS the security boundary: update_setting is the only write path behind
        // PUT /api/settings/{key}, so a command key in ALLOWED_KEYS would make the server's
        // auth token the only thing between the network and arbitrary code execution.
        let (ctx, _sink, _disp) = test_ctx(test_conn());
        for key in ["post_convert_command", "queue_drained_command"] {
            assert!(
                !ALLOWED_KEYS.contains(&key),
                "{key} must NOT be remotely writable"
            );
            assert!(update_setting(&ctx, key, "/bin/sh").is_err());
        }
    }

    #[test]
    fn internal_hook_keys_are_not_writable_over_the_api() {
        // Engine-written, like the three updater keys. Both per-mechanism drain watermarks are
        // covered, not just the pre-split key they replaced: a watermark that could be written
        // over the API is a watermark an authenticated user can rewind to replay every job in
        // History at the receiver, or push forward to silence it.
        let (ctx, _sink, _disp) = test_ctx(test_conn());
        for key in [
            "last_queue_drained_at",
            "last_queue_drained_at_webhook",
            "last_queue_drained_at_command",
        ] {
            assert!(
                !ALLOWED_KEYS.contains(&key),
                "{key} must NOT be remotely writable"
            );
            assert!(update_setting(&ctx, key, "2026-01-01T00:00:00+00:00").is_err());
        }
    }

    #[test]
    fn command_hook_keys_do_not_leak_through_get_settings() {
        // The other half of the boundary: get_settings drops keys with no Settings field, so
        // GET /api/settings cannot read the command back out.
        let conn = test_conn();
        for key in [
            "post_convert_command",
            "queue_drained_command",
            "last_queue_drained_at",
            "last_queue_drained_at_webhook",
            "last_queue_drained_at_command",
        ] {
            conn.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, 'SENTINEL')",
                rusqlite::params![key],
            )
            .unwrap();
        }
        let (ctx, _sink, _disp) = test_ctx(conn);
        let settings = get_settings(&ctx).unwrap();
        let json = serde_json::to_string(&settings).unwrap();
        assert!(
            !json.contains("SENTINEL"),
            "a command key leaked into the settings snapshot: {json}"
        );
    }

    #[test]
    fn hook_settings_have_defaults() {
        let (ctx, _sink, _disp) = test_ctx(test_conn());
        let s = get_settings(&ctx).unwrap();
        assert_eq!(s.post_convert_webhook_url, "");
        assert_eq!(s.queue_drained_webhook_url, "");
        assert_eq!(s.hook_path_map, "");
        assert_eq!(s.hook_timeout_seconds, "30");
    }
}
