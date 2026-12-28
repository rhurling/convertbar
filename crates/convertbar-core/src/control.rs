//! Queue control: start/pause/resume/cancel, the pause-after-current fallback, and low-disk
//! status. Moved from the desktop command layer so a future server head can drive the
//! same queue lifecycle through `Ctx` instead.
//!
//! Mid-encode pause (SIGSTOP/SIGCONT) is `#[cfg(unix)]`, not `#[cfg(target_os = "macos")]`:
//! desktop Linux (and a future Linux server head) get true mid-encode pause too. Windows keeps
//! the pause-after-current fallback (`ConverterState::can_pause_process` reports `cfg!(unix)`).

use std::sync::Arc;

use rusqlite::params;

use crate::converter::{self, ConverterState, LowDiskPause, MenuBarUpdate};
use crate::ctx::Ctx;
use crate::events::EventSinkExt;

/// (Re)starts the queue if it isn't already running, clearing any remembered pause first — a
/// user (re)starting the queue (Resume button, or a drag-drop add which routes through this).
pub fn start_queue(ctx: &Arc<Ctx>) -> Result<(), String> {
    // Claim FIRST, then clear the pause, then spawn — rather than the historical
    // check-`is_running`, clear, `run_queue` — for two reasons:
    //
    // 1. `claim_queue_slot` is the single place that decides what a refusal MEANS. A hand-rolled
    //    `is_running` short-circuit here returned Ok silently and recorded nothing, so a file
    //    added through the UI or the HTTP API while the queue was busy — every user-initiated
    //    add goes through this function, `queue_ops::add_files` does not start the queue itself —
    //    was stranded for as long as the run lasted. With a `queue-drained` hook that is minutes,
    //    not milliseconds. Routing through the claim records the refusal, and `process_queue`
    //    picks the work up before it exits.
    // 2. It subsumes the separate install-interlock check this function used to need. That check
    //    existed only because `run_queue`'s claim refused AFTER the paused flag had already been
    //    cleared, leaving the queue neither running nor paused. Claiming before touching the
    //    pause removes the ordering hazard structurally instead of guarding against it — and the
    //    interlock refusal deliberately does NOT record work arriving.
    if !converter::claim_queue_slot(&ctx.converter) {
        return Ok(());
    }

    // The slot is ours from here: `process_queue`'s `RunningGuard` releases it.

    // A user (re)starting the queue — Resume button, or a drag-drop add which routes through
    // startQueue — clears any remembered pause, and takes back the job an outage stopped on.
    let requeued = match ctx.db.lock() {
        Ok(conn) => {
            let requeued = converter::requeue_after_outage(&conn);
            converter::set_queue_paused(&conn, false);
            requeued
        }
        Err(_) => false,
    };
    if requeued {
        ctx.events.emit_t("queue-updated", ());
    }

    converter::spawn_queue_thread(ctx.clone());
    Ok(())
}

pub fn pause_conversion(ctx: &Ctx) -> Result<(), String> {
    // On non-unix, fall back to queue-level pause (pause_after_current)
    if !ConverterState::can_pause_process() {
        *ctx.converter
            .pause_after_current
            .lock()
            .map_err(|e| e.to_string())? = true;
        return Ok(());
    }

    #[cfg(unix)]
    {
        let pid_val = {
            let pid = ctx
                .converter
                .current_pid
                .lock()
                .map_err(|e| e.to_string())?;
            *pid
        };
        let job_id_val = {
            let job_id = ctx
                .converter
                .current_job_id
                .lock()
                .map_err(|e| e.to_string())?;
            job_id.clone()
        };

        if let Some(pid) = pid_val {
            unsafe {
                libc::kill(pid as i32, libc::SIGSTOP);
            }
            *ctx.converter.is_paused.lock().map_err(|e| e.to_string())? = true;

            if let Some(ref job_id) = job_id_val {
                {
                    let db = ctx.db.lock().map_err(|e| e.to_string())?;
                    let _ = db.execute(
                        // started_at is cleared with the status: wall clock cannot exclude the
                        // paused interval, so the measurement is discarded rather than inflated.
                        // resume_conversion deliberately does not re-stamp.
                        "UPDATE jobs SET status = 'paused', started_at = NULL WHERE id = ?1",
                        params![job_id],
                    );
                    // Not `set_queue_paused`: this pause is the user's, so the updater's claim on
                    // the pause state has to be released with it. A drain armed for an "Install
                    // and restart" can still be outstanding here, and on unix the queue thread
                    // stays alive under SIGSTOP so the two persisted stops are indistinguishable —
                    // an install that later failed would lift the pause the user just set.
                    converter::set_user_queue_pause(&db);
                } // db must be dropped before these emits: the tray listener re-locks ctx.db
                  // synchronously on this same thread, and std::sync::Mutex is not reentrant —
                  // holding the guard here self-deadlocks.

                ctx.events.emit_t(
                    "job-status-changed",
                    serde_json::json!({
                        "job_id": job_id,
                        "old_status": "encoding",
                        "new_status": "paused",
                        "status": "paused",
                    }),
                );

                ctx.events.emit_t(
                    "menu-bar-update",
                    MenuBarUpdate {
                        status: "paused".to_string(),
                        percent: None,
                        file_name: None,
                        eta_seconds: None,
                        queue_count: None,
                        fps: None,
                    },
                );
            }
        } else if let Some(ref job_id) = job_id_val {
            // A remote job between its transfers (stat, probe, checksum, finalize) has nothing to
            // freeze: pause after it rather than not at all. A local job keeps today's behaviour.
            let remote = ctx
                .db
                .lock()
                .map_err(|e| e.to_string())?
                .query_row(
                    "SELECT remote_host IS NOT NULL FROM jobs WHERE id = ?1",
                    params![job_id],
                    |r| r.get::<_, bool>(0),
                )
                .unwrap_or(false);
            if remote {
                let mut armed = ctx
                    .converter
                    .pause_after_current
                    .lock()
                    .map_err(|e| e.to_string())?;
                // Already armed by the user's "Pause after this": it stays theirs.
                if !*armed {
                    *armed = true;
                    *ctx.converter
                        .pause_armed_by_pause
                        .lock()
                        .map_err(|e| e.to_string())? = true;
                }
            }
        }
    }
    Ok(())
}

pub fn resume_conversion(ctx: &Ctx) -> Result<(), String> {
    // Resuming un-pauses the queue on either platform; drop the remembered pause.
    if let Ok(conn) = ctx.db.lock() {
        converter::set_queue_paused(&conn, false);
    }

    // On non-unix, cancel the queue-level pause
    if !ConverterState::can_pause_process() {
        *ctx.converter
            .pause_after_current
            .lock()
            .map_err(|e| e.to_string())? = false;
        return Ok(());
    }

    #[cfg(unix)]
    {
        let pid_val = {
            let pid = ctx
                .converter
                .current_pid
                .lock()
                .map_err(|e| e.to_string())?;
            *pid
        };
        let job_id_val = {
            let job_id = ctx
                .converter
                .current_job_id
                .lock()
                .map_err(|e| e.to_string())?;
            job_id.clone()
        };

        if let Some(pid) = pid_val {
            unsafe {
                libc::kill(pid as i32, libc::SIGCONT);
            }
            *ctx.converter.is_paused.lock().map_err(|e| e.to_string())? = false;

            if let Some(ref job_id) = job_id_val {
                let file_name = {
                    let db = ctx.db.lock().map_err(|e| e.to_string())?;
                    let _ = db.execute(
                        "UPDATE jobs SET status = 'encoding' WHERE id = ?1",
                        params![job_id],
                    );

                    let source: Option<String> = db
                        .query_row(
                            "SELECT source_path FROM jobs WHERE id = ?1",
                            params![job_id],
                            |row| row.get(0),
                        )
                        .ok();
                    source.and_then(|p| {
                        std::path::Path::new(&p)
                            .file_name()
                            .and_then(|n| n.to_str())
                            .map(|s| s.to_string())
                    })
                }; // db must be dropped before these emits: the tray listener re-locks ctx.db
                   // synchronously on this same thread for its "encoding" branch, and
                   // std::sync::Mutex is not reentrant — holding the guard here self-deadlocks.

                ctx.events.emit_t(
                    "job-status-changed",
                    serde_json::json!({
                        "job_id": job_id,
                        "old_status": "paused",
                        "new_status": "encoding",
                        "status": "encoding",
                    }),
                );

                ctx.events.emit_t(
                    "menu-bar-update",
                    MenuBarUpdate {
                        status: "encoding".to_string(),
                        percent: None,
                        file_name,
                        eta_seconds: None,
                        queue_count: None,
                        fps: None,
                    },
                );
            }
        } else {
            // Nothing is frozen, so the pause being undone is the one Pause armed between a
            // remote job's transfers — only that one, never the user's own "Pause after this".
            let mut armed = ctx
                .converter
                .pause_after_current
                .lock()
                .map_err(|e| e.to_string())?;
            let mut by_pause = ctx
                .converter
                .pause_armed_by_pause
                .lock()
                .map_err(|e| e.to_string())?;
            if std::mem::replace(&mut *by_pause, false) {
                *armed = false;
            }
        }
    }
    Ok(())
}

/// Cancel ordering contract (do not reorder): status write (with `completed_at` +
/// `failure_class`) → SIGCONT-if-paused → kill → wait/reap → clear child handle → clear pid →
/// delete partial output (in-place-aware: `in_place_temp_path` for in-place jobs, never
/// `output_path`).
pub fn cancel_conversion(ctx: &Ctx) -> Result<(), String> {
    if let Ok(_conn) = ctx.db.lock() {
        refuse_while_finalizing(ctx)?;
    }

    let job_id_val = {
        let job_id = ctx
            .converter
            .current_job_id
            .lock()
            .map_err(|e| e.to_string())?;
        job_id.clone()
    };

    // Mark the active job cancelled *before* killing the process. The queue loop only
    // observes the dead process after the kill, and its error branch skips its own
    // status write and "failed" notification when the status is already 'error' — so
    // writing first prevents a spurious "failed" event/notification racing the cancel.
    let (paths, update_result) = match job_id_val {
        Some(ref job_id) => {
            let db = ctx.db.lock().map_err(|e| e.to_string())?;
            // Again under the lock this booking takes: finalize may have begun since the check
            // above, and it decides whether to start under this same lock.
            refuse_while_finalizing(ctx)?;
            // A remote row's paths name files on its host: nothing local is deleted for it.
            let paths: Option<(String, String)> = db
                .query_row(
                    "SELECT source_path, output_path FROM jobs WHERE id = ?1 \
                     AND remote_host IS NULL",
                    params![job_id],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .ok();
            // completed_at must be set here, not left for the next launch's backfill: until
            // then the row sorts to the bottom of History (ordered by completed_at DESC)
            // instead of showing up as the most recent entry, which is where a just-cancelled
            // job belongs. Only a row still running is cancelled: a remote job stays current
            // after its booking, through a post-convert hook that can block for minutes. A remote
            // job is `queued` and still current while its turn ends on the way back into the
            // queue: a Cancel there must not lose to the next claim.
            let update_result = db.execute(
                "UPDATE jobs SET status = 'error', error_message = 'Cancelled by user', \
                 failure_class = ?2, completed_at = ?3 \
                 WHERE id = ?1 AND (status IN ('encoding', 'paused') \
                                    OR (status = 'queued' AND remote_host IS NOT NULL))",
                params![
                    job_id,
                    crate::failure_class::FailureClass::Environment.as_str(),
                    chrono::Utc::now().to_rfc3339(),
                ],
            );
            // Cancelling the current job doesn't stop the queue (it continues with the next
            // job), so a pause remembered from an earlier SIGSTOP must be dropped — otherwise the
            // next launch would wrongly stay paused for a queue that was actively running. Only
            // when something was cancelled: a refused or empty Cancel leaves the pause alone,
            // including an outage's persisted pause while that job's hook still runs.
            if matches!(update_result, Ok(n) if n > 0) {
                converter::set_queue_paused(&db, false);
            }
            (paths, Some(update_result))
        }
        None => (None, None),
    };

    // Kill the child process using cross-platform Child::kill(). Runs even if the status
    // write above failed, so a cancel always stops the process.
    {
        let mut child_guard = ctx
            .converter
            .current_child
            .lock()
            .map_err(|e| e.to_string())?;
        if let Some(ref mut child) = *child_guard {
            // On unix, resume first in case it's paused (SIGSTOP)
            #[cfg(unix)]
            {
                let pid = ctx
                    .converter
                    .current_pid
                    .lock()
                    .map_err(|e| e.to_string())?;
                if let Some(pid) = *pid {
                    unsafe {
                        libc::kill(pid as i32, libc::SIGCONT);
                    }
                }
            }
            let _ = child.kill();
            // Reap before the partial-output delete below: on Windows the dying
            // process holds the output file handle until it is fully gone, so
            // removing the file under an unreaped child silently fails. Kill has
            // been delivered, so this returns promptly.
            let _ = child.wait();
        }
        // Clear the handle so the queue loop takes its designed cancel branch
        // ("Child was already taken") instead of try_wait() on a reaped child,
        // whose behavior differs by platform.
        *child_guard = None;
    }

    // Clear the recorded PID too. Leaving it set while current_child is None lets a
    // concurrent quit (kill_active_child) SIGCONT a now-reaped, possibly-recycled PID on
    // unix until the queue loop clears it ~one poll interval later.
    *ctx.converter
        .current_pid
        .lock()
        .map_err(|e| e.to_string())? = None;

    // Surface a status-write failure now that the process has been killed.
    let cancelled = match update_result {
        Some(res) => res.map_err(|e| e.to_string())? > 0,
        None => false,
    };

    if let Some(job_id) = job_id_val.as_ref().filter(|_| cancelled) {
        if let Some((ref source_path, ref output_path)) = paths {
            // For an in-place job output_path == source_path, so deleting output_path would delete
            // the user's original. Remove the temp instead; otherwise remove the partial output.
            let target = if converter::is_in_place(source_path, output_path) {
                converter::in_place_temp_path(source_path)
            } else {
                std::path::PathBuf::from(output_path)
            };
            let _ = std::fs::remove_file(&target);
        }

        ctx.events.emit_t(
            "job-status-changed",
            serde_json::json!({
                "job_id": job_id,
                "old_status": "encoding",
                "new_status": "error",
                "status": "error",
            }),
        );

        ctx.events.emit_t(
            "job-error",
            serde_json::json!({
                "job_id": job_id,
                "message": "Cancelled by user",
            }),
        );

        ctx.events.emit_t(
            "menu-bar-update",
            MenuBarUpdate {
                status: "idle".to_string(),
                percent: None,
                file_name: None,
                eta_seconds: None,
                queue_count: None,
                fps: None,
            },
        );
    }

    Ok(())
}

/// Refuses a Cancel while a remote job finalizes. Call with `ctx.db` held.
fn refuse_while_finalizing(ctx: &Ctx) -> Result<(), String> {
    match ctx
        .converter
        .finalizing_on
        .lock()
        .map_err(|e| e.to_string())?
        .as_deref()
    {
        Some(host) => Err(format!("finishing on {host}; try again in a moment")),
        None => Ok(()),
    }
}

/// The user's own arming: from here on the flag is theirs, and no Resume takes it back.
pub fn pause_after_current(ctx: &Ctx) -> Result<(), String> {
    *ctx.converter
        .pause_after_current
        .lock()
        .map_err(|e| e.to_string())? = true;
    *ctx.converter
        .pause_armed_by_pause
        .lock()
        .map_err(|e| e.to_string())? = false;
    Ok(())
}

pub fn cancel_pause_after_current(ctx: &Ctx) -> Result<(), String> {
    *ctx.converter
        .pause_after_current
        .lock()
        .map_err(|e| e.to_string())? = false;
    *ctx.converter
        .pause_armed_by_pause
        .lock()
        .map_err(|e| e.to_string())? = false;
    Ok(())
}

pub fn get_pause_after_current(ctx: &Ctx) -> bool {
    ctx.converter.is_pause_after_current()
}

pub fn get_low_disk_pause(ctx: &Ctx) -> Option<LowDiskPause> {
    ctx.converter.low_disk_pause()
}

pub fn get_unreachable_stop(ctx: &Ctx) -> Option<converter::UnreachableStop> {
    ctx.converter.unreachable_stop()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use std::sync::{Mutex, OnceLock};

    fn test_ctx(conn: Connection) -> Arc<Ctx> {
        Ctx::new(
            conn,
            Arc::new(crate::events::TestSink::default()),
            Arc::new(crate::dispose::DeleteDisposer),
            Arc::new(crate::handbrake::PanickingLocator),
            crate::hooks::HookSetup {
                runner: Arc::new(crate::hooks::RecordingHookRunner::default()),
                allow_stored_command: true,
            },
        )
    }

    /// Probe sink for the regression test below. Mirrors the desktop tray listener
    /// (src-tauri/src/lib.rs), which locks `ctx.db` synchronously on the emitting thread to read
    /// `menubar_show_*` settings whenever a "menu-bar-update" event arrives. If `db` is set,
    /// `emit` does a non-blocking `try_lock()` on it: on the SAME thread, `std::sync::Mutex` is
    /// not reentrant, so `try_lock()` against a guard this thread already holds returns
    /// `WouldBlock` rather than deadlocking -- which is exactly what lets this probe fail loud
    /// (a recorded violation) instead of hanging if pause/resume ever regress to emitting while
    /// still holding the db guard.
    #[derive(Default)]
    struct LockProbeSink {
        db: OnceLock<Arc<Mutex<rusqlite::Connection>>>,
        violations: Mutex<Vec<String>>,
        events: Mutex<Vec<String>>,
    }

    impl crate::events::EventSink for LockProbeSink {
        fn emit(&self, event: &str, _payload: serde_json::Value) {
            self.events.lock().unwrap().push(event.to_string());
            if let Some(db) = self.db.get() {
                if db.try_lock().is_err() {
                    self.violations.lock().unwrap().push(event.to_string());
                }
            }
        }
        fn notify(&self, _title: &str, _body: &str) {}
    }

    #[test]
    fn pause_capability_is_unix_wide() {
        // Widened from macOS-only: the Linux container (and desktop Linux) get true
        // mid-encode pause; Windows keeps the pause-after-current fallback.
        assert_eq!(ConverterState::can_pause_process(), cfg!(unix));
    }

    // Regression test for the cancel ordering contract: kill → reap (wait) → delete
    // the partial output. On Windows the dying process holds the output file handle
    // until it is reaped, so deleting before the wait silently leaves the partial
    // behind. A reorder passes on Unix regardless — the assertion with teeth runs in
    // the advisory windows CI job (test-windows.yml); on Unix the test still pins
    // the DB write, the handle clearing, and that the delete happens at all.
    #[test]
    fn cancel_reaps_the_child_before_deleting_the_partial_output() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("src.mp4");
        let output = dir.path().join("out.mp4");

        let conn = Connection::open_in_memory().unwrap();
        crate::db::init_db(&conn).unwrap();
        conn.execute(
            "INSERT INTO jobs (id, source_path, output_path, preset, status, queue_order, created_at)
             VALUES ('j1', ?1, ?2, 'p', 'encoding', 0, '2020-01-01T00:00:00Z')",
            params![source.to_str().unwrap(), output.to_str().unwrap()],
        )
        .unwrap();

        let ctx = test_ctx(conn);

        // Stand-in for the active encode: a long-running child whose stdout IS the
        // partial output file, so it holds the handle exactly like HandBrakeCLI.
        let out_handle = std::fs::File::create(&output).unwrap();
        #[cfg(windows)]
        let child = std::process::Command::new("ping")
            .args(["-n", "31", "127.0.0.1"])
            .stdout(out_handle)
            .spawn()
            .unwrap();
        #[cfg(not(windows))]
        let child = std::process::Command::new("sleep")
            .arg("30")
            .stdout(out_handle)
            .spawn()
            .unwrap();

        *ctx.converter.current_pid.lock().unwrap() = Some(child.id());
        *ctx.converter.current_child.lock().unwrap() = Some(child);
        *ctx.converter.current_job_id.lock().unwrap() = Some("j1".into());

        cancel_conversion(&ctx).unwrap();

        assert!(
            !output.exists(),
            "partial output must be gone — on Windows this fails if the delete runs before the child is reaped"
        );
        let (status, msg, class, completed_at): (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = ctx
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT status, error_message, failure_class, completed_at FROM jobs WHERE id = 'j1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(status, "error");
        assert_eq!(msg.as_deref(), Some("Cancelled by user"));
        assert_eq!(
            class.as_deref(),
            Some("environment"),
            "a cancellation is an external action, never the file's fault — and NULL would \
             wrongly read as 'row predates this feature'"
        );
        assert!(
            completed_at.is_some(),
            "F11: completed_at must be set on cancel, or the row sorts to the bottom of \
             History (ordered by completed_at DESC) until the next launch's backfill repairs it"
        );
        assert!(
            ctx.converter.current_child.lock().unwrap().is_none(),
            "the reaped handle must be cleared so the queue loop takes its cancel branch"
        );
        assert!(
            ctx.converter.current_pid.lock().unwrap().is_none(),
            "the recorded PID must be cleared too, so a racing quit can't SIGCONT a reaped, \
             possibly-recycled PID before the queue loop clears it"
        );
    }

    #[test]
    #[cfg(unix)]
    fn pause_with_nothing_to_freeze_waits_for_a_remote_job_only_until_resume() {
        // A remote job between transfers has no child: Pause arms pause-after-current, and a
        // Resume with nothing frozen takes it back. A local job keeps the desktop's behaviour.
        for (host, armed) in [(Some("unraid"), true), (None, false)] {
            let conn = Connection::open_in_memory().unwrap();
            crate::db::init_db(&conn).unwrap();
            conn.execute(
                "INSERT INTO jobs (id, source_path, output_path, preset, status, queue_order,
                                   created_at, remote_host)
                 VALUES ('j1', '/share/a.mkv', '/share/a.mkv', 'p', 'encoding', 0,
                         '2020-01-01T00:00:00Z', ?1)",
                params![host],
            )
            .unwrap();
            let ctx = test_ctx(conn);
            *ctx.converter.current_job_id.lock().unwrap() = Some("j1".into());

            pause_conversion(&ctx).unwrap();
            assert_eq!(get_pause_after_current(&ctx), armed, "{host:?}");

            resume_conversion(&ctx).unwrap();
            assert!(!get_pause_after_current(&ctx), "{host:?}");

            // The user's own "Pause after this" is theirs: neither a Pause on top of it nor the
            // Resume that follows takes it back.
            pause_after_current(&ctx).unwrap();
            pause_conversion(&ctx).unwrap();
            resume_conversion(&ctx).unwrap();
            assert!(
                get_pause_after_current(&ctx),
                "{host:?}: the user's arming stays"
            );
            cancel_pause_after_current(&ctx).unwrap();
        }
    }

    #[test]
    fn cancel_never_rewrites_a_job_that_already_finished() {
        // A remote job stays the current job until its turn ends, which includes a post-convert
        // hook that can block for minutes after the row is booked.
        let conn = Connection::open_in_memory().unwrap();
        crate::db::init_db(&conn).unwrap();
        conn.execute(
            "INSERT INTO jobs (id, source_path, output_path, preset, status, queue_order,
                               created_at, remote_host)
             VALUES ('j1', '/share/a.mkv', '/share/a.mkv', 'p', 'done', 0,
                     '2020-01-01T00:00:00Z', 'unraid')",
            [],
        )
        .unwrap();
        // The outage that booked it: a persisted pause and a remembered job, which a Cancel that
        // cancels nothing must not undo.
        converter::set_user_queue_pause(&conn);
        converter::write_setting(&conn, converter::UNREACHABLE_JOB_KEY, Some("j1"));
        let ctx = test_ctx(conn);
        *ctx.converter.current_job_id.lock().unwrap() = Some("j1".into());

        cancel_conversion(&ctx).unwrap();

        {
            let db = ctx.db.lock().unwrap();
            assert!(converter::is_queue_paused(&db), "the pause stays");
            assert_eq!(
                converter::read_setting_opt(&db, converter::UNREACHABLE_JOB_KEY).as_deref(),
                Some("j1")
            );
        }
        let (status, msg): (String, Option<String>) = ctx
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT status, error_message FROM jobs WHERE id = 'j1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((status.as_str(), msg), ("done", None));
    }

    #[test]
    fn cancelling_a_remote_job_deletes_nothing_local() {
        // A remote row's paths name files on its host. Local files that happen to share them —
        // the distinct output, and the temp sibling an in-place job would have — must survive.
        let dir = tempfile::tempdir().unwrap();
        for (output_name, local_name) in [
            ("remote.h265.mkv", "remote.h265.mkv"),
            ("remote.wmv", ".remote.convertbar-tmp.wmv"),
        ] {
            let source = dir.path().join("remote.wmv");
            let output = dir.path().join(output_name);
            let local = dir.path().join(local_name);
            std::fs::write(&local, b"a local file").unwrap();
            let conn = Connection::open_in_memory().unwrap();
            crate::db::init_db(&conn).unwrap();
            conn.execute(
                "INSERT INTO jobs (id, source_path, output_path, preset, status, queue_order,
                                   created_at, remote_host)
                 VALUES ('j1', ?1, ?2, 'p', 'encoding', 0, '2020-01-01T00:00:00Z', 'unraid')",
                params![source.to_str().unwrap(), output.to_str().unwrap()],
            )
            .unwrap();
            let ctx = test_ctx(conn);
            *ctx.converter.current_job_id.lock().unwrap() = Some("j1".into());

            cancel_conversion(&ctx).unwrap();

            assert!(local.exists(), "{local_name} must survive");
            let status: String = ctx
                .db
                .lock()
                .unwrap()
                .query_row("SELECT status FROM jobs WHERE id = 'j1'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(status, "error", "the cancel itself is still booked");
        }
    }

    #[test]
    fn start_queue_clears_the_persisted_pause() {
        let conn = Connection::open_in_memory().unwrap();
        crate::db::init_db(&conn).unwrap();
        // A remembered pause; disable notifications so this test only asserts the pause flag.
        conn.execute(
            "UPDATE settings SET value='false' WHERE key IN ('notifications_per_file','notifications_queue_done')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO settings (key, value) VALUES ('queue_paused', 'true')
             ON CONFLICT(key) DO UPDATE SET value = 'true'",
            [],
        )
        .unwrap();
        let ctx = test_ctx(conn);

        // Resume: clears the remembered pause (synchronously, before spawning the queue thread).
        start_queue(&ctx).unwrap();

        let paused: String = ctx
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT value FROM settings WHERE key='queue_paused'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(paused, "false", "Resume clears the remembered pause");
    }

    #[test]
    fn start_queue_leaves_the_persisted_pause_alone_while_an_update_installs() {
        // `run_queue`'s claim refuses while the update interlock is latched. Clearing the
        // remembered pause anyway would leave the queue neither running nor paused: the UI
        // would report "not paused" while nothing runs and no event ever restarts it.
        let conn = Connection::open_in_memory().unwrap();
        crate::db::init_db(&conn).unwrap();
        conn.execute(
            "INSERT INTO settings (key, value) VALUES ('queue_paused', 'true')
             ON CONFLICT(key) DO UPDATE SET value = 'true'",
            [],
        )
        .unwrap();
        let ctx = test_ctx(conn);
        ctx.converter
            .installing
            .store(true, std::sync::atomic::Ordering::SeqCst);

        start_queue(&ctx).unwrap();

        let paused: String = ctx
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT value FROM settings WHERE key='queue_paused'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            paused, "true",
            "the remembered pause must survive a Start that the install interlock refuses"
        );
        assert!(
            !*ctx.converter.is_running.lock().unwrap(),
            "no queue may start underneath an install"
        );
    }

    // Regression test for the resume/pause self-deadlock: the desktop tray listener's
    // "menu-bar-update" handler re-locks ctx.db synchronously on the emitting thread (see
    // src-tauri/src/lib.rs), so pause/resume must drop the db guard before emitting.
    //
    // The PID here is a real spawned child, not this test's own process: SIGSTOP directed at
    // `std::process::id()` was verified (outside this suite) to actually stop the whole test
    // binary -- all threads, including the one that would assert the result -- until an
    // external SIGCONT arrives, which nothing in this test sends. Using a throwaway child
    // process keeps the SIGSTOP/SIGCONT harmless, same as the `cancel_conversion` test above.
    #[cfg(unix)]
    #[test]
    fn resume_and_pause_do_not_hold_db_lock_across_tray_bound_emits() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("src.mp4");

        let conn = Connection::open_in_memory().unwrap();
        crate::db::init_db(&conn).unwrap();
        conn.execute(
            "INSERT INTO jobs (id, source_path, output_path, preset, status, queue_order, created_at)
             VALUES ('j1', ?1, ?1, 'p', 'encoding', 0, '2020-01-01T00:00:00Z')",
            params![source.to_str().unwrap()],
        )
        .unwrap();

        let sink = Arc::new(LockProbeSink::default());
        let ctx = Ctx::new(
            conn,
            sink.clone(),
            Arc::new(crate::dispose::DeleteDisposer),
            Arc::new(crate::handbrake::PanickingLocator),
            crate::hooks::HookSetup {
                runner: Arc::new(crate::hooks::RecordingHookRunner::default()),
                allow_stored_command: true,
            },
        );
        sink.db.set(ctx.db.clone()).unwrap();

        // Stand-in for the paused encode's process.
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();

        *ctx.converter.current_pid.lock().unwrap() = Some(pid);
        *ctx.converter.current_job_id.lock().unwrap() = Some("j1".to_string());
        *ctx.converter.is_paused.lock().unwrap() = true;

        resume_conversion(&ctx).unwrap();
        pause_conversion(&ctx).unwrap();

        // Clean up: the child is SIGSTOPed from pause_conversion above, so CONT before kill.
        unsafe {
            libc::kill(pid as i32, libc::SIGCONT);
        }
        let _ = child.kill();
        let _ = child.wait();

        assert!(
            sink.violations.lock().unwrap().is_empty(),
            "db lock was held during emit(s): {:?}",
            sink.violations.lock().unwrap()
        );
        let events = sink.events.lock().unwrap();
        assert!(events.contains(&"job-status-changed".to_string()));
        assert!(events.contains(&"menu-bar-update".to_string()));
    }

    // Regression test: a user pause must release the updater's drain claim, not just record the
    // pause. `set_queue_paused` alone would leave `update_drain_pause` standing, and a failed
    // install (or the next launch) would then lift a pause the user set deliberately.
    #[cfg(unix)]
    #[test]
    fn pause_conversion_releases_the_updaters_drain_claim() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("src.mp4");

        let conn = Connection::open_in_memory().unwrap();
        crate::db::init_db(&conn).unwrap();
        conn.execute(
            "INSERT INTO jobs (id, source_path, output_path, preset, status, queue_order, created_at)
             VALUES ('j1', ?1, ?1, 'p', 'encoding', 0, '2020-01-01T00:00:00Z')",
            params![source.to_str().unwrap()],
        )
        .unwrap();

        let ctx = test_ctx(conn);

        // Stand in for an "Install and restart" drain armed before the user's own Pause.
        {
            let db = ctx.db.lock().unwrap();
            converter::set_drain_pause(&db, true);
        }

        // Stand-in for the paused encode's process, same as the tray-emit test above.
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();

        *ctx.converter.current_pid.lock().unwrap() = Some(pid);
        *ctx.converter.current_job_id.lock().unwrap() = Some("j1".to_string());

        pause_conversion(&ctx).unwrap();

        // Clean up: the child is SIGSTOPed from pause_conversion above, so CONT before kill.
        unsafe {
            libc::kill(pid as i32, libc::SIGCONT);
        }
        let _ = child.kill();
        let _ = child.wait();

        let db = ctx.db.lock().unwrap();
        assert!(
            converter::is_queue_paused(&db),
            "the user's pause must be recorded"
        );
        assert!(
            !converter::read_drain_pause(&db),
            "pause_conversion must release the updater's drain claim (set_user_queue_pause), or \
             a failed install / the next launch would lift the pause the user just set"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_mid_encode_pause_discards_the_duration_measurement() {
        // Wall clock cannot tell a 5-minute encode from a 5-minute encode paused for eight
        // hours. Rather than accumulate paused time, the pause throws the measurement away:
        // a blank duration is honest, an eight-hour one is a lie.
        let conn = Connection::open_in_memory().unwrap();
        crate::db::init_db(&conn).unwrap();
        let ctx = test_ctx(conn);
        // Reuse the existing pause test's throwaway-child fixture to get a real, live PID.
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        *ctx.converter.current_pid.lock().unwrap() = Some(pid);
        *ctx.converter.current_job_id.lock().unwrap() = Some("j1".to_string());
        ctx.db
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO jobs (id, source_path, output_path, preset, status, queue_order,
                                   created_at, started_at)
                 VALUES ('j1', '/a.mkv', '/a.mp4', 'p', 'encoding', 0,
                         '2026-08-01T10:00:00+00:00', '2026-08-01T10:00:05+00:00')",
                [],
            )
            .unwrap();

        pause_conversion(&ctx).unwrap();

        // Clean up before asserting (mirrors the existing pause fixtures' ordering): the child
        // is SIGSTOPed by pause_conversion above, so CONT before kill so it can be reaped. Doing
        // this before the assertion means a failing assertion can't leak a stopped process.
        unsafe {
            libc::kill(pid as i32, libc::SIGCONT);
        }
        let _ = child.kill();
        let _ = child.wait();

        let (status, started): (String, Option<String>) = ctx
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT status, started_at FROM jobs WHERE id = 'j1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            status, "paused",
            "the row must show paused, not still encoding, until restart"
        );
        assert_eq!(
            started, None,
            "a paused encode reports no duration rather than one inflated by the pause"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resuming_does_not_restore_the_discarded_start_time() {
        // Resume returns the job to 'encoding' without re-stamping: the encode it is
        // resuming began before the pause, so any stamp written now would measure a
        // fraction of the real work. Once discarded, the attempt stays unmeasured.
        let conn = Connection::open_in_memory().unwrap();
        crate::db::init_db(&conn).unwrap();
        let ctx = test_ctx(conn);
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        *ctx.converter.current_pid.lock().unwrap() = Some(pid);
        *ctx.converter.current_job_id.lock().unwrap() = Some("j1".to_string());
        ctx.db
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO jobs (id, source_path, output_path, preset, status, queue_order,
                                   created_at, started_at)
                 VALUES ('j1', '/a.mkv', '/a.mp4', 'p', 'encoding', 0,
                         '2026-08-01T10:00:00+00:00', '2026-08-01T10:00:05+00:00')",
                [],
            )
            .unwrap();

        pause_conversion(&ctx).unwrap();
        resume_conversion(&ctx).unwrap();

        // Clean up before asserting: resume_conversion already SIGCONTs the child, so it just
        // needs killing/reaping here. Doing this before the assertion means a failing assertion
        // can't leak a live child.
        let _ = child.kill();
        let _ = child.wait();

        let (status, started): (String, Option<String>) = ctx
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT status, started_at FROM jobs WHERE id = 'j1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "encoding", "resume returns the job to encoding");
        assert_eq!(started, None, "but does not invent a new start time");
    }

    #[test]
    fn cancelling_keeps_the_stamp_so_the_row_shows_time_until_cancel() {
        // Cancel is a TERMINAL transition, and the invariant says terminal transitions leave
        // started_at alone — a cancelled job legitimately shows how long it ran before the
        // user gave up. This pins cancel specifically; `done`, `skipped`, and post-claim
        // `error` get no equivalent Rust-side pin — they are only exercised in the frontend
        // with hand-passed props, relying on the fact that no terminal path writes
        // started_at.
        let conn = Connection::open_in_memory().unwrap();
        crate::db::init_db(&conn).unwrap();
        let ctx = test_ctx(conn);
        *ctx.converter.current_job_id.lock().unwrap() = Some("j1".to_string());
        ctx.db
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO jobs (id, source_path, output_path, preset, status, queue_order,
                                   created_at, started_at)
                 VALUES ('j1', '/a.mkv', '/a.mp4', 'p', 'encoding', 0,
                         '2026-08-01T10:00:00+00:00', '2026-08-01T10:00:05+00:00')",
                [],
            )
            .unwrap();

        cancel_conversion(&ctx).unwrap();

        let started: Option<String> = ctx
            .db
            .lock()
            .unwrap()
            .query_row("SELECT started_at FROM jobs WHERE id = 'j1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            started.as_deref(),
            Some("2026-08-01T10:00:05+00:00"),
            "a cancelled encode really did run for that long"
        );
    }
}
