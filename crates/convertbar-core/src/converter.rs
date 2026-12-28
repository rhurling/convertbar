use regex::Regex;
use rusqlite::{params, Connection};
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use crate::ctx::Ctx;
use crate::events::EventSinkExt;
use crate::types::JobInfo;

/// Filename marker for an in-flight in-place encode. A recognizable, non-suffix token so
/// `is_video_file` can exclude it — a folder scan or watched folder must never enqueue a temp.
pub(crate) const IN_PLACE_TEMP_MARKER: &str = ".convertbar-tmp.";

/// A job re-encodes a file onto itself exactly when its stored output path equals its source.
/// Compared as `Path` (not raw strings) so this predicate matches the add-time detection in
/// `add_files_to_db` (`output_path.as_path() == path`), which normalizes `//` and `/.` segments.
/// A mismatch here would route an in-place job through the distinct-file path and overwrite/delete
/// the user's source — so the two predicates MUST stay identical.
pub(crate) fn is_in_place(source_path: &str, output_path: &str) -> bool {
    std::path::Path::new(source_path) == std::path::Path::new(output_path)
}

/// Temp output path for an in-place encode: a hidden, marked sibling in the SAME directory so the
/// final `rename` is atomic (same filesystem). Keeps the source's own extension: a job is in place
/// only when its output name (whose extension is the preset's container) equals the source, so
/// that extension IS the container, and HandBrake picks the container from the temp's name.
pub(crate) fn in_place_temp_path(source_path: &str) -> std::path::PathBuf {
    let p = std::path::Path::new(source_path);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("output");
    let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("mp4");
    let parent = p.parent().unwrap_or_else(|| std::path::Path::new("."));
    parent.join(format!(".{stem}{IN_PLACE_TEMP_MARKER}{ext}"))
}

/// Reset jobs interrupted by a quit/crash (`encoding`/`paused`) back to `queued` for the next
/// run, deleting only the partial output — NEVER the source. For an in-place job `output_path`
/// equals `source_path`, so the partial to remove is the hidden temp sibling, not the original
/// (mirrors `cancel_conversion`'s guard; deleting `output_path` here would destroy the user's file).
pub fn recover_interrupted_jobs(db: &Connection) {
    let mut stmt = match db.prepare(
        "SELECT id, source_path, output_path, remote_host FROM jobs \
         WHERE status IN ('encoding', 'paused')",
    ) {
        Ok(s) => s,
        Err(_) => return,
    };
    let interrupted: Vec<(String, String, String, Option<String>)> = stmt
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default();

    for (id, source_path, output_path, remote_host) in &interrupted {
        // A remote row's paths name files on its host; its partial result lived in staging,
        // which startup empties. Nothing local is deleted for it.
        if remote_host.is_none() {
            let target = if is_in_place(source_path, output_path) {
                in_place_temp_path(source_path)
            } else {
                std::path::PathBuf::from(output_path)
            };
            let _ = std::fs::remove_file(&target);
        }
        let _ = db.execute(
            // started_at is cleared with the status: the abandoned attempt's start time must
            // not survive into the next one. Four error paths in process_queue (vanished
            // source, HandBrake-not-found, the preset-file pre-flight, ClaimOutcome::Failed)
            // write completed_at WITHOUT
            // re-claiming, so a surviving stamp would report the whole downtime as encode time.
            "UPDATE jobs SET status = 'queued', started_at = NULL WHERE id = ?1",
            params![id],
        );
    }
}

/// Refresh a completed job's source-identity fingerprint to the file currently at `path`.
/// Called after an in-place encode replaces the source: the recorded `(size, mtime)` must match
/// what a folder re-scan will stat, so the encoded result is recognized as already done (no
/// re-encode cascade) while a genuinely different file that later recycles the path still fails
/// the identity check. Reuses `queue::file_identity` so the encoding stays identical to insert.
fn record_source_identity(db: &Connection, job_id: &str, path: &str) {
    if let Some(id) = crate::probe_cache::file_identity(path) {
        let _ = db.execute(
            "UPDATE jobs SET source_size = ?2, source_mtime = ?3 WHERE id = ?1",
            params![job_id, id.size, id.mtime],
        );
    }
}

/// Re-stamp a condemned row's identity fingerprint to the source's CURRENT stat, taken at the
/// moment we classify it bad_source[_truncated] — NOT the stale fingerprint recorded when the
/// file was queued.
///
/// Without this: a healthy file is queued (fingerprint S,M); it is truncated in place by a sync
/// tool before its turn; the encode condemns it while the DB fingerprint still describes the
/// HEALTHY original; the sync tool then repairs it, and — because rsync -t / Syncthing / wget -N
/// all preserve mtime — it lands back at exactly (S,M). Purge would see a "match" against the
/// stale fingerprint and destroy the REPAIRED file. Stamping at condemnation time closes that
/// window. Unlike `record_source_identity` (called only on a SUCCESSFUL in-place encode, where
/// leaving a slightly-stale fingerprint on a rare failed stat is harmless), a failed stat here
/// writes NULL: purge already refuses to destroy a row with a NULL fingerprint, and leaving the
/// old, now-provably-wrong "healthy" fingerprint in place would be actively unsafe.
fn record_condemned_identity(db: &Arc<Mutex<Connection>>, job_id: &str, path: &str) {
    let id = crate::probe_cache::file_identity(path);
    let db = db.lock().unwrap();
    let _ = db.execute(
        "UPDATE jobs SET source_size = ?2, source_mtime = ?3 WHERE id = ?1",
        params![
            job_id,
            id.as_ref().map(|i| i.size),
            id.as_ref().map(|i| i.mtime)
        ],
    );
}

/// Filesystem action for an in-place job once the keep/discard decision is made. Pure mapping so
/// it can be table-tested apart from the side effects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InPlaceAction {
    /// Re-encode won — overwrite the source with the temp (cleanup_mode = delete).
    RenameTempOverSource,
    /// Re-encode won — move the source to Trash first, then put the temp in its place (trash mode).
    TrashSourceThenRename,
    /// Re-encode lost or produced nothing usable — drop the temp, keep the source.
    RemoveTemp,
}

fn in_place_action(kept: KeptFile, cleanup_mode: &str) -> InPlaceAction {
    match kept {
        // "keep" is prevented at add time and at setting-change time (queue_ops), so this
        // arm only covers the race where a job flips to 'encoding' in between. Discarding
        // the temp is the non-destructive outcome: a wasted encode, never a lost original.
        KeptFile::Converted if cleanup_mode == "keep" => InPlaceAction::RemoveTemp,
        KeptFile::Converted => {
            if cleanup_mode == "delete" {
                InPlaceAction::RenameTempOverSource
            } else {
                InPlaceAction::TrashSourceThenRename
            }
        }
        KeptFile::Original | KeptFile::Neither => InPlaceAction::RemoveTemp,
    }
}

fn apply_in_place_action(
    action: InPlaceAction,
    temp: &std::path::Path,
    source: &std::path::Path,
    disposer: &dyn crate::dispose::FileDisposer,
) -> std::io::Result<()> {
    match action {
        InPlaceAction::RenameTempOverSource => std::fs::rename(temp, source),
        InPlaceAction::TrashSourceThenRename => {
            if let Some(s) = source.to_str() {
                let _ = disposer.dispose(s);
            } else {
                // Source paths are read from the DB as UTF-8 `String`s (rusqlite TEXT
                // columns), so this is unreachable in practice — pinned rather than
                // silently skipping the dispose call and falling through to the rename.
                debug_assert!(false, "source paths come from the DB as UTF-8 Strings");
            }
            // The rename is only safe once the source has actually left: renaming over a
            // source that is still there overwrites the user's only copy with the re-encode,
            // and in trash mode there is then nothing in the Trash to recover. Refuse instead
            // — the original stays put and the temp keeps the re-encoded content. Checked on
            // the filesystem rather than on the dispose bool, for the same reason the
            // distinct-file cleanup is: it is the end state that matters.
            if source.exists() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "source could not be moved to Trash; refusing to overwrite it",
                ));
            }
            std::fs::rename(temp, source)
        }
        InPlaceAction::RemoveTemp => std::fs::remove_file(temp),
    }
}

/// Whether a failed in-place cleanup must demote a "successful" encode to an error. Only a failed
/// *rename* (`RenameTempOverSource`/`TrashSourceThenRename`) matters: those are the two actions
/// that were meant to replace the source, so a failure there means it did not (and in trash mode
/// the original may already be in Trash). A failed `RemoveTemp` is benign — the source is
/// correctly kept, only an orphan temp lingers (it is marker-excluded from scans and pre-cleared
/// on the next in-place encode).
///
/// Keyed on the ACTION, not on `kept`: `RemoveTemp` with a `kept == KeptFile::Converted` decision
/// is reachable whenever cleanup_mode is `"keep"` (`in_place_action` discards a winning re-encode
/// there instead of keeping "both" — there is no second file for an in-place job). Keying fatality
/// on `kept` alone mistook that benign, by-design temp-removal failure for a botched replacement
/// and recorded a false "In-place replacement failed" error for a job that behaved exactly as
/// keep mode intends.
fn in_place_apply_is_fatal(action: Option<InPlaceAction>, apply_failed: bool) -> bool {
    apply_failed
        && matches!(
            action,
            Some(InPlaceAction::RenameTempOverSource) | Some(InPlaceAction::TrashSourceThenRename)
        )
}

pub struct ConverterState {
    // `current_pid`/`current_child`/`is_running`/`pause_after_current` stay `pub` (not
    // `pub(crate)`): the desktop-only updater (src-tauri/src/updater.rs, commands/updater.rs)
    // reaches across the crate boundary to lock/read them directly — `try_install_now` claims
    // the same `is_running` mutex `run_queue`/`claim_queue_slot` use so the two atomically
    // exclude each other, and `restart_after_killing_encoder`'s test seeds a live child via
    // `current_pid`/`current_child`. `current_job_id` is `pub` for the server's status-route
    // test, which pauses a stand-in encode by hand. Fields not touched cross-crate stay
    // narrowed below.
    pub current_pid: Mutex<Option<u32>>,
    pub current_child: Mutex<Option<Child>>,
    pub current_job_id: Mutex<Option<String>>,
    pub(crate) is_paused: Mutex<bool>,
    pub is_running: Mutex<bool>,
    pub pause_after_current: Mutex<bool>,
    /// Whether `pause_after_current` was armed by Pause (a remote job between transfers), not by
    /// the user's own "Pause after this": a Resume with nothing frozen undoes only Pause's.
    pub(crate) pause_armed_by_pause: Mutex<bool>,
    /// One-way app-teardown latch: armed by `kill_active_child`, checked by
    /// `process_queue` so the queue thread never spawns another encoder mid-quit.
    pub(crate) shutdown: std::sync::atomic::AtomicBool,
    /// Latched while an update is installing, so the queue cannot start a job underneath it.
    /// Claimed and released under the `is_running` lock, making the gate atomic against
    /// `run_queue` rather than a check-then-act race.
    pub installing: std::sync::atomic::AtomicBool,
    /// Reason the queue is currently paused for low disk space, if any. Set when the low-disk
    /// gate trips, cleared at the start of every `process_queue` run so a resume (or a run that
    /// never hits the gate) doesn't leave a stale reason around. Lets the UI seed the banner from
    /// backend state on mount, not just the live `queue-paused-low-disk` event.
    pub(crate) low_disk_pause: Mutex<Option<LowDiskPause>>,
    /// Why the queue stopped for an unreachable host (ADR 0003): held in memory like the
    /// low-disk reason, and gone after a restart while the persisted pause stays.
    pub(crate) unreachable_stop: Mutex<Option<UnreachableStop>>,
    /// The host a remote job is finalizing on. Set and read under the `ctx.db` lock, so a
    /// Cancel either books the job before finalize starts or is refused while it runs.
    pub(crate) finalizing_on: Mutex<Option<String>>,
    /// Whether this queue run has already notified about a hook failure. Lives on the state
    /// rather than as a `process_queue` local because one fire point is inside
    /// `record_job_error_quiet`, a free function reached from nine places: threading `&mut`
    /// state into it would force a signature change at every one, and the obvious shortcut —
    /// hoisting the fire out to the nine call sites — recreates exactly the drift the
    /// single-entry-point design prevents. Cleared at the top of every run.
    pub(crate) hook_failure_notified: Mutex<bool>,
    /// Set by `claim_queue_slot` whenever it refuses a start because the queue is ALREADY
    /// RUNNING — i.e. somebody wanted work done and was turned away — and consumed by
    /// `process_queue` after its drain hook returns. Without it, work that arrives while the
    /// queue is busy is stranded: `run_queue` returns silently on the refusal and nothing
    /// re-checks. The window used to be milliseconds; the `queue-drained` hook can hold it open
    /// for minutes (batches × mechanisms × a timeout that goes to 300s), and the hook's own side
    /// effects are exactly what drops new files into a watched folder.
    ///
    /// NOT set by the update interlock's refusal: an install holding the slot is not "work
    /// arrived", and `resume_queue_after_install` re-triggers the queue itself.
    pub(crate) work_arrived_while_busy: std::sync::atomic::AtomicBool,
}

impl ConverterState {
    pub fn new() -> Self {
        Self {
            current_pid: Mutex::new(None),
            current_child: Mutex::new(None),
            current_job_id: Mutex::new(None),
            is_paused: Mutex::new(false),
            is_running: Mutex::new(false),
            pause_after_current: Mutex::new(false),
            pause_armed_by_pause: Mutex::new(false),
            shutdown: std::sync::atomic::AtomicBool::new(false),
            installing: std::sync::atomic::AtomicBool::new(false),
            low_disk_pause: Mutex::new(None),
            unreachable_stop: Mutex::new(None),
            finalizing_on: Mutex::new(None),
            hook_failure_notified: Mutex::new(false),
            work_arrived_while_busy: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Reads and clears the "work arrived while we were busy" flag in one step, so a single
    /// refusal can trigger at most one re-check and cannot loop the queue thread forever.
    pub(crate) fn take_work_arrived_while_busy(&self) -> bool {
        self.work_arrived_while_busy
            .swap(false, std::sync::atomic::Ordering::SeqCst)
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutdown.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn low_disk_pause(&self) -> Option<LowDiskPause> {
        self.low_disk_pause
            .lock()
            .map(|g| g.clone())
            .unwrap_or(None)
    }

    pub fn unreachable_stop(&self) -> Option<UnreachableStop> {
        self.unreachable_stop
            .lock()
            .map(|g| g.clone())
            .unwrap_or(None)
    }

    /// Returns true if the current platform supports real process pause/resume (SIGSTOP/SIGCONT).
    pub fn can_pause_process() -> bool {
        cfg!(unix)
    }

    /// Whether the queue is armed to pause after the current job. The source of truth for
    /// the "Pause after this" button, which reads it on mount rather than mirroring locally.
    pub fn is_pause_after_current(&self) -> bool {
        self.pause_after_current.lock().map(|g| *g).unwrap_or(false)
    }

    /// Whether the queue is currently processing jobs. The convenience read of `is_running`
    /// for callers that only need the bool (e.g. the desktop tray listener) — the updater
    /// (src-tauri/src/updater.rs) still locks the raw field directly where it needs the mutex
    /// itself, to claim it atomically alongside `installing`.
    pub fn is_running(&self) -> bool {
        self.is_running.lock().map(|g| *g).unwrap_or(false)
    }
}

impl Default for ConverterState {
    fn default() -> Self {
        Self::new()
    }
}

/// Kill the active HandBrake child (resuming it first if SIGSTOP-paused, since a
/// stopped process can't act on SIGTERM-class signals) and reap it, so quitting the
/// app can't orphan an encoder that would keep burning CPU for hours. The partial
/// output is left alone: the next launch's auto-resume deletes it once no process
/// holds it.
pub fn kill_active_child(converter: &ConverterState) {
    // Arm shutdown BEFORE touching the child: without it the queue thread's next
    // iteration spawns a fresh encoder during teardown, and a spawn that raced this
    // call (child not yet stored in current_child) would be missed entirely —
    // process_queue re-checks the flag right after storing the handle.
    converter
        .shutdown
        .store(true, std::sync::atomic::Ordering::SeqCst);
    #[cfg(unix)]
    {
        if let Ok(pid) = converter.current_pid.lock() {
            if let Some(pid) = *pid {
                unsafe {
                    libc::kill(pid as i32, libc::SIGCONT);
                }
            }
        }
    }
    if let Ok(mut guard) = converter.current_child.lock() {
        if let Some(ref mut child) = *guard {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Which file `process_queue` keeps after a successful encode. The variant *is* the cleanup
/// decision — it tells the call site which file (if any) to delete with an irreversible
/// `trash`/`remove_file`. `Original` and `Neither` are distinct so the call site can keep
/// the original while choosing whether to also delete the converted output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeptFile {
    /// Converted output is smaller — keep it, delete the original source.
    Converted,
    /// Original is smaller or equal — keep it, delete the converted output.
    Original,
    /// No usable converted output (size 0) — keep the original, delete nothing.
    Neither,
}

/// Pure cleanup decision for a finished encode: from the original and converted byte sizes,
/// decide which file to keep, the space saved (signed — negative when the converted file is
/// larger), and the resulting job status. Behavior-preserving extraction of the logic that
/// used to be inlined in `process_queue`; the actual deletion stays at the call site.
fn decide_cleanup(original_size: i64, converted_size: i64) -> (KeptFile, i64, &'static str) {
    let (kept_file, space_saved) = if converted_size > 0 && converted_size < original_size {
        (KeptFile::Converted, original_size - converted_size)
    } else if converted_size > 0 {
        (KeptFile::Original, original_size - converted_size)
    } else {
        (KeptFile::Neither, 0)
    };

    // Original and Neither both record kept_file = "original" in the DB, so the
    // skipped/done check treats them identically — exactly as the pre-refactor code did.
    let status = if matches!(kept_file, KeptFile::Original | KeptFile::Neither)
        && converted_size >= original_size
    {
        "skipped"
    } else {
        "done"
    };

    (kept_file, space_saved, status)
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct ConversionProgress {
    pub job_id: String,
    pub percent: f64,
    pub fps: f64,
    pub avg_fps: f64,
    pub eta_seconds: u64,
}

/// The host a remote job could not reach, and the step it was at.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct UnreachableStop {
    pub host: String,
    pub step: String,
}

#[derive(Clone, serde::Serialize)]
pub struct LowDiskPause {
    pub path: String,
    pub available_bytes: u64,
    pub required_bytes: u64,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct MenuBarUpdate {
    pub status: String,
    pub percent: Option<f64>,
    pub file_name: Option<String>,
    pub eta_seconds: Option<u64>,
    pub queue_count: Option<usize>,
    pub fps: Option<f64>,
}

fn parse_progress(line: &str) -> Option<(f64, f64, f64, u64)> {
    use std::sync::OnceLock;

    static FULL_RE: OnceLock<Regex> = OnceLock::new();
    static SIMPLE_RE: OnceLock<Regex> = OnceLock::new();

    // Only match lines containing "Encoding:" to avoid false positives from log lines
    if !line.contains("Encoding:") {
        return None;
    }

    // Try full format: percent + fps + ETA
    let full_re = FULL_RE.get_or_init(|| {
        Regex::new(
            r"Encoding:.*?(\d+\.?\d*)\s*%\s*\((\d+\.?\d*)\s*fps,\s*avg\s*(\d+\.?\d*)\s*fps,\s*ETA\s*(\d+)h(\d+)m(\d+)s\)"
        ).unwrap()
    });

    if let Some(caps) = full_re.captures(line) {
        let percent: f64 = caps.get(1)?.as_str().parse().ok()?;
        let fps: f64 = caps.get(2)?.as_str().parse().ok()?;
        let avg_fps: f64 = caps.get(3)?.as_str().parse().ok()?;
        let hours: u64 = caps.get(4)?.as_str().parse().ok()?;
        let minutes: u64 = caps.get(5)?.as_str().parse().ok()?;
        let seconds: u64 = caps.get(6)?.as_str().parse().ok()?;
        let eta = hours * 3600 + minutes * 60 + seconds;
        return Some((percent, fps, avg_fps, eta));
    }

    // Fallback: percent only (early progress lines without fps/ETA)
    let simple_re = SIMPLE_RE.get_or_init(|| Regex::new(r"Encoding:.*?(\d+\.?\d*)\s*%").unwrap());

    if let Some(caps) = simple_re.captures(line) {
        let percent: f64 = caps.get(1)?.as_str().parse().ok()?;
        return Some((percent, 0.0, 0.0, 0));
    }

    None
}

/// Peak disk headroom multiplier applied to the next file's source size. An in-place re-encode
/// writes its temp output alongside the still-present source on the same filesystem, so usage
/// peaks at ~2× the source before cleanup removes one.
const LOW_DISK_HEADROOM_FACTOR: u64 = 2;

/// Bytes that must remain free on a job's destination filesystem before its encode may start:
/// the user's configured floor plus headroom for the encode itself. Saturating so an enormous
/// configured floor (or source size) can't wrap.
pub(crate) fn required_free_bytes(reserve_floor: u64, source_size: u64) -> u64 {
    reserve_floor.saturating_add(source_size.saturating_mul(LOW_DISK_HEADROOM_FACTOR))
}

/// Whether `available` free bytes clear the reserve floor plus the encode headroom.
pub(crate) fn has_enough_disk(available: u64, reserve_floor: u64, source_size: u64) -> bool {
    available >= required_free_bytes(reserve_floor, source_size)
}

/// GiB (1024³ bytes), as configured in settings, to bytes. `f64 as u64` saturates at `u64::MAX`
/// and clamps negatives/zero to 0, so a garbage or huge stored value can't panic or wrap.
pub(crate) fn gb_to_bytes(gb: f64) -> u64 {
    if gb <= 0.0 {
        return 0;
    }
    (gb * 1024.0 * 1024.0 * 1024.0) as u64
}

/// Free bytes available to this process on the filesystem holding `output_path`'s parent
/// directory (the output file itself does not exist yet). `None` when the parent can't be
/// resolved or the platform query fails — the caller treats that as "don't block the queue".
fn destination_available_bytes(output_path: &str) -> Option<u64> {
    let parent = std::path::Path::new(output_path).parent()?;
    fs4::available_space(parent).ok()
}

fn get_next_job(db: &Connection) -> Option<JobInfo> {
    let mut stmt = db
        .prepare(
            "SELECT id, source_path, output_path, preset, status, original_size, converted_size,
                kept_file, space_saved, error_message, failure_class, queue_order, created_at,
                completed_at, started_at, remote_host, skip_reason
         FROM jobs WHERE status = 'queued'
         ORDER BY queue_order ASC LIMIT 1",
        )
        .ok()?;

    stmt.query_row([], |row| {
        Ok(JobInfo {
            id: row.get(0)?,
            source_path: row.get(1)?,
            output_path: row.get(2)?,
            preset: row.get(3)?,
            status: row.get(4)?,
            original_size: row.get(5)?,
            converted_size: row.get(6)?,
            kept_file: row.get(7)?,
            space_saved: row.get(8)?,
            error_message: row.get(9)?,
            failure_class: row.get(10)?,
            queue_order: row.get(11)?,
            created_at: row.get(12)?,
            completed_at: row.get(13)?,
            started_at: row.get(14)?,
            remote_host: row.get(15)?,
            skip_reason: row.get(16)?,
        })
    })
    .ok()
}

/// Takes the locator as a parameter rather than a `&Ctx`: this runs *under* the DB guard at its
/// `process_queue` call site, and a `&Ctx`-taking resolver would invite re-locking the
/// non-reentrant `ctx.db` mutex there.
fn get_handbrake_path(
    db: &Connection,
    locator: &dyn crate::handbrake::HandbrakeLocator,
) -> Option<String> {
    let configured: Option<String> = db
        .query_row(
            "SELECT value FROM settings WHERE key = 'handbrake_path'",
            [],
            |row| row.get(0),
        )
        .ok();

    crate::handbrake::resolve_with_locator(configured.as_deref(), locator)
}

fn get_cleanup_mode(db: &Connection) -> String {
    crate::settings_ops::read_cleanup_mode(db)
}

fn get_low_disk_min_gb(db: &Connection) -> f64 {
    db.query_row(
        "SELECT value FROM settings WHERE key = 'low_disk_min_gb'",
        [],
        |row| row.get::<_, String>(0),
    )
    .ok()
    .and_then(|v| v.parse::<f64>().ok())
    .unwrap_or(0.0)
}

/// Persisted "the user deliberately stopped the queue" flag, stored in the settings table.
/// Read-with-default (no seed) so existing databases need no migration and the settings-count
/// guard test is untouched. It is backend runtime state — NOT in ALLOWED_KEYS, NOT in the UI.
// `pub` (not `pub(crate)`): the desktop-only updater's test suite (src-tauri/src/updater.rs)
// calls this directly across the crate boundary to set up queue-pause scenarios.
pub fn set_queue_paused(db: &Connection, paused: bool) {
    // Lifting a stop that is actually in force means somebody — Start, Resume, Cancel, a cleared
    // queue, a watched file, or the launch-time lift itself — has taken ownership of the pause
    // state. The updater's `update_drain_pause` breadcrumb records only that it caused *a* pause,
    // never which one, so it must not outlive that: otherwise a later, unrelated pause the user
    // set deliberately would be lifted at the next launch. Guarded on the queue really being
    // paused, so a no-op clear (the watcher's, while a drain is armed but has not landed yet)
    // does not spend a breadcrumb that refers to a stop still to come.
    if !paused && is_queue_paused(db) {
        forget_drain_pause(db);
    }
    let _ = db.execute(
        "INSERT INTO settings (key, value) VALUES ('queue_paused', ?1)
         ON CONFLICT(key) DO UPDATE SET value = ?1",
        params![if paused { "true" } else { "false" }],
    );
}

/// Persists a stop the *user* asked for: the paused flag, plus the release of any updater claim
/// on it.
///
/// One function so the two cannot drift apart. A user pause that left the updater's breadcrumb
/// standing would be lifted by a failed install or by the next launch — and on unix the two are
/// otherwise indistinguishable, because SIGSTOP leaves the queue thread alive so `is_running`
/// never clears.
pub fn set_user_queue_pause(db: &Connection) {
    set_queue_paused(db, true);
    forget_drain_pause(db);
}

/// Backend-only settings row recording that a persisted queue pause was the *updater's* doing —
/// it drained a busy queue for a user-requested "Install and restart". Read-with-default (no
/// seed) so existing databases need no migration and the settings-count guard is untouched. NOT
/// in ALLOWED_KEYS, NOT in the UI — same discipline as `queue_paused`.
///
/// Lives here rather than in the desktop shell's `updater` module because `set_queue_paused`
/// below must release the claim, and core cannot reach into the shell.
pub fn read_drain_pause(db: &Connection) -> bool {
    db.query_row(
        "SELECT value FROM settings WHERE key = 'update_drain_pause'",
        [],
        |r| r.get::<_, String>(0),
    )
    .map(|v| v == "true")
    .unwrap_or(false)
}

pub fn set_drain_pause(db: &Connection, armed: bool) {
    let _ = db.execute(
        "INSERT INTO settings (key, value) VALUES ('update_drain_pause', ?1)
         ON CONFLICT(key) DO UPDATE SET value = ?1",
        params![if armed { "true" } else { "" }],
    );
}

/// Drops the updater's claim on the persisted queue pause.
///
/// The breadcrumb is a bare boolean — it records that the updater caused *a* pause, not *which*
/// one — so it is only sound for as long as nobody else has touched the pause state. Called by
/// `set_queue_paused` whenever a real stop is being lifted, and by `pause_conversion` when the
/// user stops the queue themselves: after either, the pause in force is somebody else's and
/// lifting it at the next launch would override a deliberate decision.
pub fn forget_drain_pause(db: &Connection) {
    set_drain_pause(db, false);
}

/// The launch-time decision: whether to start the queue, after lifting any pause the updater
/// itself caused. Composed here rather than inline in `setup()` so the "consult the breadcrumb
/// before honouring the pause" step is pinned by a test — `setup()` itself is not reachable from
/// one.
pub fn should_resume_queue_at_launch(db: &Connection, has_queued: bool) -> bool {
    let queue_paused = take_drain_pause(db, is_queue_paused(db));
    should_auto_resume(has_queued, queue_paused)
}

/// Lifts a queue pause the updater itself caused, exactly once, and reports the queue's real
/// paused state.
///
/// A user-initiated "Install and restart" against a busy queue drains it by arming
/// `pause_after_current`, which `process_queue` consumes into a *persisted* `queue_paused = true`
/// plus a `break` with jobs still queued. The user never pressed Pause — the updater did — so
/// leaving that pause in force after the update restart would strand the rest of their batch
/// indefinitely. The breadcrumb marks the pause as the updater's doing.
///
/// Consumed whether or not it is used, so a breadcrumb left behind by an install that never got
/// as far as pausing anything cannot resurface against an unrelated pause later.
pub fn take_drain_pause(db: &Connection, queue_paused: bool) -> bool {
    // Read before any write: `set_queue_paused(false)` below re-enters `forget_drain_pause`.
    let was_update_drain = read_drain_pause(db);
    set_drain_pause(db, false);
    if was_update_drain && queue_paused {
        set_queue_paused(db, false);
        return false;
    }
    queue_paused
}

pub fn is_queue_paused(db: &Connection) -> bool {
    db.query_row(
        "SELECT value FROM settings WHERE key = 'queue_paused'",
        [],
        |r| r.get::<_, String>(0),
    )
    .map(|v| v == "true")
    .unwrap_or(false)
}

/// Whether launch should auto-start the queue: only when jobs are queued AND the user did not
/// leave the queue deliberately paused. Pure so the launch decision is unit-testable.
pub fn should_auto_resume(has_queued: bool, queue_paused: bool) -> bool {
    has_queued && !queue_paused
}

/// Whether a source path is *confirmed* gone, from the result of a `try_exists` probe.
/// Only a clean `Ok(false)` counts. An `Err` — an unreadable parent directory, a stalled
/// mount — means the answer is unknown, so fail open (same policy as the low-disk gate) and
/// let HandBrake try: a stat quirk must never report a file that exists as deleted.
fn source_is_confirmed_missing(probe: std::io::Result<bool>) -> bool {
    matches!(probe, Ok(false))
}

/// Whether we can actually read `path` ourselves, right now.
///
/// This exists because HandBrake's stderr is byte-identical for a zero-byte file, a
/// directory, and a healthy file we lack permission to open — all exit 2 with
/// "No title found." Believing HandBrake alone would eventually offer good files for
/// deletion. Opening and reading one byte is our own evidence.
///
/// Every failure mode returns `false`, which the classifier routes to `Environment` and
/// therefore never destroys. That is the opposite polarity from
/// [`source_is_confirmed_missing`], which fails open because there the safe answer is
/// "let HandBrake try".
pub(crate) fn source_is_readable(path: &str) -> bool {
    use std::io::Read;
    match std::fs::File::open(path) {
        Ok(mut f) => {
            let mut byte = [0u8; 1];
            // Ok(0) is a legitimately empty but readable file.
            f.read(&mut byte).is_ok()
        }
        Err(_) => false,
    }
}

/// Outcome of trying to claim the next job by flipping it 'queued' -> 'encoding'. The claim is
/// conditional (`AND status = 'queued'`) so a job that `clear_queue`/`remove_job` deleted during
/// the pre-spawn window is not resurrected — spawning on a deleted row could trash the source.
#[derive(Debug, PartialEq, Eq)]
enum ClaimOutcome {
    Claimed,
    Gone,
    Failed(String),
}

/// Atomically claim `job_id` for encoding iff it is still queued. Distinguishes a genuine DB
/// error from "row no longer queued" so a failing UPDATE can't spin the queue on the same job.
///
/// Also stamps `started_at`, the anchor for the encode duration shown in History. The
/// invariant: `started_at` is set here and cleared by any NON-terminal transition back out
/// of `encoding` — `recover_interrupted_jobs` and `pause_conversion`. Terminal transitions
/// (done/skipped/error) leave it alone. A new transition out of `encoding` must answer this
/// question or it will report a stale duration.
fn claim_job(db: &Connection, job_id: &str) -> ClaimOutcome {
    let now = chrono::Utc::now().to_rfc3339();
    match db.execute(
        "UPDATE jobs SET status = 'encoding', started_at = ?2 WHERE id = ?1 AND status = 'queued'",
        params![job_id, now],
    ) {
        Ok(0) => ClaimOutcome::Gone,
        Ok(_) => ClaimOutcome::Claimed,
        Err(e) => ClaimOutcome::Failed(e.to_string()),
    }
}

const STDERR_TAIL_BYTES: usize = 8192;

/// Drain a reader to EOF keeping only the last STDERR_TAIL_BYTES bytes, so the pipe
/// never fills while memory stays bounded no matter how much HandBrake logs.
fn read_bounded_tail(mut reader: impl Read) -> String {
    let mut tail: Vec<u8> = Vec::with_capacity(STDERR_TAIL_BYTES * 2);
    let mut buf = [0u8; 4096];
    while let Ok(n) = reader.read(&mut buf) {
        if n == 0 {
            break;
        }
        tail.extend_from_slice(&buf[..n]);
        if tail.len() > STDERR_TAIL_BYTES {
            tail.drain(..tail.len() - STDERR_TAIL_BYTES);
        }
    }
    String::from_utf8_lossy(&tail).into_owned()
}

const ERROR_TAIL_LINES: usize = 20;

/// A failure prefix plus the informative end of HandBrake's stderr, so the history
/// entry says WHY the encode failed instead of just that it did. The diagnostic line
/// is promoted to the headline because the UI truncates the entry to a single line —
/// leading with HandBrake's build banner would bury the reason (see the "Compile-time
/// hardening features are enabled" false alarm).
fn message_with_tail(prefix: &str, tail: &str) -> String {
    let lines: Vec<&str> = tail.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return prefix.to_string();
    }
    let start = lines.len().saturating_sub(ERROR_TAIL_LINES);
    let tail_block = lines[start..].join("\n");
    match crate::failure_class::diagnostic_headline(&lines) {
        Some(headline) => format!("{prefix}: {headline}\n{tail_block}"),
        None => format!("{prefix}:\n{tail_block}"),
    }
}

fn error_message_from_tail(tail: &str) -> String {
    message_with_tail("Conversion failed", tail)
}

/// Zero-byte outputs fail with the same stderr diagnostics as a nonzero exit —
/// HandBrake usually said why nothing was written (e.g. "No title found").
fn empty_output_error_message(tail: &str) -> String {
    message_with_tail("Conversion produced an empty output file", tail)
}

/// Record a failed job WITHOUT notifying: status + error_message in the DB and the two
/// frontend events. For failures the user already knows about because they caused them —
/// a source file they moved or deleted — where a desktop notification is just noise.
fn record_job_error_quiet(
    ctx: &Ctx,
    job_id: &str,
    err_msg: &str,
    class: crate::failure_class::FailureClass,
) {
    let now = chrono::Utc::now().to_rfc3339();
    {
        let db = ctx.db.lock().unwrap();
        let _ = db.execute(
            "UPDATE jobs SET status = 'error', error_message = ?2, completed_at = ?3, \
             failure_class = ?4 WHERE id = ?1",
            params![job_id, err_msg, now, class.as_str()],
        );
    }
    ctx.events.emit_t(
        "job-error",
        serde_json::json!({ "job_id": job_id, "error": err_msg }),
    );
    ctx.events.emit_t(
        "job-status-changed",
        serde_json::json!({ "job_id": job_id, "status": "error" }),
    );

    // The error fire point, and deliberately HERE rather than in the `record_job_error`
    // wrapper: this is the single choke point for all nine error bookings, and the wrapper
    // misses the direct call from process_queue's vanished-source gate.
    crate::hooks::fire_post_convert(ctx, job_id);
}

/// Record a failed job: everything `record_job_error_quiet` does, plus the per-file
/// notification. The default for every failure path in process_queue.
fn record_job_error(
    ctx: &Ctx,
    job_id: &str,
    file_name: &str,
    err_msg: &str,
    class: crate::failure_class::FailureClass,
) {
    record_job_error_quiet(ctx, job_id, err_msg, class);

    let notify_per_file = {
        let db = ctx.db.lock().unwrap();
        db.query_row(
            "SELECT value FROM settings WHERE key='notifications_per_file'",
            params![],
            |r| r.get::<_, String>(0),
        )
        .map(|v| v == "true")
        .unwrap_or(true)
    };
    if notify_per_file {
        ctx.events
            .notify("ConvertBar", &format!("{} failed", file_name));
    }
}

/// Consume the "pause after current job" flag: returns true when the queue should stop after the
/// job that just finished, clearing the flag so the pause fires exactly once. A single atomic take
/// replaces the previous read-then-clear (two separate lock acquisitions) at the call site.
fn take_pause_after_current(converter: &ConverterState) -> bool {
    let mut guard = converter.pause_after_current.lock().unwrap();
    // Pause's marker lives only as long as the arming it marks: the desktop updater arms the flag
    // directly, and a marker left over from a consumed pause must never let a Resume undo that.
    *converter.pause_armed_by_pause.lock().unwrap() = false;
    std::mem::replace(&mut *guard, false)
}

/// The menu-bar status shown once the queue drains: `error` if any job failed during the run,
/// otherwise `idle`. Kept pure so the end-of-run transition is unit-testable.
fn final_run_status(had_errors: bool) -> &'static str {
    if had_errors {
        "error"
    } else {
        "idle"
    }
}

/// Resets `is_running` to false when the queue thread exits — including on an unwinding panic,
/// so a crash in `process_queue` can't wedge the queue by leaving the flag stuck true (which
/// makes every future `run_queue` early-return, permanently). Poison-tolerant so a poisoned
/// `is_running` still gets cleared.
struct RunningGuard<'a> {
    state: &'a ConverterState,
    armed: bool,
}

impl<'a> RunningGuard<'a> {
    fn new(state: &'a ConverterState) -> Self {
        Self { state, armed: true }
    }

    /// The slot has already been released, atomically against `claim_queue_slot`. Stand down:
    /// once released, another thread may have claimed it, and clearing `is_running` under a
    /// queue thread that is genuinely running would let a THIRD claim succeed and run two queues
    /// at once.
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for RunningGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            *self
                .state
                .is_running
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = false;
        }
    }
}

/// How a single pass of the queue ended. Only a TRUE drain may be followed by another pass:
/// every other ending is a deliberate stop (shutdown, low disk, pause-after-current) and looping
/// would override the user's or the platform's decision — `get_next_job` does not consult
/// `queue_paused`, so a loop-back after a pause would silently un-pause the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PassOutcome {
    Drained,
    Stopped,
}

/// Core queue processing logic. Call from a background thread.
/// The `is_running` flag must be set to true before calling this.
///
/// Runs `process_queue_pass` until a pass ends without new work waiting behind it. The second
/// and later passes exist because `claim_queue_slot` refuses every `run_queue` for as long as
/// this thread holds `is_running`, and a refused `run_queue` returns SILENTLY — so a file that
/// a watched folder ingests while the pass's `queue-drained` hook is blocking (up to 300s per
/// batch, per mechanism) would otherwise sit `queued` until some unrelated later event, with the
/// tray already showing idle. Anything the refusal missed is picked up here instead of being
/// stranded.
fn process_queue(ctx: &Ctx) {
    // Clears is_running on every exit path (early return, or panic). Held across ALL passes:
    // releasing it between them would reopen exactly the window this loop closes. On the normal
    // exit the slot is released by `release_queue_slot_unless_work_arrived` instead and the
    // guard is disarmed — see there for why that release cannot be a plain drop.
    let mut running = RunningGuard::new(&ctx.converter);

    'passes: loop {
        if process_queue_pass(ctx) != PassOutcome::Drained {
            return;
        }
        // Settle "is there more work?" and release the slot only when the answer is still no at
        // the instant of the release. `work_arrived_while_busy` is the SINGLE decision point:
        // every loop-back goes through it, so no branch can loop on the flag alone.
        loop {
            if work_arrived_while_busy(ctx) {
                eprintln!(
                    "convertbar: work was queued while the queue was busy — running another \
                     pass instead of leaving it stranded"
                );
                continue 'passes;
            }
            if release_queue_slot_unless_work_arrived(&ctx.converter) {
                running.disarm();
                return;
            }
            // A start was refused in the release instant. The slot is still ours and the flag is
            // still set, so this loop's head consumes it and lets the DB decide — another pass
            // if there is really something queued, another release attempt if there is not.
            eprintln!(
                "convertbar: a queue start was refused as this run was releasing its slot — \
                 re-checking rather than stranding whatever it was for"
            );
        }
    }
}

/// Whether a refused `run_queue` left real work behind. The flag alone is not enough: a refusal
/// can race a `clear_queue`/`remove_job` that then deletes the very row it was about, and looping
/// on the flag alone would spin. The flag is consumed unconditionally (so one refusal can cause
/// at most one re-check) and the DB is the authority on whether there is anything to do.
fn work_arrived_while_busy(ctx: &Ctx) -> bool {
    if !ctx.converter.take_work_arrived_while_busy() {
        return false;
    }
    let db = match ctx.db.lock() {
        Ok(db) => db,
        Err(_) => return false,
    };
    get_next_job(&db).is_some()
}

/// One pass: drain the queue, then report. Split out of `process_queue` so the re-check loop
/// above has something to call; the per-run state it resets below is per-PASS on purpose — a
/// pass is exactly the run the refused `run_queue` would have started.
fn process_queue_pass(ctx: &Ctx) -> PassOutcome {
    // Every run/resume starts fresh: a stale reason from a prior pause must not linger once
    // the queue is running again (and be gone entirely if this run never hits the gate).
    *ctx.converter.low_disk_pause.lock().unwrap() = None;
    *ctx.converter.unreachable_stop.lock().unwrap() = None;
    // Once per run, not once per file: a broken receiver on a 200-file queue must produce one
    // notification, and the next run must be able to notify again.
    *ctx.converter.hook_failure_notified.lock().unwrap() = false;
    let mut had_errors = false;
    // A TRUE drain: get_next_job found nothing left. Deliberately NOT set by the
    // pause-after-current break below, which is also every pause on Windows
    // (`control::pause_conversion` falls back to it when the process cannot be frozen), and
    // never reached at all by the low-disk and shutdown returns. Only this flag gates the
    // queue-drained hook.
    let mut drained = false;
    // Set once a remote job's turn has ended. Its error paths `continue` past the done path's
    // pause-after-current check, and Pause arms that flag between a remote job's transfers.
    let mut after_remote_job = false;
    loop {
        if after_remote_job && pause_if_armed(ctx) {
            break;
        }
        // Quit path: kill_active_child armed shutdown. Bail before picking up another
        // job — teardown would otherwise race a fresh HandBrakeCLI spawn and orphan it.
        // Return (not break) so no "Queue complete" notification fires mid-quit, and `Stopped`
        // so the caller does not start another pass into a teardown.
        if ctx.converter.is_shutting_down() {
            return PassOutcome::Stopped;
        }
        let job;
        let handbrake_path_opt;
        let low_disk_min_gb;
        let encode_priority;
        let ram_disk_gb;
        {
            let db = ctx.db.lock().unwrap();
            job = match get_next_job(&db) {
                Some(j) => j,
                None => {
                    drained = true;
                    break;
                }
            };
            handbrake_path_opt = get_handbrake_path(&db, &*ctx.handbrake);
            low_disk_min_gb = get_low_disk_min_gb(&db);
            // Read per job, not once per queue run: "applies to the next encode" is the
            // documented semantics, and handbrake_path is already re-read the same way.
            encode_priority = crate::settings_ops::read_encode_priority(&db);
            ram_disk_gb = crate::settings_ops::normalize_ram_disk_gb(
                &read_setting_opt(&db, "remote_ram_disk_gb").unwrap_or_default(),
            );
            // The job is flipped to 'encoding' below, AFTER the low-disk gate — a gated job
            // must stay 'queued' so the Resume button can retry it.
            //
            // cleanup_mode is deliberately NOT captured here: an encode can run for minutes to
            // hours, and the user may switch to "keep" while this job is mid-flight (see the
            // fresh read right before the cleanup decision, below).
        }

        let file_name = std::path::Path::new(&job.source_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown")
            .to_string();

        // A remote job (ADR 0005) runs the same encode on a staged copy. Its paths are paths on
        // another machine, so no local gate below is ever asked about them.
        let remote = match job.remote_host.as_deref() {
            None => None,
            Some(host) => match ctx.remote.get() {
                Some(setup) if setup.knows_host(host) => Some((host.to_string(), setup)),
                _ => {
                    had_errors = true;
                    record_job_error(
                        ctx,
                        &job.id,
                        &file_name,
                        &format!("{host} is not a configured remote host"),
                        crate::failure_class::FailureClass::Environment,
                    );
                    continue;
                }
            },
        };

        // Vanished-source gate: a queued file can be moved, trashed, or consumed by another tool
        // before its turn. Handing the dead path to HandBrakeCLI makes it fail with the reason
        // buried in a stderr dump, so stat first and record what actually happened. Quietly: the
        // user removed the file themselves, so the history entry is enough — no notification.
        // Ahead of the low-disk gate on purpose: a job that can never run must not hold up the
        // queue behind a disk pause, and the gate would size it from a source that isn't there.
        // A remote source is tested on its host, after the claim (`pull_source`).
        if remote.is_none()
            && source_is_confirmed_missing(std::path::Path::new(&job.source_path).try_exists())
        {
            had_errors = true;
            record_job_error_quiet(
                ctx,
                &job.id,
                "Source file no longer exists",
                crate::failure_class::FailureClass::Environment,
            );
            continue;
        }

        // Decided once, for the gate below and for the turn: the size of the RAM disk this job is
        // staged on, or none for the SSD (ADR 0008).
        let ram_disk = remote.as_ref().and_then(|(_, setup)| {
            setup
                .ram
                .as_ref()?
                .size_for(ram_disk_gb, &job.id, job.original_size)
        });

        // Low-disk gate: before committing this job to 'encoding', ensure the destination
        // filesystem has room for the floor plus the encode (2× source). On a shortfall, stop
        // the run like "Pause after this" — leave the job 'queued', tell the UI why, and return
        // (nothing completed, so no "Queue complete" notification). Fail open: a 0 threshold, an
        // unresolvable parent, or a failed free-space query all let the encode proceed.
        // A remote job's encode happens in staging: its source copy and its result, about twice
        // the source, which is what the headroom factor already reserves. On a RAM disk it writes
        // nothing here, so the free space here does not hold it up.
        let (gate_target, gate_path) = match &remote {
            Some((_, setup)) => (
                setup.staging.join("result").to_string_lossy().into_owned(),
                setup.staging.to_string_lossy().into_owned(),
            ),
            None => (job.output_path.clone(), job.output_path.clone()),
        };
        if low_disk_min_gb > 0.0 && ram_disk.is_none() {
            if let Some(available) = destination_available_bytes(&gate_target) {
                let floor = gb_to_bytes(low_disk_min_gb);
                let source_size = job.original_size.unwrap_or(0).max(0) as u64;
                if !has_enough_disk(available, floor, source_size) {
                    let required = required_free_bytes(floor, source_size);
                    let pause = LowDiskPause {
                        path: gate_path,
                        available_bytes: available,
                        required_bytes: required,
                    };
                    *ctx.converter.low_disk_pause.lock().unwrap() = Some(pause.clone());
                    ctx.events.emit_t("queue-paused-low-disk", &pause);
                    ctx.events.emit_t(
                        "menu-bar-update",
                        MenuBarUpdate {
                            // Reuse the end-of-run status so a prior job's failure in this run
                            // still surfaces as "error" in the tray; otherwise a paused queue reads
                            // "idle". (had_errors is in scope at the top of process_queue.)
                            status: final_run_status(had_errors).to_string(),
                            percent: None,
                            file_name: None,
                            eta_seconds: None,
                            queue_count: None,
                            fps: None,
                        },
                    );
                    // `Stopped`: the job is still queued, so a re-check would find work and
                    // loop straight back into the same shortfall.
                    return PassOutcome::Stopped;
                }
            }
        }

        // Outside the db-lock scope: record_job_error takes the lock itself, and this
        // failure must count toward had_errors and emit the same events as any other.
        let handbrake_path = match handbrake_path_opt {
            Some(p) => p,
            None => {
                had_errors = true;
                record_job_error(
                    ctx,
                    &job.id,
                    &file_name,
                    crate::handbrake::HANDBRAKE_NOT_FOUND,
                    crate::failure_class::FailureClass::Environment,
                );
                continue;
            }
        };

        // Checked before the claim and the spawn, like the missing-HandBrake case above: a
        // preset file that cannot serve this job is booked by name instead of surfacing as
        // HandBrake's own unclassifiable failure. See `handbrake::preset_import_args`.
        let import_args = match crate::handbrake::preset_import_args(ctx, &job.preset) {
            Ok(args) => args,
            Err(e) => {
                had_errors = true;
                record_job_error(
                    ctx,
                    &job.id,
                    &file_name,
                    &e,
                    crate::failure_class::FailureClass::Environment,
                );
                continue;
            }
        };

        // Claim the job by flipping it to 'encoding' ONLY if it is still 'queued'. The original
        // code did this select+flip under a single db-lock; relocating the flip past the disk
        // gate (whose statvfs can stall on a slow/asleep/network volume) reopened a window where
        // `clear_queue`/`remove_job` — which delete 'queued' rows — could remove this job before
        // the flip. Without the `AND status = 'queued'` guard the loop would then spawn HandBrake
        // on a deleted row and, on success, trash/delete the user's SOURCE file. The conditional
        // claim + row-count check closes that window: 0 rows affected means the job is gone, so
        // skip it.
        let claim = {
            let conn = ctx.db.lock().unwrap();
            claim_job(&conn, &job.id)
        };
        match claim {
            ClaimOutcome::Claimed => {}
            // Removed during the pre-spawn window (e.g. Clear/Remove while the disk stat stalled).
            ClaimOutcome::Gone => continue,
            // A failing UPDATE must NOT re-loop on the same job forever; record and move on.
            ClaimOutcome::Failed(e) => {
                had_errors = true;
                record_job_error(
                    ctx,
                    &job.id,
                    &file_name,
                    &format!("Failed to claim job: {e}"),
                    crate::failure_class::FailureClass::Environment,
                );
                continue;
            }
        }

        *ctx.converter.current_job_id.lock().unwrap() = Some(job.id.clone());
        *ctx.converter.is_paused.lock().unwrap() = false;

        ctx.events.emit_t(
            "job-status-changed",
            serde_json::json!({
                "job_id": job.id,
                "status": "encoding"
            }),
        );

        // Count remaining queued jobs for tray info
        let queue_count: usize = {
            let db = ctx.db.lock().unwrap();
            db.query_row(
                "SELECT COUNT(*) FROM jobs WHERE status = 'queued'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap_or(0) as usize
        };

        ctx.events.emit_t(
            "menu-bar-update",
            MenuBarUpdate {
                status: "encoding".to_string(),
                percent: Some(0.0),
                file_name: Some(file_name.clone()),
                eta_seconds: None,
                queue_count: Some(queue_count),
                fps: None,
            },
        );

        after_remote_job = remote.is_some();
        let mut turn = remote.as_ref().map(|(_, setup)| RemoteTurn {
            ctx,
            setup,
            job_id: job.id.clone(),
            disk: None,
            keep_outage_marker: false,
        });
        if let (Some(turn), Some(bytes)) = (turn.as_mut(), ram_disk) {
            if let Err(e) = turn.make_disk(bytes) {
                // This turn never asked the host about the job, so ADR 0007's marker still holds.
                turn.keep_outage_marker =
                    turn.back_to_the_queue(&file_name, &format!("no RAM disk ({e})"));
                had_errors |= !turn.keep_outage_marker;
                continue;
            }
            eprintln!("convertbar: staging {file_name} on a RAM disk of {bytes} bytes");
        }

        // Which local file HandBrake reads. For a remote job it is the staged copy, and the pull
        // baseline is what every fingerprint of this job is taken from.
        let mut baseline: Option<crate::remote::RemoteStat> = None;
        let input_path: String = match (&remote, &turn) {
            (Some((host, setup)), Some(turn)) => {
                emit_phase(ctx, &job.id, Some("Pulling…"));
                let pulled = pull_source(ctx, setup, host, &job, turn.place());
                // First of all: on a full disk, no failure says anything about the host or the
                // file. The other two endings wrote nothing, or belong to a Cancel or a quit.
                if !matches!(pulled, Err(PullFailure::Gone | PullFailure::Killed))
                    && turn.disk_is_full()
                {
                    had_errors |= !turn.back_to_the_queue(&file_name, "its RAM disk is full");
                    continue;
                }
                match pulled {
                    Ok((staged, stat)) => {
                        baseline = Some(stat);
                        staged.to_string_lossy().into_owned()
                    }
                    // Only a definite "not there" from a readable parent, like the local gate.
                    Err(PullFailure::Gone) => {
                        match published_before_outage(ctx, setup, host, &job) {
                            Ok(Some(published)) => {
                                let saved = job
                                    .original_size
                                    .map_or(0, |original| original - published.size);
                                if !book_without_encode(
                                    ctx,
                                    &job.id,
                                    &Booking {
                                        status: "done",
                                        kept_file: "converted",
                                        converted_size: Some(published.size),
                                        space_saved: saved,
                                        skip_reason: None,
                                    },
                                ) {
                                    continue;
                                }
                                notify_file_finished(
                                    ctx,
                                    false,
                                    &format!(
                                        "{} converted — saved {}",
                                        file_name,
                                        format_bytes_short(saved)
                                    ),
                                );
                                if pause_if_armed(ctx) {
                                    break;
                                }
                                continue;
                            }
                            Err(e @ crate::remote::RemoteError::Unreachable { .. }) => {
                                stop_for_unreachable(ctx, &job.id, &file_name, &e);
                                return PassOutcome::Stopped;
                            }
                            // Not that edge, or the host could not say: today's quiet booking.
                            Ok(None) | Err(_) => {}
                        }
                        had_errors = true;
                        record_job_error_quiet(
                            ctx,
                            &job.id,
                            "Source file no longer exists",
                            crate::failure_class::FailureClass::Environment,
                        );
                        continue;
                    }
                    Err(PullFailure::Failed(
                        e @ crate::remote::RemoteError::Unreachable { .. },
                    )) => {
                        stop_for_unreachable(ctx, &job.id, &file_name, &e);
                        return PassOutcome::Stopped;
                    }
                    Err(PullFailure::Failed(e)) => {
                        had_errors = true;
                        record_job_error(
                            ctx,
                            &job.id,
                            &file_name,
                            &e.message(),
                            crate::failure_class::FailureClass::Environment,
                        );
                        continue;
                    }
                    Err(PullFailure::Killed) => continue,
                }
            }
            _ => job.source_path.clone(),
        };

        // Skip-by-source-media for a remote job probes the staged copy, the first moment the
        // file can be probed at all: one already at the target is neither encoded nor pushed.
        if remote.is_some() && already_at_target(ctx, &handbrake_path, &job, &input_path) {
            if !book_without_encode(ctx, &job.id, &ALREADY_AT_TARGET) {
                continue;
            }
            notify_file_finished(
                ctx,
                false,
                &format!("{file_name} — already at the target, left as it is"),
            );
            if pause_if_armed(ctx) {
                break;
            }
            continue;
        }
        // A Cancel since the pull (its re-stat, or the probe) had no child to kill: it only
        // booked the row, and that is the only sign of it. Never encode a cancelled job.
        if remote.is_some() && !job_still_running(ctx, &job.id) {
            continue;
        }

        let in_place = is_in_place(&job.source_path, &job.output_path);
        let encode_target = match &turn {
            // Straight to staging under the result's name: there is no local in-place temp.
            Some(turn) => {
                let target = crate::remote::staged_result(turn.place(), &job.output_path);
                if let Some(parent) = target.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                target
            }
            None if in_place => in_place_temp_path(&job.source_path),
            None => std::path::PathBuf::from(&job.output_path),
        };
        if in_place && remote.is_none() {
            // Clear any stale temp left by a previous crash so HandBrake writes a fresh file.
            let _ = std::fs::remove_file(&encode_target);
        }
        if remote.is_some() {
            emit_phase(ctx, &job.id, None);
        }

        // Spawn HandBrakeCLI
        let mut cmd = Command::new(&handbrake_path);
        cmd.arg("-Z")
            .arg(&job.preset)
            .args(&import_args)
            .arg("-O")
            .arg("-i")
            .arg(&input_path)
            .arg("-o")
            .arg(&encode_target)
            .stderr(Stdio::piped())
            .stdout(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(crate::priority::creation_flags(encode_priority));
        }
        let child = cmd.spawn();

        let mut child = match child {
            Ok(c) => c,
            Err(e) => {
                had_errors = true;
                record_job_error(
                    ctx,
                    &job.id,
                    &file_name,
                    &format!("Failed to start HandBrakeCLI: {}", e),
                    crate::failure_class::FailureClass::Environment,
                );
                *ctx.converter.current_job_id.lock().unwrap() = None;
                continue;
            }
        };

        let pid = child.id();
        // Best-effort by design: EACCES when ConvertBar is itself already niced (setpriority
        // sets an absolute value, so `low` is then a *raise*, which RLIMIT_NICE forbids), and
        // ESRCH if HandBrake already died on a bad input. Neither is a reason to fail an
        // encode that is otherwise fine.
        #[cfg(unix)]
        if let Err(e) = crate::priority::apply_to_child(pid, encode_priority) {
            eprintln!("could not set encode priority for pid {}: {}", pid, e);
        }
        *ctx.converter.current_pid.lock().unwrap() = Some(pid);

        // Read stdout for progress (HandBrakeCLI sends progress to stdout when piped)
        let progress_stream = child.stdout.take();

        // Drain stderr so the process doesn't block on a full pipe buffer, keeping a
        // bounded tail — HandBrake writes its failure reason there, and a bare
        // "Conversion failed" has proven undiagnosable in bug reports.
        let stderr_tail_thread = child
            .stderr
            .take()
            .map(|stderr| std::thread::spawn(move || read_bounded_tail(stderr)));

        // Store child handle for cross-platform cancel support
        *ctx.converter.current_child.lock().unwrap() = Some(child);

        // Close the spawn→store window: if quit armed shutdown after the spawn but
        // before the handle was stored, kill_active_child found None — reap it here.
        // wait_for_active_child then sees the killed status and takes the error path.
        if ctx.converter.is_shutting_down() {
            kill_active_child(&ctx.converter);
        }

        let job_id = job.id.clone();
        let events_clone = ctx.events.clone();
        let file_name_clone = file_name.clone();

        let progress_thread = if let Some(stdout) = progress_stream {
            let handle = std::thread::spawn(move || {
                let mut reader = stdout;
                let mut buf = [0u8; 1024];
                let mut partial = String::new();
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            partial.push_str(&String::from_utf8_lossy(&buf[..n]));
                            while let Some(pos) = partial.find(['\r', '\n']) {
                                let line = partial[..pos].to_string();
                                partial = partial[pos + 1..].to_string();
                                if !line.is_empty() {
                                    if let Some((percent, fps, avg_fps, eta)) =
                                        parse_progress(&line)
                                    {
                                        events_clone.emit_t(
                                            "conversion-progress",
                                            ConversionProgress {
                                                job_id: job_id.clone(),
                                                percent,
                                                fps,
                                                avg_fps,
                                                eta_seconds: eta,
                                            },
                                        );
                                        events_clone.emit_t(
                                            "menu-bar-update",
                                            MenuBarUpdate {
                                                status: "encoding".to_string(),
                                                percent: Some(percent),
                                                file_name: Some(file_name_clone.clone()),
                                                eta_seconds: Some(eta),
                                                queue_count: None,
                                                fps: Some(fps),
                                            },
                                        );
                                    }
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }
            });
            Some(handle)
        } else {
            None
        };

        let exit_status = wait_for_active_child(&ctx.converter);

        if let Some(handle) = progress_thread {
            let _ = handle.join();
        }

        *ctx.converter.current_pid.lock().unwrap() = None;
        *ctx.converter.current_child.lock().unwrap() = None;
        // A remote job is still current through its push and finalize: `RemoteTurn` clears it.
        if remote.is_none() {
            *ctx.converter.current_job_id.lock().unwrap() = None;
        }

        // Joined here rather than inside individual arms: the child has already exited, so
        // the drain thread is at EOF and this returns promptly on every path. The success
        // arm needs the tail too (truncation detection), and hoisting also removes the
        // duplicate join the two failure arms previously had.
        let tail = stderr_tail_thread
            .and_then(|t| t.join().ok())
            .unwrap_or_default();

        // Before anything judges the result, and whatever the exit code says: a result that a full
        // disk cut short must never be pushed over its original (ADR 0008).
        if let Some(turn) = turn.as_ref().filter(|t| t.disk_is_full()) {
            had_errors |= !turn.back_to_the_queue(&file_name, "its RAM disk is full");
            continue;
        }

        match exit_status {
            Ok(status) if status.success() => {
                let converted_size = std::fs::metadata(&encode_target)
                    .map(|m| m.len() as i64)
                    .ok();

                // HandBrake can exit 0 yet write nothing usable. A missing or empty
                // output is never a success — without this guard, cleanup could trash
                // the source in favor of a 0-byte file and history would record
                // "done — saved 0B".
                if converted_size.unwrap_or(0) == 0 {
                    had_errors = true;
                    let _ = std::fs::remove_file(&encode_target);
                    let class =
                        crate::failure_class::classify(&crate::failure_class::FailureFacts {
                            exit_code: status.code(),
                            source_readable: source_is_readable(&input_path),
                            stderr_tail: &tail,
                        });
                    // Stamp the identity fingerprint to the source's CURRENT stat at the
                    // moment of condemnation, not the stale add-time value — see
                    // `record_condemned_identity`. Never for Environment/Unknown: those aren't
                    // a verdict on the file at all.
                    if class == crate::failure_class::FailureClass::BadSource {
                        condemn_identity(ctx, &job, baseline, &job.source_path);
                    }
                    record_job_error(
                        ctx,
                        &job.id,
                        &file_name,
                        &empty_output_error_message(&tail),
                        class,
                    );
                    continue;
                }

                // HandBrake exits 0 on a truncated source: it reads the container header,
                // encodes the bytes that are actually there, and reports success. Without
                // this guard the job records 'done', space_saved is computed against the
                // full original size, and cleanup trashes the user's ORIGINAL in favour of
                // a short file. Runs unconditionally — it corrects a wrong answer rather
                // than adding a preference.
                if let Some((got, expected)) = crate::failure_class::decode_shortfall(&tail) {
                    if crate::failure_class::is_truncated(got, expected) {
                        had_errors = true;
                        // encode_target, NEVER job.output_path: for an in-place job
                        // output_path IS the source, so removing it would delete the original.
                        let _ = std::fs::remove_file(&encode_target);
                        let pct = (got as f64 / expected as f64 * 100.0).round() as u64;
                        // Same re-stamp as the classify()-based site below: the truncation is
                        // discovered right now, so the fingerprint recorded at queue time is
                        // stale the instant it's condemned. See `record_condemned_identity`.
                        condemn_identity(ctx, &job, baseline, &job.source_path);
                        record_job_error(
                            ctx,
                            &job.id,
                            &file_name,
                            &format!(
                                "Source appears truncated: decoded {got} of {expected} frames ({pct}%)"
                            ),
                            // NOT BadSource: purge re-scans those rows, and a truncated
                            // file passes a scan by construction, so it would be cleared
                            // from the list every time.
                            crate::failure_class::FailureClass::BadSourceTruncated,
                        );
                        continue;
                    }
                }

                // For in-place, the source is unchanged during the temp encode, so re-stat it now.
                // A remote source is sized by its pull baseline, never by a local path.
                let original_size = if let Some(base) = baseline {
                    base.size
                } else if in_place {
                    std::fs::metadata(&job.source_path)
                        .map(|m| m.len() as i64)
                        .unwrap_or(job.original_size.unwrap_or(0))
                } else {
                    job.original_size.unwrap_or(0)
                };
                let conv_size = converted_size.unwrap_or(0);

                let (kept, space_saved, status_str) = decide_cleanup(original_size, conv_size);

                // Re-read fresh, right here, rather than trusting the value captured at job
                // pickup: this encode can have run for minutes or hours, and update_setting only
                // drops in-place jobs that are still 'queued' — it cannot reach a row that was
                // already 'encoding'. Without this re-read, a job already in flight when the user
                // clicks "Keep both files" would still apply the STALE pre-encode mode below,
                // permanently destroying the original the user just asked to keep. Narrowly
                // scoped and dropped before any emit below (never hold ctx.db across
                // ctx.events.emit_t — the tray listener re-locks it synchronously and
                // std::sync::Mutex is not reentrant).
                let mut cleanup_mode = {
                    let db = ctx.db.lock().unwrap();
                    get_cleanup_mode(&db)
                };

                // A remote job publishes on its host instead (ADR 0005): nothing local is trashed,
                // deleted or renamed. An original that wins pushes nothing, and an in-place result
                // under `keep` is pushed nowhere — the backstop below discards it and drops the
                // row, as it does locally.
                let mut remote_identity: Option<crate::remote::RemoteStat> = None;
                if let (Some((host, setup)), Some(base)) = (&remote, baseline) {
                    if kept == KeptFile::Converted && !(in_place && cleanup_mode == "keep") {
                        match publish_result(
                            ctx,
                            setup,
                            host,
                            &job,
                            &encode_target,
                            conv_size,
                            base,
                        ) {
                            Ok(stat) => remote_identity = Some(stat),
                            Err(PublishFailure::Killed) => continue,
                            // A Cancel already booked it: its booking stands (see pull_source).
                            Err(PublishFailure::Failed(_)) if !job_still_running(ctx, &job.id) => {
                                continue
                            }
                            // Switched to `keep` during the push: the backstop below drops it.
                            Err(PublishFailure::KeepInPlace) => cleanup_mode = "keep".to_string(),
                            Err(PublishFailure::Failed(
                                e @ crate::remote::RemoteError::Unreachable { .. },
                            )) => {
                                stop_for_unreachable(ctx, &job.id, &file_name, &e);
                                return PassOutcome::Stopped;
                            }
                            Err(PublishFailure::Failed(e)) => {
                                had_errors = true;
                                record_job_error(
                                    ctx,
                                    &job.id,
                                    &file_name,
                                    &e.message(),
                                    crate::failure_class::FailureClass::Environment,
                                );
                                continue;
                            }
                        }
                    }
                }

                if remote.is_none() {
                    // Set when the distinct-file cleanup left the loser on disk; carries which file
                    // that was so the error can name it.
                    let mut cleanup_failed: Option<KeptFile> = None;

                    // Which action was actually taken for an in-place job, so the fatality check
                    // below can key off the action rather than off `kept` — see
                    // `in_place_apply_is_fatal`'s doc.
                    let mut in_place_action_taken: Option<InPlaceAction> = None;

                    // Act on the decision. In-place replaces/keeps the source via the temp; the
                    // distinct-file path keeps both names and trashes/deletes the loser as before.
                    let in_place_apply_failed = if in_place {
                        let action = in_place_action(kept, &cleanup_mode);
                        in_place_action_taken = Some(action);
                        apply_in_place_action(
                            action,
                            &encode_target,
                            std::path::Path::new(&job.source_path),
                            ctx.disposer.as_ref(),
                        )
                        .is_err()
                    } else if cleanup_mode == "keep" {
                        // Keep both files. decide_cleanup still ran, so status and space_saved are
                        // unchanged — only the disposal is skipped. cleanup_failed deliberately stays
                        // None: under keep the loser is on disk BY DESIGN, so the exists() verdict
                        // below must not run or every keep job would report a false cleanup failure.
                        false
                    } else {
                        // The loser of the size comparison — the file this job promises to remove.
                        // Neither means there is nothing to remove (no usable output).
                        let loser = match kept {
                            KeptFile::Converted => Some(job.source_path.as_str()),
                            KeptFile::Original => Some(job.output_path.as_str()),
                            KeptFile::Neither => None,
                        };
                        if let Some(loser) = loser {
                            if cleanup_mode == "delete" {
                                let _ = std::fs::remove_file(loser);
                            } else {
                                let _ = ctx.disposer.dispose(loser);
                            }
                            // Read the verdict off the filesystem, not off the primitive's bool: a
                            // loser that is gone satisfies the contract however the call reported
                            // (a source that vanished mid-encode makes `dispose` report failure),
                            // and a loser still sitting there is a failure however it reported.
                            if std::path::Path::new(loser).exists() {
                                cleanup_failed = Some(kept);
                            }
                        }
                        false
                    };

                    // A failed in-place *rename* means the re-encode never replaced the source (and in
                    // trash mode the original may now be in Trash, with the temp left behind). Record an
                    // error instead of a false "done" so history never claims a success that left the
                    // file out of place. A failed temp *removal* is benign and handled as success.
                    if in_place_apply_is_fatal(in_place_action_taken, in_place_apply_failed) {
                        had_errors = true;
                        // Which of the two shapes this is, read off the filesystem rather than
                        // inferred from the mode: the original is still in place both when the
                        // rename failed (delete mode) and when the Trash step was refused, and is
                        // in the Trash only when it genuinely left. Keying this on cleanup_mode
                        // sent trash-mode users hunting in the Trash for a file still on disk.
                        let err_msg = if std::path::Path::new(&job.source_path).exists() {
                            "In-place replacement failed; original left unchanged"
                        } else {
                            "In-place replacement failed; original may be in Trash"
                        };
                        record_job_error(
                            ctx,
                            &job.id,
                            &file_name,
                            err_msg,
                            crate::failure_class::FailureClass::Environment,
                        );
                        // Intentionally leave the temp (`.{stem}.convertbar-tmp.{ext}`): it holds the
                        // re-encoded content, and when the original did reach the Trash it is the
                        // only in-place copy, so removing it would force trash recovery. The marker
                        // keeps it out of scans, and the next in-place encode pre-clears it.
                        continue;
                    }

                    // The distinct-file counterpart: the encode itself succeeded, but the file this
                    // job promised to remove is still on disk, so both copies remain. Recording
                    // 'done'/'skipped' here would claim a cleanup that did not happen and book
                    // space_saved that was never freed — the shape of the v2.0.0 field regression,
                    // where macOS refused the Trash Apple Event and a whole queue silently kept
                    // every original while reporting gigabytes saved.
                    if let Some(stuck) = cleanup_failed {
                        had_errors = true;
                        let which = match stuck {
                            KeptFile::Converted => "original",
                            // Only reachable for Original: Neither never sets cleanup_failed.
                            _ => "larger re-encode",
                        };
                        let verb = if cleanup_mode == "delete" {
                            "deleted"
                        } else {
                            "moved to Trash"
                        };
                        record_job_error(
                        ctx,
                        &job.id,
                        &file_name,
                        &format!("Encode finished, but the {which} could not be {verb}; both files remain"),
                        crate::failure_class::FailureClass::Environment,
                    );
                        continue;
                    }
                } // remote.is_none()

                // In-place + keep is the backstop for the race where a job reaches
                // 'encoding'/'paused' between the user choosing keep and this job's turn:
                // drop_queued_in_place_jobs (queue_ops.rs) only reaches rows still waiting
                // ('queued'/'paused') and can't touch one already running unpaused. RemoveTemp,
                // above, already discarded the wasted re-encode and left the untouched source in
                // place. Recording a 'done' row here — as this code used to — would be a lie on
                // three counts: kept_file/converted_size/space_saved would describe a conversion
                // that never happened; the notification below would claim bytes were saved that
                // weren't; and record_source_identity would fingerprint the UNTOUCHED source,
                // which cheap_skip_reason's identity check (queue_ops.rs) is unconditional on —
                // permanently skipping the file as AlreadyConverted on every future scan/add,
                // even after switching back to Delete, with no escape short of clearing History
                // or touching the file. Delete the row instead, mirroring what
                // drop_queued_in_place_jobs does for a job that hadn't started yet: no row, no
                // fingerprint, no false notification, no phantom savings — and the file is fully
                // eligible to be queued and converted again.
                if in_place && cleanup_mode == "keep" {
                    {
                        let db = ctx.db.lock().unwrap();
                        let _ = db.execute("DELETE FROM jobs WHERE id = ?1", params![job.id]);
                    } // guard dropped before the emit below — the tray listener re-locks ctx.db
                      // synchronously on this same thread, and std::sync::Mutex is not reentrant.
                    ctx.events.emit_t("queue-updated", ());
                    continue;
                }

                let kept_file = match kept {
                    KeptFile::Converted => "converted",
                    KeptFile::Original | KeptFile::Neither => "original",
                };

                let now = chrono::Utc::now().to_rfc3339();

                // Only a row still running is booked: a remote job is current after HandBrake
                // exits, so a Cancel may already have booked it. That Cancel stands.
                let booked = {
                    let db = ctx.db.lock().unwrap();
                    let booked = db.execute(
                        "UPDATE jobs SET status = ?2, converted_size = ?3, kept_file = ?4, space_saved = ?5, completed_at = ?6 \
                         WHERE id = ?1 AND status IN ('encoding', 'paused')",
                        params![job.id, status_str, converted_size, kept_file, space_saved, now],
                    );
                    // In-place encoding replaced the file at source_path, so its insert-time
                    // fingerprint is stale. Refresh it to the final file's identity — for a
                    // remote job, the host's stat of the replaced file, never a staging stat.
                    if let Some(stat) = remote_identity.filter(|_| in_place) {
                        let _ = db.execute(
                            "UPDATE jobs SET source_size = ?2, source_mtime = ?3 WHERE id = ?1",
                            params![job.id, stat.size, stat.mtime_ms],
                        );
                    } else if in_place && remote.is_none() {
                        record_source_identity(&db, &job.id, &job.source_path);
                    }
                    !matches!(booked, Ok(0))
                };
                if !booked {
                    continue;
                }

                ctx.events.emit_t(
                    "job-completed",
                    serde_json::json!({
                        "job_id": job.id,
                        "status": status_str,
                        "kept_file": kept_file,
                        "space_saved": space_saved,
                    }),
                );

                ctx.events.emit_t(
                    "job-status-changed",
                    serde_json::json!({
                        "job_id": job.id,
                        "status": status_str,
                    }),
                );

                // The completion fire point (done/skipped). Outside the db block above — never
                // hold ctx.db across a hook, which is slower than an emit.
                crate::hooks::fire_post_convert(ctx, &job.id);

                let body = match status_str {
                    "done" => format!(
                        "{} converted — saved {}",
                        file_name,
                        format_bytes_short(space_saved)
                    ),
                    "skipped" => format!("{} — kept original (converted was larger)", file_name),
                    _ => format!("{} failed", file_name),
                };
                notify_file_finished(ctx, status_str == "error", &body);

                if pause_if_armed(ctx) {
                    break;
                }
            }
            other => {
                let exit_code = match &other {
                    Ok(s) => s.code(),
                    Err(_) => None,
                };
                // Quit path: the exit handler killed this child, the encode didn't
                // fail. Skip ALL bookkeeping — deleting the partial, writing
                // status='error' (auto-resume only picks up 'encoding'/'paused'),
                // or notifying "failed" would let a scheduler race decide the
                // job's fate. The loop head turns this continue into the return.
                if ctx.converter.is_shutting_down() {
                    continue;
                }
                had_errors = true;
                // Remove the partial encode output (the temp for in-place jobs), never the source.
                let _ = std::fs::remove_file(&encode_target);

                let current_status: Option<String> = ctx
                    .db
                    .lock()
                    .unwrap()
                    .query_row(
                        "SELECT status FROM jobs WHERE id = ?1",
                        params![job.id],
                        |row| row.get(0),
                    )
                    .ok();

                if current_status.as_deref() != Some("error") {
                    let class =
                        crate::failure_class::classify(&crate::failure_class::FailureFacts {
                            exit_code,
                            source_readable: source_is_readable(&input_path),
                            stderr_tail: &tail,
                        });
                    // See `record_condemned_identity`: never for Environment/Unknown.
                    if class == crate::failure_class::FailureClass::BadSource {
                        condemn_identity(ctx, &job, baseline, &job.source_path);
                    }
                    record_job_error(
                        ctx,
                        &job.id,
                        &file_name,
                        &error_message_from_tail(&tail),
                        class,
                    );
                }
            }
        }
    }

    // No more jobs — queue done notification
    {
        let notify_queue_done = {
            let db = ctx.db.lock().unwrap();
            db.query_row(
                "SELECT value FROM settings WHERE key='notifications_queue_done'",
                params![],
                |r| r.get::<_, String>(0),
            )
            .map(|v| v == "true")
            .unwrap_or(true)
        };
        if notify_queue_done {
            ctx.events.notify("ConvertBar", "Queue complete");
        }
    } // the ctx.db guard above is scoped inside this block and is gone by here

    let final_status = final_run_status(had_errors);
    ctx.events.emit_t(
        "menu-bar-update",
        MenuBarUpdate {
            status: final_status.to_string(),
            percent: None,
            file_name: None,
            eta_seconds: None,
            queue_count: None,
            fps: None,
        },
    );

    // Deliberately AFTER the final menu-bar-update: a hook may block for the full timeout (up
    // to 300s), and the tray must not keep showing a stale "converting" status for five
    // minutes after the queue is actually empty. No ctx.db guard is held here.
    if drained {
        crate::hooks::fire_queue_drained(ctx);
    }

    // is_running is NOT reset here: RunningGuard lives in `process_queue`, which decides whether
    // to run another pass. Anything queued while this pass held the slot — including everything
    // that arrived during the hook above — is picked up there.
    if drained {
        PassOutcome::Drained
    } else {
        PassOutcome::Stopped
    }
}

/// A remote job's turn. The job stays the current job through push and finalize, so Pause and
/// Cancel reach its transfers. On every way out of the turn — each `continue` in the queue loop
/// drops it — the current job and its phase label are cleared, its RAM disk is removed and staging
/// is emptied, so there is at most one job's source and result. Dropped outside any `ctx.db` lock: locals declared
/// after it drop first.
struct RemoteTurn<'a> {
    ctx: &'a Ctx,
    setup: &'a crate::remote::RemoteSetup,
    job_id: String,
    /// The device of the RAM disk made for this turn.
    disk: Option<(&'a crate::ramdisk::RamDisks, String)>,
    /// The job goes back into the queue without a look at the host: `REQUEUED_AFTER_OUTAGE_KEY`
    /// is for its next turn.
    keep_outage_marker: bool,
}

impl RemoteTurn<'_> {
    fn make_disk(&mut self, bytes: u64) -> Result<(), String> {
        let ram = self.setup.ram.as_ref().ok_or("not available here")?;
        self.disk = Some((ram, ram.make(bytes)?));
        Ok(())
    }

    /// The folder this turn's `source/` and `result/` are in: the RAM disk, or staging.
    fn place(&self) -> &std::path::Path {
        match &self.disk {
            Some((ram, _)) => ram.mount(),
            None => &self.setup.staging,
        }
    }

    fn disk_is_full(&self) -> bool {
        self.disk
            .as_ref()
            .is_some_and(|(ram, device)| ram.is_full(device))
    }

    /// Puts the job back into the queue at its old place, for the SSD. No error and no hook: its
    /// next turn starts again from the pull. False when it did not go back: a Cancel booked it, or
    /// the server is quitting and leaves the row for recovery, or the row could not be written.
    fn back_to_the_queue(&self, file_name: &str, why: &str) -> bool {
        if self.ctx.converter.is_shutting_down() {
            return false;
        }
        let (requeued, dropped) = {
            let db = self.ctx.db.lock().unwrap();
            let requeued = db.execute(
                "UPDATE jobs SET status = 'queued', started_at = NULL \
                 WHERE id = ?1 AND status IN ('encoding', 'paused')",
                params![self.job_id],
            );
            // The switch to `keep` drops in-place jobs that wait in the queue; this one was
            // running then.
            let dropped = get_cleanup_mode(&db) == "keep"
                && crate::queue_ops::drop_queued_in_place_jobs(&db) > 0;
            (requeued, dropped)
        };
        match requeued {
            Ok(0) => return false,
            Ok(_) => {}
            // Left `encoding`, nothing would run or cancel the row until the next start.
            Err(e) => {
                record_job_error(
                    self.ctx,
                    &self.job_id,
                    file_name,
                    &format!("Could not go back into the queue: {e}"),
                    crate::failure_class::FailureClass::Environment,
                );
                return false;
            }
        }
        eprintln!("convertbar: {file_name} runs again on the SSD: {why}");
        if let Some(ram) = &self.setup.ram {
            ram.use_ssd_for(&self.job_id);
        }
        if dropped {
            self.ctx.events.emit_t("queue-updated", ());
        }
        self.ctx.events.emit_t(
            "job-status-changed",
            serde_json::json!({ "job_id": self.job_id, "status": "queued" }),
        );
        true
    }
}

impl Drop for RemoteTurn<'_> {
    fn drop(&mut self) {
        // First, while the job is still current: a Cancel that comes now must find it. Not when
        // the server quits, because it could end between unmount and detach, and then nothing
        // finds the disk again. The next start removes one that is still mounted.
        if let Some((ram, device)) = self.disk.take() {
            if !self.ctx.converter.is_shutting_down() {
                ram.remove(&device);
            }
        }
        *self
            .ctx
            .converter
            .current_job_id
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        *self
            .ctx
            .converter
            .finalizing_on
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        if let Ok(db) = self.ctx.db.lock() {
            if !self.keep_outage_marker
                && read_setting_opt(&db, REQUEUED_AFTER_OUTAGE_KEY).as_deref() == Some(&self.job_id)
            {
                write_setting(&db, REQUEUED_AFTER_OUTAGE_KEY, None);
            }
        }
        emit_phase(self.ctx, &self.job_id, None);
        self.setup.empty_staging();
    }
}

/// Backend-only settings row naming the job that hit an outage, which the next queue start
/// re-queues (ADR 0003). Read with a default, never in `ALLOWED_KEYS`, like `queue_paused`.
pub(crate) const UNREACHABLE_JOB_KEY: &str = "unreachable_job_id";

/// Backend-only settings row naming a job re-queued after an outage, for the one case where its
/// source being gone means it already finished: a new-name job whose connection dropped after
/// finalize published the result and deleted the original.
pub(crate) const REQUEUED_AFTER_OUTAGE_KEY: &str = "requeued_after_outage_job_id";

pub(crate) fn read_setting_opt(db: &Connection, key: &str) -> Option<String> {
    db.query_row(
        "SELECT value FROM settings WHERE key = ?1",
        params![key],
        |r| r.get::<_, String>(0),
    )
    .ok()
}

pub(crate) fn write_setting(db: &Connection, key: &str, value: Option<&str>) {
    let _ = match value {
        Some(v) => db.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = ?2",
            params![key, v],
        ),
        None => db.execute("DELETE FROM settings WHERE key = ?1", params![key]),
    };
}

/// The next queue start re-queues the job an outage stopped on (ADR 0003) and forgets it.
/// Only that one row, only while it is still the unreachable error it was booked as, and not
/// when its host and path already have an active row. Its timestamps and error are cleared and
/// its place in the order is kept; it starts again from the pull. Returns whether it re-queued.
pub(crate) fn requeue_after_outage(db: &Connection) -> bool {
    let Some(id) = read_setting_opt(db, UNREACHABLE_JOB_KEY) else {
        return false;
    };
    write_setting(db, UNREACHABLE_JOB_KEY, None);
    let requeued = db
        .execute(
            "UPDATE jobs SET status = 'queued', error_message = NULL, failure_class = NULL,
                    completed_at = NULL, started_at = NULL
             WHERE id = ?1 AND status = 'error' AND failure_class = 'unreachable'
               AND NOT EXISTS (
                   SELECT 1 FROM jobs AS active
                   WHERE active.remote_host IS jobs.remote_host
                     AND active.source_path = jobs.source_path
                     AND active.status IN ('queued', 'encoding', 'paused'))",
            params![id],
        )
        .is_ok_and(|n| n > 0);
    if requeued {
        write_setting(db, REQUEUED_AFTER_OUTAGE_KEY, Some(&id));
    }
    requeued
}

/// An unreachable host stops the queue instead of failing every job behind it (ADR 0003). The
/// pause and the remembered job are persisted first, so a restart in the middle neither retries
/// into the outage nor forgets the job; then the job is booked through the notifying path, so
/// its post-convert hook carries the class. The caller ends the pass as the low-disk stop does:
/// no "Queue complete" and no queue-drained hook, because nothing drained.
fn stop_for_unreachable(
    ctx: &Ctx,
    job_id: &str,
    file_name: &str,
    error: &crate::remote::RemoteError,
) {
    let crate::remote::RemoteError::Unreachable { host, step } = error else {
        return;
    };
    {
        let db = ctx.db.lock().unwrap();
        set_user_queue_pause(&db);
        write_setting(&db, UNREACHABLE_JOB_KEY, Some(job_id));
    } // dropped before the emits below: the tray listener re-locks ctx.db on this thread
    let stop = UnreachableStop {
        host: host.clone(),
        step: step.to_string(),
    };
    *ctx.converter.unreachable_stop.lock().unwrap() = Some(stop.clone());
    ctx.events.emit_t("queue-paused-unreachable", &stop);
    ctx.events.emit_t(
        "menu-bar-update",
        MenuBarUpdate {
            status: final_run_status(true).to_string(),
            percent: None,
            file_name: None,
            eta_seconds: None,
            queue_count: None,
            fps: None,
        },
    );
    record_job_error(
        ctx,
        job_id,
        file_name,
        &error.message(),
        crate::failure_class::FailureClass::Unreachable,
    );
}

/// Sends a finished file's per-file notification, as the notification settings allow.
fn notify_file_finished(ctx: &Ctx, is_error: bool, body: &str) {
    let (notify_per_file, errors_only) = {
        let db = ctx.db.lock().unwrap();
        let get = |k: &str, default: bool| -> bool {
            db.query_row("SELECT value FROM settings WHERE key=?1", params![k], |r| {
                r.get::<_, String>(0)
            })
            .map(|v| v == "true")
            .unwrap_or(default)
        };
        (
            get("notifications_per_file", true),
            get("notifications_errors_only", false),
        )
    };
    if notify_per_file && (is_error || !errors_only) {
        ctx.events.notify("ConvertBar", body);
    }
}

/// Pauses the queue after this job if the one-shot flag is armed, consuming it so the next
/// queued job does not also pause. True means the caller stops the pass.
fn pause_if_armed(ctx: &Ctx) -> bool {
    if !take_pause_after_current(&ctx.converter) {
        return false;
    }
    set_queue_paused(&ctx.db.lock().unwrap(), true);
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
    true
}

/// Whether skip-by-source-media is on and the staged copy already meets the target, by the
/// same decision as a local add. Any uncertainty (no metadata, a failed probe) encodes.
fn already_at_target(ctx: &Ctx, handbrake_path: &str, job: &JobInfo, staged: &str) -> bool {
    let on = read_setting_opt(&ctx.db.lock().unwrap(), "skip_by_source_media");
    if on.as_deref() != Some("true") {
        return false;
    }
    let Ok(target) = crate::handbrake::cached_preset_metadata(ctx, handbrake_path, &job.preset)
    else {
        return false;
    };
    let Some(media) = crate::probe::probe_source(handbrake_path, staged) else {
        return false;
    };
    crate::media_skip::should_skip_by_media(
        &media.codec,
        media.height,
        &target.codec,
        crate::media_skip::target_height_from_resolution(&target.resolution),
    )
}

/// How a job that finished without an encode in this turn is booked.
struct Booking<'a> {
    status: &'a str,
    kept_file: &'a str,
    converted_size: Option<i64>,
    space_saved: i64,
    skip_reason: Option<&'a str>,
}

/// Already at the target: `skipped`, the original kept, no converted size, nothing saved.
const ALREADY_AT_TARGET: Booking<'static> = Booking {
    status: "skipped",
    kept_file: "original",
    converted_size: None,
    space_saved: 0,
    skip_reason: Some("already_at_target"),
};

/// Books a job that finished without an encode in this turn, emits as the encode path does, and
/// fires its post-convert hook. Only a row still running is booked; false means a Cancel got
/// there first, and nothing is emitted.
fn book_without_encode(ctx: &Ctx, job_id: &str, b: &Booking) -> bool {
    {
        let db = ctx.db.lock().unwrap();
        let booked = db.execute(
            "UPDATE jobs SET status = ?2, kept_file = ?3, converted_size = ?4, space_saved = ?5, \
             skip_reason = ?6, completed_at = ?7 WHERE id = ?1 AND status IN ('encoding', 'paused')",
            params![
                job_id,
                b.status,
                b.kept_file,
                b.converted_size,
                b.space_saved,
                b.skip_reason,
                chrono::Utc::now().to_rfc3339()
            ],
        );
        if matches!(booked, Ok(0)) {
            return false;
        }
    } // dropped before the emits: the tray listener re-locks ctx.db on this thread
    ctx.events.emit_t(
        "job-completed",
        serde_json::json!({
            "job_id": job_id,
            "status": b.status,
            "kept_file": b.kept_file,
            "space_saved": b.space_saved,
        }),
    );
    ctx.events.emit_t(
        "job-status-changed",
        serde_json::json!({ "job_id": job_id, "status": b.status }),
    );
    crate::hooks::fire_post_convert(ctx, job_id);
    true
}

/// ADR 0003's decided edge: a new-name job re-queued after an outage, whose source is now
/// definitely gone and whose output name is present on the host, was finished by the finalize
/// that the connection dropped after — it published the result and deleted the original. Returns
/// the published file's stat. Consumes the re-queue marker. An in-place job never qualifies: its
/// output path is its source path, which is gone.
fn published_before_outage(
    ctx: &Ctx,
    setup: &crate::remote::RemoteSetup,
    host: &str,
    job: &JobInfo,
) -> Result<Option<crate::remote::RemoteStat>, crate::remote::RemoteError> {
    let marked = {
        let db = ctx.db.lock().unwrap();
        let marked = read_setting_opt(&db, REQUEUED_AFTER_OUTAGE_KEY).as_deref() == Some(&job.id);
        if marked {
            write_setting(&db, REQUEUED_AFTER_OUTAGE_KEY, None);
        }
        marked
    };
    if !marked {
        return Ok(None);
    }
    match crate::remote::probe_source(setup, host, &job.output_path, "stat")? {
        crate::remote::SourceState::Present(stat) => Ok(Some(stat)),
        _ => Ok(None),
    }
}

/// The remote phase shown on the encoding row: "Pulling…", "Pushing…", "Verifying…", or `None`
/// while HandBrake reports its own progress. Never called under the `ctx.db` lock.
fn emit_phase(ctx: &Ctx, job_id: &str, phase: Option<&str>) {
    ctx.events.emit_t(
        "job-phase",
        serde_json::json!({ "job_id": job_id, "phase": phase }),
    );
}

/// Runs a started transfer as the job's current child, so Pause stops it and Cancel kills it, and
/// waits for it. `Ok(None)`: a cancel or a shutdown killed it, and the caller must not book.
fn run_transfer(
    ctx: &Ctx,
    job_id: &str,
    (mut child, transfer): (Child, crate::remote::Transfer),
) -> Result<Option<()>, crate::remote::RemoteError> {
    let stderr_tail = child
        .stderr
        .take()
        .map(|s| std::thread::spawn(move || read_bounded_tail(s)));
    *ctx.converter.current_pid.lock().unwrap() = Some(child.id());
    *ctx.converter.current_child.lock().unwrap() = Some(child);
    // The same spawn→store window as HandBrake's: a quit that armed shutdown in between found no
    // child to kill.
    if ctx.converter.is_shutting_down() {
        kill_active_child(&ctx.converter);
    }
    let status = wait_for_active_child(&ctx.converter);
    *ctx.converter.current_pid.lock().unwrap() = None;
    *ctx.converter.current_child.lock().unwrap() = None;
    let stderr = stderr_tail.and_then(|t| t.join().ok()).unwrap_or_default();
    // Cancel books the row `error` before it kills; a shutdown leaves it for recovery.
    let killed_by_us = ctx.converter.is_shutting_down()
        || ctx
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT status FROM jobs WHERE id = ?1",
                params![job_id],
                |r| r.get::<_, String>(0),
            )
            .is_ok_and(|s| s == "error");
    transfer.finish(status, &stderr, killed_by_us)
}

/// How a remote job's pull ended, when it did not deliver a staged copy.
enum PullFailure {
    /// Definitely gone on the host: today's quiet "no longer exists".
    Gone,
    Failed(crate::remote::RemoteError),
    /// Killed by a cancel or a shutdown, which own the booking.
    Killed,
}

/// Tests for the source on the host, takes the pull baseline, streams it into staging, and
/// re-stats it. Returns the staged path and the baseline. A failure of a job a Cancel has
/// already booked is that Cancel's: an error or outage booking over it would replace "Cancelled
/// by user", and an outage booking would have the next Start take the cancelled job back.
fn pull_source(
    ctx: &Ctx,
    setup: &crate::remote::RemoteSetup,
    host: &str,
    job: &JobInfo,
    place: &std::path::Path,
) -> Result<(std::path::PathBuf, crate::remote::RemoteStat), PullFailure> {
    match pull_source_steps(ctx, setup, host, job, place) {
        Err(PullFailure::Gone | PullFailure::Failed(_)) if !job_still_running(ctx, &job.id) => {
            Err(PullFailure::Killed)
        }
        other => other,
    }
}

fn pull_source_steps(
    ctx: &Ctx,
    setup: &crate::remote::RemoteSetup,
    host: &str,
    job: &JobInfo,
    place: &std::path::Path,
) -> Result<(std::path::PathBuf, crate::remote::RemoteStat), PullFailure> {
    use crate::remote::{RemoteError, SourceState};
    // The roots bound what ConvertBar may replace or delete (ADR 0002), and they may have changed
    // since the job was queued. Nothing is pulled for a job that would finalize outside them.
    for path in [&job.source_path, &job.output_path] {
        crate::remote::check_named_path(setup, host, path)
            .map_err(|m| PullFailure::Failed(RemoteError::Failed(m)))?;
    }
    // Resolved on the host too, as at add time: a directory on the way that has since become a
    // symlink would have finalize replace or delete through it. The output always sits beside
    // the source, so the source's directory covers both.
    if let Some(dir) = std::path::Path::new(&job.source_path).parent() {
        crate::remote::inspect_paths(setup, host, &[dir.to_string_lossy().into_owned()])
            .map_err(PullFailure::Failed)?;
    }
    let baseline = match crate::remote::probe_source(setup, host, &job.source_path, "stat") {
        Ok(SourceState::Present(stat)) => stat,
        Ok(SourceState::Missing) => return Err(PullFailure::Gone),
        Ok(SourceState::Unknown(m)) => return Err(PullFailure::Failed(RemoteError::Failed(m))),
        Err(e) => return Err(PullFailure::Failed(e)),
    };
    // A Cancel during the stat had no child to kill: it only booked the row.
    if !job_still_running(ctx, &job.id) {
        return Err(PullFailure::Killed);
    }
    let staged = crate::remote::staged_source(place, &job.source_path);
    let started = crate::remote::start_pull(setup, host, &job.source_path, &staged)
        .map_err(PullFailure::Failed)?;
    match run_transfer(ctx, &job.id, started) {
        Ok(Some(())) => {}
        Ok(None) => return Err(PullFailure::Killed),
        Err(e) => return Err(PullFailure::Failed(e)),
    }
    let local_size = std::fs::metadata(&staged).map(|m| m.len() as i64).ok();
    if local_size != Some(baseline.size) {
        return Err(PullFailure::Failed(RemoteError::Failed(format!(
            "The download from {host} was short ({} of {} bytes)",
            local_size.unwrap_or(0),
            baseline.size
        ))));
    }
    match crate::remote::probe_source(setup, host, &job.source_path, "stat") {
        Ok(SourceState::Present(after)) if after == baseline => Ok((staged, baseline)),
        Ok(_) => Err(PullFailure::Failed(RemoteError::Failed(format!(
            "{} changed on {host} while it was being pulled",
            job.source_path
        )))),
        Err(e) => Err(PullFailure::Failed(e)),
    }
}

/// How pushing and finalizing a remote result ended, when it did not publish.
enum PublishFailure {
    Failed(crate::remote::RemoteError),
    /// Killed by a cancel or a shutdown, which own the booking.
    Killed,
    /// An in-place result the mode turned `keep` before finalize: nothing was published, and the
    /// caller discards it as the local keep backstop does.
    KeepInPlace,
}

/// Pushes the result into the marked temp beside the target and finalizes it on the host.
/// Returns the stat of the file now at the output path.
#[allow(clippy::too_many_arguments)]
fn publish_result(
    ctx: &Ctx,
    setup: &crate::remote::RemoteSetup,
    host: &str,
    job: &JobInfo,
    result: &std::path::Path,
    result_size: i64,
    baseline: crate::remote::RemoteStat,
) -> Result<crate::remote::RemoteStat, PublishFailure> {
    use crate::remote::RemoteError;
    // HandBrake's exit and a Cancel can cross: never upload a result nobody wants any more.
    if !job_still_running(ctx, &job.id) {
        return Err(PublishFailure::Killed);
    }
    let remote_temp = crate::remote::remote_temp_path(&job.output_path);
    emit_phase(ctx, &job.id, Some("Pushing…"));
    let started = crate::remote::start_push(setup, host, result, &remote_temp)
        .map_err(PublishFailure::Failed)?;
    match run_transfer(ctx, &job.id, started) {
        Ok(Some(())) => {}
        Ok(None) => {
            crate::remote::remove_temp(setup, host, &remote_temp);
            return Err(PublishFailure::Killed);
        }
        Err(e) => {
            if !matches!(e, RemoteError::Unreachable { .. }) {
                crate::remote::remove_temp(setup, host, &remote_temp);
            }
            return Err(PublishFailure::Failed(e));
        }
    }
    emit_phase(ctx, &job.id, Some("Verifying…"));
    let sha = crate::remote::sha256_file(result).map_err(|e| {
        PublishFailure::Failed(RemoteError::Failed(format!(
            "Could not checksum the staged result: {e}"
        )))
    })?;
    let Some(cleanup_mode) = begin_finalize(ctx, &job.id, host) else {
        crate::remote::remove_temp(setup, host, &remote_temp);
        return Err(PublishFailure::Killed);
    };
    let in_place = job.output_path == job.source_path;
    if in_place && cleanup_mode == "keep" {
        crate::remote::remove_temp(setup, host, &remote_temp);
        return Err(PublishFailure::KeepInPlace);
    }
    let finalized = crate::remote::finalize(
        setup,
        host,
        &crate::remote::FinalizeRequest {
            source_path: &job.source_path,
            output_path: &job.output_path,
            remote_temp: &remote_temp,
            result_size,
            result_sha256: &sha,
            baseline,
            delete_original: cleanup_mode != "keep",
        },
    );
    // `finalizing_on` stays set until the turn ends (`RemoteTurn`): once the host's file is
    // replaced, a Cancel must not book the job before its done booking does.
    finalized.map_err(PublishFailure::Failed)
}

/// Whether the job's row is still running: neither booked by a Cancel nor anything else.
fn row_still_running(db: &rusqlite::Connection, job_id: &str) -> bool {
    db.query_row(
        "SELECT status FROM jobs WHERE id = ?1",
        params![job_id],
        |r| r.get::<_, String>(0),
    )
    .is_ok_and(|s| s == "encoding" || s == "paused")
}

fn job_still_running(ctx: &Ctx, job_id: &str) -> bool {
    row_still_running(&ctx.db.lock().unwrap(), job_id)
}

/// Finalize cannot be cancelled: a script already past its last line has replaced or deleted a
/// file on the host. So it starts only while the job is still running, decided under the lock a
/// Cancel books under, and from then on Cancel is refused until it ends. Returns the cleanup mode
/// read under that same lock: the push before it can take many minutes, and a switch to `keep`
/// during it must still keep the original (the in-place rule's re-read at the cleanup decision).
fn begin_finalize(ctx: &Ctx, job_id: &str, host: &str) -> Option<String> {
    let db = ctx.db.lock().unwrap();
    if !row_still_running(&db, job_id) {
        return None;
    }
    *ctx.converter.finalizing_on.lock().unwrap() = Some(host.to_string());
    Some(get_cleanup_mode(&db))
}

/// Stamps a condemned row's identity. A remote job's is its pull baseline: a stat of the staged
/// copy would carry the pull time as its mtime and never match the file on the host.
fn condemn_identity(
    ctx: &Ctx,
    job: &JobInfo,
    baseline: Option<crate::remote::RemoteStat>,
    source_path: &str,
) {
    match baseline {
        Some(stat) => {
            let db = ctx.db.lock().unwrap();
            let _ = db.execute(
                "UPDATE jobs SET source_size = ?2, source_mtime = ?3 WHERE id = ?1",
                params![job.id, stat.size, stat.mtime_ms],
            );
        }
        None => record_condemned_identity(&ctx.db, &job.id, source_path),
    }
}

/// Atomically claims the right to run the queue. Returns false when the queue is already
/// running or an update install holds the interlock.
///
/// `#[must_use]`: a discarded `true` is a CLAIMED, leaked slot — `is_running` stays set with no
/// queue thread behind it and every future start is refused for the life of the process. Poison-tolerant: if a prior queue thread
/// panicked while briefly holding this lock, recover the flag rather than propagating the
/// poison and permanently wedging starts.
#[must_use]
pub fn claim_queue_slot(converter: &ConverterState) -> bool {
    let mut running = converter
        .is_running
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    // Checked before the interlock, and separately from it: a refusal because the queue is
    // already running means somebody wanted work done and was turned away, so the running queue
    // has to re-check before it exits (see `work_arrived_while_busy`). A refusal because an
    // install holds the interlock is NOT that — it must not set the flag.
    if *running {
        converter
            .work_arrived_while_busy
            .store(true, std::sync::atomic::Ordering::SeqCst);
        return false;
    }
    if converter
        .installing
        .load(std::sync::atomic::Ordering::SeqCst)
    {
        return false;
    }
    *running = true;
    true
}

/// Releases the queue slot, but only if no start was refused while we were deciding to.
///
/// This is the same critical section `claim_queue_slot` uses, and that is the whole point: the
/// consume-then-release pair must be ATOMIC against a refusal. A refusal landing between an
/// ordinary flag read and `RunningGuard`'s drop would set a flag nobody will ever read for this
/// run and be refused into a run that is already over — restoring, in miniature, exactly the
/// stranding this machinery exists to prevent.
///
/// Returns true when the slot was released (the caller must stop and MUST disarm its
/// `RunningGuard`), false when a refusal was seen, in which case `is_running` stays claimed and
/// the caller decides again. Takes no other lock — in particular not `ctx.db` — so it adds no
/// lock ordering edge to the one CLAUDE.md warns about.
///
/// A blocked release READS the flag and deliberately leaves it SET, rather than consuming it.
/// Consuming here would force the caller to loop on the flag alone — the one thing
/// `work_arrived_while_busy` exists to forbid — and an empty pass is not free: it re-enters
/// `fire_queue_drained`, which re-dispatches a pinned mechanism's whole backlog at up to 300s a
/// batch. A hook whose side effect starts the queue would then refuse itself into a livelock.
/// Left set, the refusal is settled by the caller's ordinary DB-backed check.
///
/// The plain `load` is as atomic as a swap here: `claim_queue_slot` sets the flag while holding
/// this same mutex, so a refusal either happened before we took the lock (we see the flag) or
/// happens after we drop it (by which point `is_running` is false, so it is not a refusal at all
/// — the claim succeeds and starts a fresh queue thread).
fn release_queue_slot_unless_work_arrived(converter: &ConverterState) -> bool {
    let mut running = converter
        .is_running
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if converter
        .work_arrived_while_busy
        .load(std::sync::atomic::Ordering::SeqCst)
    {
        return false; // keep the slot; the caller settles the refusal against the DB
    }
    *running = false;
    true
}

/// Starts queue processing in a new background thread.
/// Sets `is_running` to true atomically before spawning.
pub fn run_queue(ctx: Arc<Ctx>) {
    if !claim_queue_slot(&ctx.converter) {
        return;
    }
    spawn_queue_thread(ctx);
}

/// Spawns the queue thread for a slot the CALLER has already claimed. Split out of `run_queue`
/// for `control::start_queue`, which must claim before it touches the persisted pause and would
/// otherwise have to re-implement the claim (and, historically, got the refusal semantics
/// subtly different — see BUG 1). `claim_queue_slot` stays the one place that decides what a
/// refusal means.
///
/// The caller must hold the slot: `process_queue`'s `RunningGuard` releases it, so calling this
/// without a claim clears an `is_running` that belongs to somebody else. `pub(crate)` for exactly
/// that reason — the obligation stays inside this crate, where `control` is the only other
/// caller, instead of being exported to the heads, where a well-meaning "just start the queue"
/// call would silently run two queue threads.
pub(crate) fn spawn_queue_thread(ctx: Arc<Ctx>) {
    std::thread::spawn(move || {
        process_queue(&ctx);
    });
}

/// Waits for the active child process to exit, polling with `try_wait` so the
/// `current_child` lock is released between checks. This lets `cancel_conversion`
/// acquire the lock and kill the process instead of deadlocking against a lock held
/// for the entire blocking `wait()`. Progress is reported by the separate stdout
/// thread, so the poll interval is invisible to the user.
fn wait_for_active_child(converter: &ConverterState) -> std::io::Result<std::process::ExitStatus> {
    loop {
        {
            let mut child_guard = converter.current_child.lock().unwrap();
            match child_guard.as_mut() {
                Some(child) => {
                    if let Some(status) = child.try_wait()? {
                        return Ok(status);
                    }
                    // None: still running — release the lock and poll again
                }
                None => {
                    // Child was already taken (e.g. by cancel), treat as failure
                    return Err(std::io::Error::other("Process handle missing"));
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

fn format_bytes_short(bytes: i64) -> String {
    let abs = bytes.unsigned_abs();
    if abs >= 1_073_741_824 {
        format!("{:.1}GB", abs as f64 / 1_073_741_824.0)
    } else if abs >= 1_048_576 {
        format!("{:.0}MB", abs as f64 / 1_048_576.0)
    } else if abs >= 1024 {
        format!("{:.0}KB", abs as f64 / 1024.0)
    } else {
        format!("{}B", abs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispose::RecordingDisposer;
    use crate::events::TestSink;

    // --- process_queue integration harness (Ctx + recording sink/disposer, in-memory DB) ---

    fn test_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        crate::db::init_db(&conn).unwrap();
        // Notifications are recorded by TestSink regardless, but most tests don't care about
        // them — disable so assertions on job-status-changed/menu-bar-update aren't a distraction.
        conn.execute(
            "UPDATE settings SET value = 'false'
             WHERE key IN ('notifications_per_file', 'notifications_queue_done')",
            [],
        )
        .unwrap();
        conn
    }

    fn test_ctx(conn: Connection) -> (Arc<Ctx>, Arc<TestSink>, Arc<RecordingDisposer>) {
        test_ctx_with_locator(conn, Arc::new(crate::handbrake::PanickingLocator))
    }

    /// `test_ctx` for tests that actually reach HandBrake resolution and must therefore say
    /// which world they are in, rather than inheriting whatever the host has installed.
    fn test_ctx_with_locator(
        conn: Connection,
        locator: Arc<dyn crate::handbrake::HandbrakeLocator>,
    ) -> (Arc<Ctx>, Arc<TestSink>, Arc<RecordingDisposer>) {
        let sink = Arc::new(TestSink::default());
        let disposer = Arc::new(RecordingDisposer::default());
        let ctx = Ctx::new(
            conn,
            sink.clone(),
            disposer.clone(),
            locator,
            crate::hooks::HookSetup {
                runner: Arc::new(crate::hooks::RecordingHookRunner::default()),
                allow_stored_command: true,
            },
        );
        (ctx, sink, disposer)
    }

    /// `test_ctx` with a caller-supplied disposer, for tests about what process_queue does
    /// when the Trash primitive itself fails rather than succeeding silently.
    fn test_ctx_with_disposer(
        conn: Connection,
        disposer: Arc<dyn crate::dispose::FileDisposer>,
    ) -> (Arc<Ctx>, Arc<TestSink>) {
        let sink = Arc::new(TestSink::default());
        let ctx = Ctx::new(
            conn,
            sink.clone(),
            disposer,
            Arc::new(crate::handbrake::PanickingLocator),
            crate::hooks::HookSetup {
                runner: Arc::new(crate::hooks::RecordingHookRunner::default()),
                allow_stored_command: true,
            },
        );
        (ctx, sink)
    }

    /// Like `test_ctx`, but also hands back the recording hook runner so a test can assert on
    /// what was sent. Use this for any test that configures a hook.
    fn test_ctx_hooks(
        conn: Connection,
    ) -> (
        Arc<Ctx>,
        Arc<TestSink>,
        Arc<RecordingDisposer>,
        Arc<crate::hooks::RecordingHookRunner>,
    ) {
        test_ctx_hooks_with_policy(conn, true)
    }

    /// `allow_stored_command` false reproduces the server head's policy, where the
    /// post_convert_command settings ROW must be ignored entirely.
    fn test_ctx_hooks_with_policy(
        conn: Connection,
        allow_stored_command: bool,
    ) -> (
        Arc<Ctx>,
        Arc<TestSink>,
        Arc<RecordingDisposer>,
        Arc<crate::hooks::RecordingHookRunner>,
    ) {
        let sink = Arc::new(TestSink::default());
        let disposer = Arc::new(RecordingDisposer::default());
        let runner = Arc::new(crate::hooks::RecordingHookRunner::default());
        let ctx = Ctx::new(
            conn,
            sink.clone(),
            disposer.clone(),
            Arc::new(crate::handbrake::AbsentLocator),
            crate::hooks::HookSetup {
                runner: runner.clone(),
                allow_stored_command,
            },
        );
        (ctx, sink, disposer, runner)
    }

    /// For tests that need a FailingHookRunner or a bespoke probe instead of the recorder.
    fn test_ctx_with_hook_runner(
        conn: Connection,
        runner: Arc<dyn crate::hooks::HookRunner>,
    ) -> (Arc<Ctx>, Arc<TestSink>, Arc<RecordingDisposer>) {
        let sink = Arc::new(TestSink::default());
        let disposer = Arc::new(RecordingDisposer::default());
        let ctx = Ctx::new(
            conn,
            sink.clone(),
            disposer.clone(),
            Arc::new(crate::handbrake::AbsentLocator),
            crate::hooks::HookSetup {
                runner,
                allow_stored_command: true,
            },
        );
        (ctx, sink, disposer)
    }

    /// Reads a settings row back — the queue-drained watermark assertions use this.
    fn setting_value(db: &Arc<Mutex<Connection>>, key: &str) -> String {
        db.lock()
            .unwrap()
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |r| r.get::<_, String>(0),
            )
            .unwrap_or_default()
    }

    fn saved_of(db: &Arc<Mutex<Connection>>, id: &str) -> Option<i64> {
        db.lock()
            .unwrap()
            .query_row(
                "SELECT space_saved FROM jobs WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn set_setting(db: &Arc<Mutex<Connection>>, key: &str, value: &str) {
        db.lock()
            .unwrap()
            .execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
                params![key, value],
            )
            .unwrap();
    }

    fn queue_job(db: &Arc<Mutex<Connection>>, id: &str, source: &str, output: &str, size: i64) {
        db.lock()
            .unwrap()
            .execute(
                "INSERT INTO jobs (id, source_path, output_path, preset, status,
                                   original_size, queue_order, created_at)
                 VALUES (?1, ?2, ?3,
                         (SELECT value FROM settings WHERE key = 'preset'),
                         'queued', ?4, 0, '2020-01-01T00:00:00Z')",
                params![id, source, output, size],
            )
            .unwrap();
    }

    /// A real (tiny) file on disk to point a job's source at. process_queue stats the source
    /// before spawning, so a fixture naming a path that was never created stops at the
    /// vanished-source gate instead of exercising the behavior under test.
    fn real_source(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, b"0123456789").unwrap();
        p
    }

    fn job_row(db: &Arc<Mutex<Connection>>, id: &str) -> (String, Option<String>) {
        db.lock()
            .unwrap()
            .query_row(
                "SELECT status, error_message FROM jobs WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    }

    fn job_exists(db: &Arc<Mutex<Connection>>, id: &str) -> bool {
        db.lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM jobs WHERE id = ?1",
                params![id],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
            > 0
    }

    #[test]
    fn source_is_readable_reports_a_readable_file() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("clip.mkv");
        std::fs::write(&f, b"data").unwrap();
        assert!(source_is_readable(f.to_str().unwrap()));
    }

    #[test]
    fn source_is_readable_fails_safe_on_a_missing_path() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("gone.mkv");
        assert!(
            !source_is_readable(missing.to_str().unwrap()),
            "an unopenable path must report false, which routes to Environment — never destructive"
        );
    }

    #[test]
    fn source_is_readable_reports_false_for_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            !source_is_readable(dir.path().to_str().unwrap()),
            "a directory cannot be read as a file; failing safe is correct"
        );
    }

    // A zero-byte file IS openable — readability is about access, not content. The
    // classifier, not this probe, decides the file is garbage.
    #[test]
    fn source_is_readable_reports_true_for_an_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("empty.mkv");
        std::fs::write(&f, b"").unwrap();
        assert!(source_is_readable(f.to_str().unwrap()));
    }

    #[cfg(unix)]
    #[test]
    fn source_is_readable_reports_false_without_read_permission() {
        use std::os::unix::fs::PermissionsExt;
        // Root bypasses mode bits entirely, so this assertion is meaningless as uid 0
        // (rootful docker / `act`). GitHub's ubuntu runner is non-root, so PR CI runs it.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("locked.mkv");
        std::fs::write(&f, b"data").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o000)).unwrap();
        let readable = source_is_readable(f.to_str().unwrap());
        // Restore so tempdir cleanup works regardless of the assertion outcome.
        let _ = std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644));
        assert!(
            !readable,
            "an unreadable healthy file must never be credited as readable"
        );
    }

    fn class_of(db: &Arc<Mutex<Connection>>, id: &str) -> Option<String> {
        db.lock()
            .unwrap()
            .query_row(
                "SELECT failure_class FROM jobs WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn record_job_error_persists_the_failure_class() {
        let (ctx, _sink, _disposer) = test_ctx(test_conn());
        queue_job(&ctx.db, "j1", "/src.mkv", "/out.mp4", 1000);
        record_job_error(
            &ctx,
            "j1",
            "src.mkv",
            "Conversion failed",
            crate::failure_class::FailureClass::BadSource,
        );
        assert_eq!(class_of(&ctx.db, "j1").as_deref(), Some("bad_source"));
    }

    #[test]
    fn record_job_error_quiet_persists_environment_for_a_vanished_source() {
        let (ctx, _sink, _disposer) = test_ctx(test_conn());
        queue_job(&ctx.db, "j2", "/gone.mkv", "/out.mp4", 1000);
        record_job_error_quiet(
            &ctx,
            "j2",
            "Source file no longer exists",
            crate::failure_class::FailureClass::Environment,
        );
        assert_eq!(
            class_of(&ctx.db, "j2").as_deref(),
            Some("environment"),
            "a file that vanished is never the user's corrupt-download problem"
        );
    }

    #[test]
    fn a_queued_job_fails_as_environment_when_handbrake_is_missing() {
        // process_queue resolves HandBrake per job. Absent, the job must be recorded as an
        // Environment failure and the queue must move on — not hang, not retry forever, and not be
        // mistaken for a bad source file. Before the locator seam this arm was unreachable in tests,
        // because "HandBrake is not installed" could not be expressed.
        let (ctx, _sink, _disposer) =
            test_ctx_with_locator(test_conn(), Arc::new(crate::handbrake::AbsentLocator));

        let dir = tempfile::tempdir().unwrap();
        // A real file: the vanished-source gate runs first and would otherwise claim this job.
        let src = real_source(dir.path(), "in.mp4");
        queue_job(
            &ctx.db,
            "j1",
            src.to_str().unwrap(),
            "/nowhere/out.mp4",
            1000,
        );

        process_queue(&ctx);

        let (status, msg) = job_row(&ctx.db, "j1");
        assert_eq!(status, "error");
        assert!(
            msg.clone()
                .unwrap_or_default()
                .contains(crate::handbrake::HANDBRAKE_NOT_FOUND),
            "the failure must name the missing binary, not blame the source file — got {msg:?}"
        );
        assert_eq!(class_of(&ctx.db, "j1").as_deref(), Some("environment"));
    }

    #[test]
    fn spawn_failure_surfaces_like_every_other_error() {
        // A configured handbrake_path that exists but is not executable makes
        // Command::spawn fail. That branch must behave like all other failures:
        // job-status-changed fires (so the UI row updates) and the run ends with
        // the tray in "error", not a clean "idle" that hides every job failing.
        let (ctx, sink, _disposer) = test_ctx(test_conn());

        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("not-a-binary.txt");
        std::fs::write(&fake, "plain text").unwrap();
        set_setting(&ctx.db, "handbrake_path", fake.to_str().unwrap());
        let src = real_source(dir.path(), "in.mp4");
        queue_job(
            &ctx.db,
            "j1",
            src.to_str().unwrap(),
            "/nowhere/out.mp4",
            1000,
        );

        process_queue(&ctx);

        let (status, msg) = job_row(&ctx.db, "j1");
        assert_eq!(status, "error");
        assert!(msg.unwrap().contains("Failed to start HandBrakeCLI"));
        assert_eq!(
            class_of(&ctx.db, "j1").as_deref(),
            Some("environment"),
            "a spawn failure is an environment problem, never a bad-source verdict — \
             purge must not treat every queued file as clearable just because HandBrakeCLI \
             couldn't launch"
        );
        assert!(
            sink.payloads("job-status-changed")
                .iter()
                .any(|p| p["status"] == "error"),
            "spawn failure must emit job-status-changed like other failure paths"
        );
        let final_update = sink.payloads("menu-bar-update").last().cloned().unwrap();
        assert!(
            final_update["status"] == "error",
            "a run where the only job failed must end 'error', got: {final_update}"
        );
    }

    #[test]
    fn claim_failure_records_environment_not_bad_source() {
        // A conditional trigger makes claim_job's UPDATE ... SET status='encoding' fail while
        // leaving record_job_error's UPDATE ... SET status='error' untouched — the only way to
        // exercise ClaimOutcome::Failed without a real concurrent DB error. Without this test,
        // someone changing that call site's failure class to BadSource would pass the whole
        // suite, and a transient DB error would route a healthy file into the purge list.
        let (ctx, _sink, _disposer) = test_ctx(test_conn());

        ctx.db
            .lock()
            .unwrap()
            .execute(
                "CREATE TRIGGER block_encoding_claim BEFORE UPDATE ON jobs \
                 WHEN NEW.status = 'encoding' \
                 BEGIN SELECT RAISE(ABORT, 'boom'); END",
                [],
            )
            .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let script = fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        let src = real_source(dir.path(), "in.mp4");
        queue_job(
            &ctx.db,
            "j1",
            src.to_str().unwrap(),
            "/nowhere/out.mp4",
            1000,
        );

        process_queue(&ctx);

        let (status, msg) = job_row(&ctx.db, "j1");
        assert_eq!(status, "error");
        assert!(msg.unwrap().contains("Failed to claim job"));
        assert_eq!(
            class_of(&ctx.db, "j1").as_deref(),
            Some("environment"),
            "a DB error while claiming the job is an environment problem, not a verdict on \
             the source file"
        );
    }

    #[test]
    fn low_disk_threshold_pauses_before_spawning_and_leaves_the_job_queued() {
        // An absurd threshold makes required-free exceed any real disk, so the gate always trips —
        // deterministic regardless of the test machine's free space.
        let (ctx, sink, _disposer) = test_ctx(test_conn());

        let dir = tempfile::tempdir().unwrap();
        // A real fake HandBrake IS configured: if the gate failed to stop the run, the job would be
        // spawned and end 'error' (empty output). Staying 'queued' proves the gate blocked the spawn.
        let script = fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        set_setting(&ctx.db, "low_disk_min_gb", "1000000000"); // 1e9 GB
        let out = dir.path().join("out.mp4");
        let src = real_source(dir.path(), "a.mp4");
        queue_job(
            &ctx.db,
            "j1",
            src.to_str().unwrap(),
            out.to_str().unwrap(),
            1000,
        );

        *ctx.converter.is_running.lock().unwrap() = true;
        process_queue(&ctx);

        let (status, _msg) = job_row(&ctx.db, "j1");
        assert_eq!(
            status, "queued",
            "a low-disk pause leaves the job queued, never encoding/error"
        );
        assert!(
            !out.exists(),
            "the encode must never start, so no output is written"
        );
        let paused_events = sink.payloads("queue-paused-low-disk");
        assert_eq!(
            paused_events.len(),
            1,
            "exactly one low-disk pause event fires"
        );
        // Assert the actual payload VALUES, not just the presence of the key: an available/required
        // swap or the wrong path would still contain "required_bytes" but mislead the UI.
        let v = &paused_events[0];
        let available = v["available_bytes"]
            .as_u64()
            .expect("available_bytes is a number");
        let required = v["required_bytes"]
            .as_u64()
            .expect("required_bytes is a number");
        assert!(
            available < required,
            "a pause only fires on a shortfall: available ({available}) must be < required ({required})"
        );
        assert_eq!(
            v["path"].as_str(),
            out.to_str(),
            "the pause event names the job's output path so the UI can point the user at it"
        );
        assert!(
            sink.payloads("job-status-changed")
                .iter()
                .all(|p| p["status"] != "encoding"),
            "the job must never transition to encoding"
        );
        assert!(
            !*ctx.converter.is_running.lock().unwrap(),
            "the queue thread must have stopped"
        );
    }

    #[test]
    fn low_disk_check_is_skipped_when_threshold_is_zero() {
        // Threshold 0 = disabled: the gate is a no-op and the job runs through to the encode stage.
        let (ctx, _sink, _disposer) = test_ctx(test_conn());

        let dir = tempfile::tempdir().unwrap();
        let script = fake_handbrake_script(dir.path()); // exits 0, writes nothing -> empty-output error
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        set_setting(&ctx.db, "low_disk_min_gb", "0");
        let out = dir.path().join("out.mp4");
        // i64::MAX source: a wrongly-running gate would saturate the requirement to ~u64::MAX and
        // trip (job stays 'queued'), so reaching the encode/error outcome proves the gate was
        // genuinely skipped, not that it ran and happened to pass on a tiny source.
        let src = real_source(dir.path(), "a.mp4");
        queue_job(
            &ctx.db,
            "j1",
            src.to_str().unwrap(),
            out.to_str().unwrap(),
            i64::MAX,
        );

        process_queue(&ctx);

        let (status, msg) = job_row(&ctx.db, "j1");
        assert_eq!(
            status, "error",
            "with the check disabled, the job is processed, not held 'queued'"
        );
        assert!(
            msg.unwrap().contains("empty output file"),
            "the job reached the encode stage (fake HandBrake produced no output)"
        );
    }

    // Unix-only: this exercises fail-open when statvfs ERRORS for a missing path. On Windows,
    // GetDiskFreeSpaceEx resolves a missing subdir to the volume root and returns Some, so the
    // job would (correctly) be gated by the absurd threshold instead. The universal fail-open
    // path (a None parent) is covered by `destination_available_bytes_resolves_or_fails_open`.
    #[cfg(unix)]
    #[test]
    fn low_disk_check_fails_open_when_destination_is_unstattable() {
        // A configured threshold must NOT block a job whose destination free space can't be
        // read (nonexistent parent dir -> fs4::available_space errs -> None). Fail open: the
        // encode proceeds rather than the queue wedging on an unreadable volume.
        let (ctx, sink, _disposer) = test_ctx(test_conn());

        let dir = tempfile::tempdir().unwrap();
        let script = fake_handbrake_script(dir.path()); // exits 0, writes nothing -> empty-output error
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        // Absurd threshold: ANY real stat result would trip the gate (job stays 'queued'), so
        // reaching the encode/error outcome below proves a genuine None (fail open), not that
        // some other disk's ample free space slipped through.
        set_setting(&ctx.db, "low_disk_min_gb", "1000000000"); // 1e9 GB
                                                               // Output under a parent directory that does not exist -> available-space query fails -> None.
        let src = real_source(dir.path(), "a.mp4");
        queue_job(
            &ctx.db,
            "j1",
            src.to_str().unwrap(),
            "/no-such-dir-xyz/out.mp4",
            1000,
        );

        process_queue(&ctx);

        let (status, msg) = job_row(&ctx.db, "j1");
        assert_eq!(
            status, "error",
            "fail-open: the job runs to the encode stage, not held 'queued'"
        );
        assert!(
            msg.unwrap().contains("empty output file"),
            "the disabled/unreadable-disk gate let the encode proceed"
        );
        assert!(
            sink.payloads("queue-paused-low-disk").is_empty(),
            "no low-disk pause event fires when free space is unknown"
        );
    }

    #[test]
    fn low_disk_paused_job_is_resumable_after_the_threshold_is_lowered() {
        // Paused-for-disk jobs stay 'queued'; lowering the threshold (freeing space) and re-running
        // the queue must let them proceed — the "free up space, then Resume" contract.
        let (ctx, _sink, _disposer) = test_ctx(test_conn());
        let dir = tempfile::tempdir().unwrap();
        let script = fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        set_setting(&ctx.db, "low_disk_min_gb", "1000000000");
        let out = dir.path().join("out.mp4");
        let src = real_source(dir.path(), "a.mp4");
        queue_job(
            &ctx.db,
            "j1",
            src.to_str().unwrap(),
            out.to_str().unwrap(),
            1000,
        );

        process_queue(&ctx);
        assert_eq!(job_row(&ctx.db, "j1").0, "queued", "gate pauses the job");
        let pause = ctx
            .converter
            .low_disk_pause()
            .expect("the pause reason is persisted in backend state, not just emitted");
        assert_eq!(
            pause.path,
            out.to_str().unwrap(),
            "the persisted reason names the job's output path"
        );
        assert!(
            pause.available_bytes < pause.required_bytes,
            "the persisted reason reflects the shortfall"
        );

        // Free space (disable the gate) and run again: the job must now reach the encode stage.
        set_setting(&ctx.db, "low_disk_min_gb", "0");
        process_queue(&ctx);
        assert_eq!(
            job_row(&ctx.db, "j1").0,
            "error",
            "after resume the job runs (fake HB -> empty output)"
        );
        assert!(
            ctx.converter.low_disk_pause().is_none(),
            "a resumed run that gets past the gate must clear the stale pause reason"
        );
    }

    // A stand-in for HandBrakeCLI that logs to stderr, writes no output, and exits 0 —
    // the "successful" run that produces nothing, which D3 defines as a failure.
    fn fake_handbrake_script(dir: &std::path::Path) -> std::path::PathBuf {
        #[cfg(windows)]
        {
            let p = dir.join("hb.cmd");
            std::fs::write(&p, "@echo boom 1>&2\r\n@exit /b 0\r\n").unwrap();
            p
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            let p = dir.join("hb.sh");
            std::fs::write(&p, "#!/bin/sh\necho boom >&2\nexit 0\n").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        }
    }

    // A stand-in for HandBrakeCLI failing to scan the input: exits 2 (HandBrake's real
    // "bad input" code) with the exact diagnostic it emits when it can't parse a file —
    // "No title found." — a SOURCE_MARKERS hit in failure_class.rs. Writes no output, so
    // process_queue takes the generic failure arm (not the empty-output success guard).
    fn bad_source_fake_handbrake_script(dir: &std::path::Path) -> std::path::PathBuf {
        #[cfg(windows)]
        {
            let p = dir.join("hb-badsource.cmd");
            // Redirect BEFORE `echo` (see truncating_fake_handbrake_script's comment below):
            // cmd.exe strips the `1>&2` token but keeps the space in front of it, so
            // `echo No title found. 1>&2` would emit a trailing space after "found.".
            std::fs::write(
                &p,
                "@echo off\r\n>&2 echo No title found.\r\n@exit /b 2\r\n",
            )
            .unwrap();
            p
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            let p = dir.join("hb-badsource.sh");
            std::fs::write(&p, "#!/bin/sh\necho \"No title found.\" >&2\nexit 2\n").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        }
    }

    // A stand-in for a long-running encode: writes a partial output file (last CLI
    // arg, like HandBrakeCLI's -o), then blocks long past the test's timeouts.
    fn slow_fake_handbrake_script(dir: &std::path::Path) -> std::path::PathBuf {
        #[cfg(windows)]
        {
            let p = dir.join("hb-slow.cmd");
            // Block with a cmd-INTERNAL busy loop, not `ping`/`timeout`: a grandchild
            // would inherit our stdout/stderr pipe handles and keep them open after
            // the kill, blocking the queue thread's progress-drain join for ~30s
            // (real HandBrakeCLI spawns no grandchildren, so only this fake cares).
            std::fs::write(
                &p,
                "@echo off\r\n:loop\r\nif not \"%~2\"==\"\" (\r\nshift\r\ngoto loop\r\n)\r\necho partial> \"%~1\"\r\nfor /l %%i in (1,1,2000000000) do rem\r\n",
            )
            .unwrap();
            p
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            let p = dir.join("hb-slow.sh");
            std::fs::write(
                &p,
                "#!/bin/sh\nfor a; do out=\"$a\"; done\necho partial > \"$out\"\nexec sleep 30\n",
            )
            .unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        }
    }

    fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !cond() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for: {what}"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn quit_mid_encode_leaves_the_job_for_auto_resume() {
        // Quitting kills the active child (ExitRequested → kill_active_child). The
        // queue thread then observes the killed status — its error arm must NOT run:
        // deleting the partial, writing status='error' (which auto-resume ignores),
        // or firing a "failed" notification would make the job's fate depend on
        // whether the 100ms poll wakes before teardown finishes. The row stays
        // 'encoding' so the next launch resumes it.
        let (ctx, sink, _disposer) = test_ctx(test_conn());

        let dir = tempfile::tempdir().unwrap();
        let script = slow_fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        let output = dir.path().join("out.mp4");
        let src = real_source(dir.path(), "a.mp4");
        queue_job(
            &ctx.db,
            "j1",
            src.to_str().unwrap(),
            output.to_str().unwrap(),
            1000,
        );

        run_queue(ctx.clone());
        // The partial must exist BEFORE the kill, or the exists() assertion below
        // would pass vacuously against a file the script never got to write.
        wait_until(
            "the fake encode to be running with a partial on disk",
            || {
                job_row(&ctx.db, "j1").0 == "encoding"
                    && ctx.converter.current_child.lock().unwrap().is_some()
                    && output.exists()
            },
        );

        kill_active_child(&ctx.converter);
        wait_until("the queue thread to exit", || {
            !*ctx.converter.is_running.lock().unwrap()
        });

        let (status, msg) = job_row(&ctx.db, "j1");
        assert_eq!(
            status, "encoding",
            "quit must leave the job for auto-resume, not record it as failed (msg: {msg:?})"
        );
        assert!(
            output.exists(),
            "the partial output belongs to next-launch auto-resume cleanup, not the quit path"
        );
        assert!(
            sink.payloads("job-error").is_empty(),
            "no failure events/notifications may fire because the user quit: {:?}",
            sink.payloads("job-error")
        );
    }

    #[test]
    fn zero_byte_output_fails_with_diagnostics_and_the_queue_continues() {
        // Exit 0 with an empty/missing output must record an error carrying the
        // stderr tail (not a bare fixed string), and must not abort the run — the
        // next queued job still gets processed.
        let (ctx, sink, _disposer) = test_ctx(test_conn());

        let dir = tempfile::tempdir().unwrap();
        let script = fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        let out1 = dir.path().join("out1.mp4");
        let out2 = dir.path().join("out2.mp4");
        let src1 = real_source(dir.path(), "a.mp4");
        let src2 = real_source(dir.path(), "b.mp4");
        queue_job(
            &ctx.db,
            "j1",
            src1.to_str().unwrap(),
            out1.to_str().unwrap(),
            1000,
        );
        queue_job(
            &ctx.db,
            "j2",
            src2.to_str().unwrap(),
            out2.to_str().unwrap(),
            1000,
        );

        process_queue(&ctx);

        for id in ["j1", "j2"] {
            let (status, msg) = job_row(&ctx.db, id);
            assert_eq!(status, "error", "{id} must fail, exit 0 notwithstanding");
            let msg = msg.unwrap();
            assert!(
                msg.starts_with("Conversion produced an empty output file"),
                "{id}: {msg}"
            );
            assert!(
                msg.contains("boom"),
                "{id} must keep the stderr diagnostic, got: {msg}"
            );
            // Exit 0 with an undiagnostic stderr ("boom", no source/environment marker)
            // must classify as Unknown — never BadSource. Pins the empty-output call site
            // against a regression that hardcodes/misreasons a class here instead of
            // consulting classify().
            assert_eq!(
                class_of(&ctx.db, id).as_deref(),
                Some("unknown"),
                "{id}: an undiagnosable empty output must never be classified bad_source"
            );
        }
        assert!(
            !out1.exists() && !out2.exists(),
            "empty outputs are removed"
        );
        let final_update = sink.payloads("menu-bar-update").last().cloned().unwrap();
        assert!(final_update["status"] == "error");
    }

    /// A stand-in for HandBrakeCLI that writes a small non-empty output, emits a stderr tail
    /// claiming a large frame shortfall, and exits 0 — exactly what a truncated source
    /// produces in reality.
    fn truncating_fake_handbrake_script(dir: &std::path::Path) -> std::path::PathBuf {
        #[cfg(windows)]
        {
            let p = dir.join("hb-trunc.cmd");
            std::fs::write(
                &p,
                // The redirect must come BEFORE `echo`: cmd.exe strips the `1>&2` token but
                // keeps the space in front of it, so `echo ... expected 1>&2` would emit a
                // trailing space after "expected" and break the `strip_suffix(" expected")`
                // parse in parse_sync_line.
                "@echo off\r\n\
                 >&2 echo [00:00:01] sync: got 131 frames, 480 expected\r\n\
                 :loop\r\n\
                 if not \"%~2\"==\"\" (\r\n\
                 shift\r\n\
                 goto loop\r\n\
                 )\r\n\
                 echo data> \"%~1\"\r\n\
                 exit /b 0\r\n",
            )
            .unwrap();
            p
        }
        #[cfg(not(windows))]
        {
            let p = dir.join("hb-trunc.sh");
            std::fs::write(
                &p,
                "#!/bin/sh\n\
                 echo '[00:00:01] sync: got 131 frames, 480 expected' >&2\n\
                 for a; do out=\"$a\"; done\n\
                 printf data > \"$out\"\n\
                 exit 0\n",
            )
            .unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        }
    }

    // The data-loss regression test. Before this guard, HandBrake exiting 0 on a truncated
    // source made ConvertBar record 'done', compute an inflated space_saved, and — under the
    // DEFAULT cleanup_mode='trash' — send the user's ORIGINAL to the Trash.
    #[test]
    fn truncated_encode_errors_and_leaves_the_source_on_disk() {
        let (ctx, sink, _disposer) = test_ctx(test_conn());

        let dir = tempfile::tempdir().unwrap();
        let script = truncating_fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        set_setting(&ctx.db, "cleanup_mode", "trash");
        let source = real_source(dir.path(), "movie.mkv");
        let out = dir.path().join("movie.mp4");
        queue_job(
            &ctx.db,
            "j1",
            source.to_str().unwrap(),
            out.to_str().unwrap(),
            1000,
        );

        process_queue(&ctx);

        let (status, msg) = job_row(&ctx.db, "j1");
        assert_eq!(
            status, "error",
            "a truncated source is a failure, not a success"
        );
        assert!(
            msg.unwrap_or_default().contains("Source appears truncated"),
            "history must say WHY, not just that it failed"
        );
        assert_eq!(
            class_of(&ctx.db, "j1").as_deref(),
            Some("bad_source_truncated")
        );
        assert!(
            source.exists(),
            "THE POINT OF THIS FEATURE: the user's original must still be on disk"
        );
        assert!(!out.exists(), "the short partial output must be removed");
        let final_update = sink.payloads("menu-bar-update").last().cloned().unwrap();
        assert!(
            final_update["status"] == "error",
            "a run whose only job was truncated must end 'error', not a clean 'idle' that \
             hides the rejection — got: {final_update}"
        );
    }

    // For an in-place job output_path IS the source. Removing output_path here would delete
    // the original outright — the same defect class as the fixed auto-resume bug.
    #[test]
    fn truncated_in_place_encode_leaves_the_source_byte_identical() {
        let (ctx, _sink, _disposer) = test_ctx(test_conn());

        let dir = tempfile::tempdir().unwrap();
        let script = truncating_fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        set_setting(&ctx.db, "cleanup_mode", "trash");
        let source = real_source(dir.path(), "movie.mkv");
        let original_bytes = std::fs::read(&source).unwrap();
        // in-place: output_path == source_path
        let p = source.to_str().unwrap();
        queue_job(&ctx.db, "j1", p, p, 1000);

        process_queue(&ctx);

        assert_eq!(
            std::fs::read(&source).unwrap(),
            original_bytes,
            "an in-place truncated encode must leave the original untouched — not replaced \
             by the partial temp, and not deleted. Swapping encode_target for \
             job.output_path here destroys the user's file."
        );
        assert!(
            !in_place_temp_path(p).exists(),
            "only the temp is cleaned up"
        );
    }

    #[test]
    fn stderr_tail_window_holds_the_frame_marker_with_room_to_spare() {
        // Measured headroom from EOF: ~1.2 KB with x264, ~305 B with VideoToolbox — but each
        // extra audio track appends a mux: line AFTER the marker, eating into that headroom.
        // Simulate a worst-case multi-track trailer behind a flood of preceding noise (so the
        // window's front edge actually gets exercised) and confirm the marker still survives —
        // shrinking STDERR_TAIL_BYTES could silently disable truncation detection on
        // multi-track files without this catching it.
        let body = format!(
            "{}[00:00:01] sync: got 131 frames, 480 expected\n{}",
            "noise\n".repeat(2000),
            "mux: track 2, 100 frames\n".repeat(20),
        );
        let tail = read_bounded_tail(std::io::Cursor::new(body.into_bytes()));
        assert_eq!(
            crate::failure_class::decode_shortfall(&tail),
            Some((131, 480)),
            "a realistic multi-track trailer after the marker must not push it out of the \
             STDERR_TAIL_BYTES window"
        );
    }

    #[test]
    fn a_scan_failure_on_a_readable_source_is_classified_bad_source() {
        // The only path that can produce failure_class = 'bad_source' end-to-end: exit 2
        // (HandBrake's bad-input code) plus a source-marker diagnostic, against a source
        // we ourselves can open. This pins the failure arm's `let exit_code = match &other
        // {...}` wiring (converter.rs) — if that were ever collapsed to `None`, classify's
        // rule 4 (`exit_code == Some(2)`) could never fire and every such job would
        // silently fall through to Unknown with a still-green suite.
        let (ctx, _sink, _disposer) = test_ctx(test_conn());

        let dir = tempfile::tempdir().unwrap();
        let script = bad_source_fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        let out = dir.path().join("out.mp4");
        let src = real_source(dir.path(), "a.mp4"); // genuinely exists and is readable
        queue_job(
            &ctx.db,
            "j1",
            src.to_str().unwrap(),
            out.to_str().unwrap(),
            1000,
        );

        process_queue(&ctx);

        let (status, msg) = job_row(&ctx.db, "j1");
        assert_eq!(status, "error");
        assert!(msg.unwrap().contains("No title found"));
        assert_eq!(
            class_of(&ctx.db, "j1").as_deref(),
            Some("bad_source"),
            "exit 2 + a source-marker diagnostic against a readable source must be bad_source"
        );
    }

    // F6: the sibling of the test above with the SAME script (so the diagnostic and exit code
    // are byte-identical), but a source we ourselves cannot open. Pins the wiring of
    // `source_readable: source_is_readable(&job.source_path)` at process_queue's call sites —
    // mutation testing showed hardcoding `source_readable: true` at BOTH call sites survives the
    // whole suite, because only the pure `classify()` was pinned and the observation feeding it
    // was never exercised end-to-end.
    #[cfg(unix)]
    #[test]
    fn a_scan_failure_on_a_source_we_cannot_read_is_classified_environment_not_bad_source() {
        // Root bypasses mode bits entirely, so this assertion is meaningless as uid 0 (rootful
        // docker / `act`). GitHub's ubuntu runner is non-root, so PR CI runs it.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let (ctx, _sink, _disposer) = test_ctx(test_conn());

        let dir = tempfile::tempdir().unwrap();
        let script = bad_source_fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        let out = dir.path().join("out.mp4");
        let src = real_source(dir.path(), "a.mp4");
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o000)).unwrap();
        queue_job(
            &ctx.db,
            "j1",
            src.to_str().unwrap(),
            out.to_str().unwrap(),
            1000,
        );

        process_queue(&ctx);

        // Restore unconditionally so the tempdir's Drop cleanup can remove it.
        let _ = std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o644));

        let (status, msg) = job_row(&ctx.db, "j1");
        assert_eq!(status, "error");
        assert!(msg.unwrap().contains("No title found"));
        assert_eq!(
            class_of(&ctx.db, "j1").as_deref(),
            Some("environment"),
            "we could not open the source ourselves, so HandBrake's IDENTICAL exit-2 \
             diagnostic must never be credited as a verdict on the file"
        );
    }

    fn source_size_mtime(db: &Arc<Mutex<Connection>>, id: &str) -> (Option<i64>, Option<i64>) {
        db.lock()
            .unwrap()
            .query_row(
                "SELECT source_size, source_mtime FROM jobs WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    }

    // F2 regression: the fingerprint recorded at ADD time describes the file as it was WHEN
    // QUEUED, not as it is when condemned. Without re-stamping at condemnation time, a healthy
    // file queued with fingerprint (S,M) that is later truncated in place before its turn is
    // condemned while the DB still says (S,M) — and a sync tool that repairs it back to exactly
    // (S,M) (rsync -t / Syncthing / wget -N all preserve mtime) would make purge see a "match"
    // and destroy the REPAIRED file.
    #[test]
    fn bad_source_condemnation_restamps_identity_to_the_current_file_not_the_stale_add_time_value()
    {
        let (ctx, _sink, _disposer) = test_ctx(test_conn());

        let dir = tempfile::tempdir().unwrap();
        let script = bad_source_fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        let out = dir.path().join("out.mp4");
        let src = real_source(dir.path(), "a.mp4");
        queue_job(
            &ctx.db,
            "j1",
            src.to_str().unwrap(),
            out.to_str().unwrap(),
            1000,
        );
        // Simulate a fingerprint captured when a DIFFERENT (larger, healthy) file lived at this
        // path at queue time.
        ctx.db
            .lock()
            .unwrap()
            .execute(
                "UPDATE jobs SET source_size = 999999, source_mtime = 1 WHERE id = 'j1'",
                [],
            )
            .unwrap();

        process_queue(&ctx);

        assert_eq!(class_of(&ctx.db, "j1").as_deref(), Some("bad_source"));
        let current = crate::probe_cache::file_identity(src.to_str().unwrap())
            .expect("source is still on disk");
        assert_eq!(
            source_size_mtime(&ctx.db, "j1"),
            (Some(current.size), Some(current.mtime)),
            "the fingerprint must be re-stamped to the CURRENT file at condemnation time, not \
             left at the stale add-time value — otherwise a later repair landing back at the \
             stale (size, mtime) would look like a match to purge"
        );
    }

    // Sibling of the test above for the truncation guard's direct (non-classify()) condemnation
    // site — the same stale-fingerprint window applies there too.
    #[test]
    fn truncated_condemnation_restamps_identity_to_the_current_file_not_the_stale_add_time_value() {
        let (ctx, _sink, _disposer) = test_ctx(test_conn());

        let dir = tempfile::tempdir().unwrap();
        let script = truncating_fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        let source = real_source(dir.path(), "movie.mkv");
        let out = dir.path().join("movie.mp4");
        queue_job(
            &ctx.db,
            "j1",
            source.to_str().unwrap(),
            out.to_str().unwrap(),
            1000,
        );
        ctx.db
            .lock()
            .unwrap()
            .execute(
                "UPDATE jobs SET source_size = 999999, source_mtime = 1 WHERE id = 'j1'",
                [],
            )
            .unwrap();

        process_queue(&ctx);

        assert_eq!(
            class_of(&ctx.db, "j1").as_deref(),
            Some("bad_source_truncated")
        );
        let current = crate::probe_cache::file_identity(source.to_str().unwrap())
            .expect("source is still on disk");
        assert_eq!(
            source_size_mtime(&ctx.db, "j1"),
            (Some(current.size), Some(current.mtime)),
            "the truncation guard must also re-stamp the fingerprint at condemnation time"
        );
    }

    // End-to-end (local/e2e-ignored CI only): needs ffmpeg to synthesize a clip and a
    // real HandBrakeCLI on PATH. The only test driving process_queue's full DB state
    // machine queued → encoding → done with a real encode. Run with:
    //   cargo test -- --ignored process_queue_drives_a_real_encode
    #[test]
    #[ignore]
    fn process_queue_drives_a_real_encode_from_queued_to_done() {
        // PathLocator, not the fixture default: this test never pins `handbrake_path` and
        // genuinely wants the host's real HandBrakeCLI to perform the encode.
        let (ctx, sink, _disposer) =
            test_ctx_with_locator(test_conn(), Arc::new(crate::handbrake::PathLocator));
        // 'delete' keeps the cleanup assertion filesystem-local (no Trash involved).
        set_setting(&ctx.db, "cleanup_mode", "delete");

        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("src.mp4");
        // Lossless H.264 so the source is large enough that the H.265 re-encode wins,
        // making the terminal state deterministically 'done' (not 'skipped').
        let ok = Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=1:size=1280x720:rate=25",
                "-pix_fmt",
                "yuv420p",
                "-c:v",
                "libx264",
                "-qp",
                "0",
            ])
            .arg(&source)
            .status()
            .expect("run ffmpeg")
            .success();
        assert!(ok, "ffmpeg failed to synthesize the source clip");
        let original_size = std::fs::metadata(&source).map(|m| m.len() as i64).unwrap();

        let output = dir.path().join("out.mkv");
        queue_job(
            &ctx.db,
            "j1",
            source.to_str().unwrap(),
            output.to_str().unwrap(),
            original_size,
        );

        process_queue(&ctx);

        // The UI saw the full transition, not just the terminal state.
        let events = sink.payloads("job-status-changed");
        assert!(
            events.iter().any(|p| p["status"] == "encoding"),
            "missing encoding transition: {events:?}"
        );
        assert!(
            events.last().unwrap()["status"] == "done",
            "missing done transition: {events:?}"
        );

        let (status, completed_at, converted_size, kept_file, space_saved) = ctx
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT status, completed_at, converted_size, kept_file, space_saved
                 FROM jobs WHERE id = 'j1'",
                [],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<i64>>(4)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(status, "done");
        assert!(completed_at.is_some(), "done must set completed_at");
        let converted_size = converted_size.unwrap();
        assert!(converted_size > 0 && converted_size < original_size);
        assert_eq!(kept_file.as_deref(), Some("converted"));
        assert_eq!(space_saved, Some(original_size - converted_size));
        // Cleanup ran: converted kept on disk, original deleted (mode 'delete').
        assert!(output.exists());
        assert!(!source.exists());
    }

    // End-to-end (local/e2e-ignored CI only): the tripwire for the ENTIRE truncation guard.
    // Every other truncation test (truncated_encode_errors_and_leaves_the_source_on_disk and
    // friends) drives a FAKE stand-in script that echoes the exact
    // `sync: got N frames, M expected` string this guard parses — a string ConvertBar does not
    // control. If a future HandBrake release ever reformats that line, the guard silently stops
    // firing, the ORIGINAL data-loss bug (a truncated download recorded as 'done' and the
    // source trashed) returns, and every one of those fake-script tests stays green regardless,
    // because none of them ever touch real HandBrake output. This is the only test that can
    // catch that. Needs ffmpeg to synthesize a clip and a real HandBrakeCLI on PATH. Run with:
    //   cargo test -p convertbar-core --lib -- --ignored real_handbrake_flags_a_truncated_source
    #[test]
    #[ignore]
    fn real_handbrake_flags_a_truncated_source_and_spares_the_original() {
        let (ctx, _sink, _disposer) = test_ctx(test_conn());
        // No locator declaration needed here: `handbrake_path` is set below to a real, existing
        // path BEFORE any resolution runs, so `resolve_with_locator` short-circuits on the
        // configured branch and the fixture's `PanickingLocator` is never consulted.
        let handbrake_path =
            crate::handbrake::detect_handbrake_path().expect("HandBrakeCLI must be on PATH");
        set_setting(&ctx.db, "handbrake_path", &handbrake_path);
        // 'delete' keeps the survival assertion filesystem-local (no Trash involved).
        set_setting(&ctx.db, "cleanup_mode", "delete");

        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("src.mp4");
        // +faststart is essential: without it, the moov atom is written at the END of the file
        // by default, so truncating below destroys it outright and HandBrake can't open the
        // file AT ALL (a scan failure / bad_source) — a different failure mode than the one
        // this guard exists to catch.
        // 20s is deliberate, not arbitrary: HandBrake's scan samples preview frames spread
        // across the container's FULL declared duration (faststart keeps that duration
        // metadata intact even after truncation). A too-short clip puts every preview past
        // the truncation point, so the SCAN itself fails to find a title (a different failure
        // mode, bad_source) instead of the scan succeeding and the WORK/decode phase running
        // out of data partway through — which is what this guard exists to catch.
        let ok = Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=20:size=1280x720:rate=25",
                "-pix_fmt",
                "yuv420p",
                "-c:v",
                "libx264",
                "-movflags",
                "+faststart",
            ])
            .arg(&source)
            .status()
            .expect("run ffmpeg")
            .success();
        assert!(ok, "ffmpeg failed to synthesize the source clip");

        let full_bytes = std::fs::read(&source).unwrap();
        let truncated_len = (full_bytes.len() as f64 * 0.35) as u64;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&source)
            .unwrap()
            .set_len(truncated_len)
            .unwrap();
        let truncated_bytes = std::fs::read(&source).unwrap();

        // Independently run the REAL HandBrakeCLI ourselves (same args process_queue will use
        // below) to capture its raw stderr on the truncated source. This is a second, separate
        // encode from the one process_queue performs — deliberately: it decouples "does real
        // HandBrake still emit a parseable marker" from "did our code correctly react to it",
        // so a HandBrake output-format change is diagnosed precisely as that, rather than the
        // vaguer "the guard didn't fire".
        let preset: String = ctx
            .db
            .lock()
            .unwrap()
            .query_row("SELECT value FROM settings WHERE key = 'preset'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let probe_output = dir.path().join("probe-out.mkv");
        let probe = Command::new(&handbrake_path)
            .arg("-Z")
            .arg(&preset)
            .arg("-O")
            .arg("-i")
            .arg(&source)
            .arg("-o")
            .arg(&probe_output)
            .output()
            .expect("run real HandBrakeCLI directly to capture its raw stderr");
        let raw_tail = String::from_utf8_lossy(&probe.stderr).to_string();
        let _ = std::fs::remove_file(&probe_output);
        assert!(
            crate::failure_class::decode_shortfall(&raw_tail).is_some(),
            "real HandBrakeCLI no longer emits a parseable 'sync: got N frames, M expected' \
             line on a truncated source — HandBrake changed its output format, this is NOT \
             \"the guard didn't fire\". Raw tail:\n{raw_tail}"
        );
        // The probe encode must not have disturbed the truncated source under test.
        assert_eq!(std::fs::read(&source).unwrap(), truncated_bytes);

        let output = dir.path().join("out.mkv");
        queue_job(
            &ctx.db,
            "j1",
            source.to_str().unwrap(),
            output.to_str().unwrap(),
            truncated_len as i64,
        );

        process_queue(&ctx);

        let (status, msg) = job_row(&ctx.db, "j1");
        assert_eq!(
            status, "error",
            "a truncated source must fail, not succeed: {msg:?}"
        );
        assert_eq!(
            class_of(&ctx.db, "j1").as_deref(),
            Some("bad_source_truncated"),
            "real HandBrake output must still trip the decode-shortfall guard"
        );
        assert_eq!(
            std::fs::read(&source).unwrap(),
            truncated_bytes,
            "THE POINT OF THIS FEATURE: the truncated source must survive byte-identical, not \
             be replaced or trashed"
        );
        assert!(!output.exists(), "the partial output must be removed");
    }

    #[test]
    fn take_pause_after_current_consumes_the_flag_exactly_once() {
        let state = ConverterState::new();
        // Not armed: no pause, the flag stays clear.
        assert!(!take_pause_after_current(&state));

        // Armed: the queue pauses after the job that just finished, and the flag is cleared so
        // the NEXT job does not also pause — the "Pause after this" button is a one-shot.
        *state.pause_after_current.lock().unwrap() = true;
        assert!(take_pause_after_current(&state));
        assert!(
            !take_pause_after_current(&state),
            "pause-after-current must fire once, then re-arm to off"
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_consumed_pause_leaves_no_marker_for_a_later_resume_to_act_on() {
        // Pause arms pause-after-current for a remote job between transfers; the queue consumes
        // it. Whatever arms the flag next (the desktop updater writes it directly) must not see
        // a Resume with nothing frozen take it back on the strength of that old marker.
        let conn = test_conn();
        conn.execute(
            "INSERT INTO jobs (id, source_path, output_path, preset, status, queue_order,
                               created_at, remote_host)
             VALUES ('j1', '/share/a.mkv', '/share/a.mkv', 'p', 'encoding', 0,
                     '2020-01-01T00:00:00Z', 'unraid')",
            [],
        )
        .unwrap();
        let (ctx, _sink, _disposer) =
            test_ctx_with_locator(conn, Arc::new(crate::handbrake::AbsentLocator));
        *ctx.converter.current_job_id.lock().unwrap() = Some("j1".into());
        crate::control::pause_conversion(&ctx).unwrap();
        assert!(take_pause_after_current(&ctx.converter));

        *ctx.converter.pause_after_current.lock().unwrap() = true;
        crate::control::resume_conversion(&ctx).unwrap();
        assert!(ctx.converter.is_pause_after_current());
    }

    #[test]
    fn final_run_status_is_error_only_when_a_job_failed() {
        // The end-of-queue menu-bar transition: a clean run returns to idle; any failure leaves
        // the tray showing an error state until the next run starts.
        assert_eq!(final_run_status(false), "idle");
        assert_eq!(final_run_status(true), "error");
    }

    #[test]
    fn required_free_bytes_adds_double_the_source_to_the_floor() {
        // Peak disk during an in-place encode is source + temp ≈ 2× source, on top of the floor.
        assert_eq!(required_free_bytes(1000, 500), 1000 + 1000);
        // Unknown/zero source size degrades to the bare floor.
        assert_eq!(required_free_bytes(1000, 0), 1000);
    }

    #[test]
    fn required_free_bytes_saturates_instead_of_wrapping() {
        assert_eq!(required_free_bytes(u64::MAX, 10), u64::MAX);
        assert_eq!(required_free_bytes(10, u64::MAX), u64::MAX);
    }

    #[test]
    fn has_enough_disk_is_true_only_at_or_above_the_requirement() {
        // floor 1000 + 2*500 = 2000 required.
        assert!(has_enough_disk(2000, 1000, 500));
        assert!(has_enough_disk(2001, 1000, 500));
        assert!(!has_enough_disk(1999, 1000, 500));
    }

    #[test]
    fn claim_job_only_claims_a_queued_row() {
        let conn = Connection::open_in_memory().unwrap();
        crate::db::init_db(&conn).unwrap();
        conn.execute(
            "INSERT INTO jobs (id, source_path, output_path, preset, status, queue_order, created_at)
         VALUES ('q', '/s.mp4', '/o.mp4', 'p', 'queued', 0, '2020-01-01T00:00:00Z'),
                ('d', '/s2.mp4', '/o2.mp4', 'p', 'done', 1, '2020-01-01T00:00:00Z')",
            [],
        ).unwrap();
        // A queued row is claimed and flipped to encoding.
        assert_eq!(claim_job(&conn, "q"), ClaimOutcome::Claimed);
        let s: String = conn
            .query_row("SELECT status FROM jobs WHERE id='q'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(s, "encoding");
        // Re-claiming the now-encoding row reports Gone and does not change it.
        assert_eq!(claim_job(&conn, "q"), ClaimOutcome::Gone);
        // A non-queued (done) row is never claimed and is left untouched.
        assert_eq!(claim_job(&conn, "d"), ClaimOutcome::Gone);
        let sd: String = conn
            .query_row("SELECT status FROM jobs WHERE id='d'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sd, "done");
        // A missing id is Gone.
        assert_eq!(claim_job(&conn, "nope"), ClaimOutcome::Gone);
    }

    fn started_at_of(db: &Arc<Mutex<Connection>>, id: &str) -> Option<String> {
        db.lock()
            .unwrap()
            .query_row(
                "SELECT started_at FROM jobs WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn claiming_a_job_stamps_the_encode_start_time() {
        let (ctx, _sink, _disposer) = test_ctx(test_conn());
        queue_job(&ctx.db, "j1", "/src/a.mkv", "/out/a.mp4", 1000);

        let outcome = claim_job(&ctx.db.lock().unwrap(), "j1");

        assert_eq!(outcome, ClaimOutcome::Claimed);
        assert!(
            started_at_of(&ctx.db, "j1").is_some(),
            "the duration is measured from the claim; without a stamp the encode time is \
             unknowable after the fact"
        );
    }

    #[test]
    fn a_claim_that_loses_the_race_stamps_nothing() {
        // clear_queue/remove_job can delete or re-status a job during the pre-spawn window.
        // The conditional claim must not stamp a job it did not win, or a later attempt
        // would measure from a start it never had.
        let (ctx, _sink, _disposer) = test_ctx(test_conn());
        queue_job(&ctx.db, "j1", "/src/a.mkv", "/out/a.mp4", 1000);
        ctx.db
            .lock()
            .unwrap()
            .execute("UPDATE jobs SET status = 'done' WHERE id = 'j1'", [])
            .unwrap();

        let outcome = claim_job(&ctx.db.lock().unwrap(), "j1");

        assert_eq!(outcome, ClaimOutcome::Gone);
        assert_eq!(started_at_of(&ctx.db, "j1"), None);
    }

    #[test]
    fn the_claim_stamp_is_the_moment_of_the_claim_in_parseable_rfc3339() {
        // `is_some()` alone would pass against a hardcoded constant, and against a garbage
        // string: every Rust test would stay green while the frontend's Date.parse returns
        // NaN and the feature silently renders nothing. Pin both the value and the format.
        let (ctx, _sink, _disposer) = test_ctx(test_conn());
        queue_job(&ctx.db, "j1", "/src/a.mkv", "/out/a.mp4", 1000);

        let before = chrono::Utc::now();
        claim_job(&ctx.db.lock().unwrap(), "j1");
        let after = chrono::Utc::now();

        let stamped = started_at_of(&ctx.db, "j1").expect("the claim stamps");
        let parsed = chrono::DateTime::parse_from_rfc3339(&stamped)
            .expect("the frontend parses this string with Date.parse");
        assert!(
            parsed >= before && parsed <= after,
            "the duration anchor must be the claim moment, not a constant: {stamped}"
        );
    }

    #[test]
    fn gb_to_bytes_converts_a_fractional_threshold() {
        // A non-integer configured floor (e.g. 2.5 GB) must scale exactly, not truncate the GiB
        // before multiplying.
        assert_eq!(gb_to_bytes(2.5), (2.5 * 1024.0 * 1024.0 * 1024.0) as u64);
    }

    #[test]
    fn destination_available_bytes_resolves_or_fails_open() {
        // A real, existing parent directory yields a concrete free-space figure.
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.mp4");
        assert!(
            destination_available_bytes(out.to_str().unwrap()).is_some(),
            "an output inside a real directory has a stat-able free-space figure"
        );
        // The fail-open-to-None cases below rely on POSIX statvfs erroring for an unreadable
        // location; Windows' GetDiskFreeSpaceEx resolves a missing subdir to the volume root and
        // returns Some, so these are Unix-only.
        #[cfg(unix)]
        {
            // A nonexistent parent can't be stat'd -> None (fail open, don't wedge the queue).
            assert_eq!(
                destination_available_bytes("/no-such-dir-xyz/out.mp4"),
                None
            );
            // A bare filename's parent is "" (not None), and statting "" fails -> None.
            assert_eq!(destination_available_bytes("out.mp4"), None);
        }
    }

    #[test]
    fn gb_to_bytes_converts_and_clamps() {
        assert_eq!(gb_to_bytes(1.0), 1024 * 1024 * 1024);
        // Disabled / nonsense values clamp to 0 (never panic, never wrap).
        assert_eq!(gb_to_bytes(0.0), 0);
        assert_eq!(gb_to_bytes(-5.0), 0);
        // Absurd values saturate rather than panicking (used by the Task 4 integration test).
        assert_eq!(gb_to_bytes(f64::MAX), u64::MAX);
        // A stored "NaN"/"inf" (f64::parse accepts both) must resolve to a safe extreme, not a
        // panic. NaN reaches 0 via the float->int cast (NaN < 0.0 is false, so the `gb <= 0.0`
        // guard does NOT catch it) — pin both so a future refactor of the guard can't silently
        // break NaN handling.
        assert_eq!(gb_to_bytes(f64::NAN), 0);
        assert_eq!(gb_to_bytes(f64::INFINITY), u64::MAX);
    }

    #[test]
    fn is_pause_after_current_reflects_the_backend_flag() {
        // ActiveJob seeds its button state from this on mount instead of a local mirror
        // that desyncs across tab remounts / the updater flow arming the flag elsewhere.
        let state = ConverterState::new();
        assert!(!state.is_pause_after_current());
        *state.pause_after_current.lock().unwrap() = true;
        assert!(state.is_pause_after_current());
    }

    #[test]
    fn read_bounded_tail_keeps_only_the_end_of_a_flood() {
        // HandBrake can log megabytes to stderr; only the end explains a failure, and
        // the buffer must stay bounded so a chatty encode can't balloon memory.
        let flood = format!("{}THE-ACTUAL-ERROR", "noise\n".repeat(10_000));
        let tail = read_bounded_tail(std::io::Cursor::new(flood.into_bytes()));
        assert!(tail.len() <= STDERR_TAIL_BYTES);
        assert!(
            tail.ends_with("THE-ACTUAL-ERROR"),
            "the most recent output must survive the truncation"
        );
    }

    #[test]
    fn error_message_from_tail_falls_back_to_the_generic_message() {
        // No captured stderr (e.g. spawn raced the failure) must not produce an
        // empty-looking history entry.
        assert_eq!(error_message_from_tail(""), "Conversion failed");
        assert_eq!(error_message_from_tail("\n  \n"), "Conversion failed");
    }

    #[test]
    fn error_message_from_tail_keeps_the_last_informative_lines() {
        let tail = (1..=30)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n\n");
        let msg = error_message_from_tail(&tail);
        assert!(
            msg.starts_with("Conversion failed:\n"),
            "the generic prefix keeps existing UI copy meaningful"
        );
        assert!(
            !msg.contains("line 10\n") && msg.contains("line 11") && msg.ends_with("line 30"),
            "only the last {ERROR_TAIL_LINES} non-empty lines belong in the history entry"
        );
    }

    #[test]
    fn error_message_from_tail_leads_with_the_diagnostic_not_the_banner() {
        // Real HandBrake stderr opens with a benign build banner and host-info preamble;
        // the line that says WHY the encode failed sits several lines down. The history
        // entry is shown truncated to a single line in the UI, so its first line must be
        // the diagnostic — otherwise the user only ever sees "Compile-time hardening…".
        let tail = "\
[22:35:20] Compile-time hardening features are enabled
[22:35:20] hb_init: starting libhb thread
HandBrake 1.11.2 (2026060700) - Darwin arm64 - https://handbrake.fr
10 CPUs detected
Opening /movies/clip.mp4...
[mov,mp4,m4a,3gp,3g2,mj2 @ 0x0] moov atom not found
[22:35:21] scan: unrecognized file type
No title found.
HandBrake has exited.";
        let msg = error_message_from_tail(tail);
        let headline = msg.lines().next().unwrap();
        assert!(
            headline.contains("moov atom not found"),
            "the first line must surface the root-cause diagnostic, got: {headline:?}"
        );
        assert!(
            !headline.to_lowercase().contains("hardening"),
            "the benign build banner must never be the headline, got: {headline:?}"
        );
        // The full tail is still retained below the headline for detail.
        assert!(msg.contains("No title found."));
    }

    #[test]
    fn error_message_from_tail_surfaces_common_handbrake_failures() {
        // Each of these is a real HandBrakeCLI / libav / OS failure reason that can sit
        // below the build banner. The headline must be the reason, whatever form it takes.
        let cases = [
            (
                "[libavformat] Unsupported color space",
                "Unsupported color space",
            ),
            (
                "Error opening output: Read-only file system",
                "Read-only file system",
            ),
            (
                "Failed to create /out/x.mp4: Operation not permitted",
                "Operation not permitted",
            ),
            (
                "Opening /gone.mp4: No such file or directory",
                "No such file or directory",
            ),
            ("[22:00:00] sync: track failed, encode aborted", "aborted"),
            ("mp4 muxer: fatal: could not write header", "fatal"),
            ("[matroska] corrupt input near sample 42", "corrupt"),
        ];
        for (error_line, expected) in cases {
            let tail = format!(
                "[00:00:00] Compile-time hardening features are enabled\n\
                 HandBrake 1.11.2 - Darwin arm64\n\
                 10 CPUs detected\n\
                 {error_line}\n\
                 HandBrake has exited.",
            );
            let headline = error_message_from_tail(&tail)
                .lines()
                .next()
                .unwrap()
                .to_string();
            assert!(
                headline.contains(expected),
                "headline should surface {expected:?}, got: {headline:?}"
            );
            assert!(
                !headline.to_lowercase().contains("hardening"),
                "the build banner must never win, got: {headline:?}"
            );
        }
    }

    #[test]
    fn kill_active_child_arms_shutdown_so_the_queue_spawns_no_new_jobs() {
        // Killing the current child is not enough on quit: the queue thread's next
        // iteration would spawn a fresh HandBrakeCLI during teardown and orphan it.
        // The kill must arm the shutdown flag process_queue checks — even when no
        // child is currently running (the spawn→store window).
        let state = ConverterState::new();
        assert!(!state.is_shutting_down());
        kill_active_child(&state);
        assert!(state.is_shutting_down());
    }

    #[test]
    fn running_guard_resets_is_running_even_on_a_panic() {
        // A panic in process_queue must not wedge the queue by leaving is_running stuck true
        // (every future run_queue would early-return). The RAII guard clears it on unwind.
        use std::panic::{catch_unwind, AssertUnwindSafe};
        let converter = ConverterState::new();
        *converter.is_running.lock().unwrap() = true;

        // Suppress the expected panic's default stderr print so test output stays pristine.
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let result = catch_unwind(AssertUnwindSafe(|| {
            let _running = RunningGuard::new(&converter);
            assert!(
                *converter.is_running.lock().unwrap(),
                "is_running stays true while the guard is alive"
            );
            panic!("simulated process_queue crash");
        }));
        std::panic::set_hook(prev_hook);

        assert!(result.is_err(), "the guarded closure did panic");
        assert!(
            !*converter.is_running.lock().unwrap(),
            "RunningGuard reset is_running while unwinding, so run_queue can start again"
        );
    }

    #[test]
    fn empty_output_error_message_carries_the_stderr_tail() {
        // The zero-byte guard fires while HandBrake's stderr says WHY the output was
        // empty (e.g. "No title found"); discarding it would undo B3's diagnostics.
        assert_eq!(
            empty_output_error_message(""),
            "Conversion produced an empty output file"
        );
        let msg = empty_output_error_message("scan: No title found\n");
        assert!(msg.starts_with("Conversion produced an empty output file:"));
        assert!(msg.contains("No title found"));
    }

    #[test]
    fn parses_full_progress_line() {
        let line = "Encoding: task 1 of 1, 42.50 % (123.45 fps, avg 120.00 fps, ETA 00h02m30s)";
        let (percent, fps, avg_fps, eta) = parse_progress(line).unwrap();
        assert_eq!(percent, 42.5);
        assert_eq!(fps, 123.45);
        assert_eq!(avg_fps, 120.0);
        assert_eq!(eta, 150); // 2m30s
    }

    #[test]
    fn falls_back_to_percent_only() {
        let line = "Encoding: task 1 of 1, 5.00 %";
        let (percent, fps, avg_fps, eta) = parse_progress(line).unwrap();
        assert_eq!(percent, 5.0);
        assert_eq!(fps, 0.0);
        assert_eq!(avg_fps, 0.0);
        assert_eq!(eta, 0);
    }

    #[test]
    fn ignores_non_encoding_lines() {
        assert!(parse_progress("Scanning title 1 of 1").is_none());
    }

    #[test]
    fn format_bytes_short_picks_units() {
        assert_eq!(format_bytes_short(0), "0B");
        assert_eq!(format_bytes_short(1024), "1KB");
        assert_eq!(format_bytes_short(1_048_576), "1MB");
        assert_eq!(format_bytes_short(1_073_741_824), "1.0GB");
    }

    #[test]
    fn record_source_identity_refreshes_fingerprint_to_the_current_file() {
        // After an in-place encode replaces the source, the recorded fingerprint must match what a
        // folder re-scan will stat (via queue::file_identity), so the encoded result is recognized.
        let conn = Connection::open_in_memory().unwrap();
        crate::db::init_db(&conn).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.mp4");
        std::fs::write(&path, b"encoded-bytes").unwrap();
        let path_str = path.to_string_lossy().to_string();
        conn.execute(
            "INSERT INTO jobs (id, source_path, output_path, preset, status, queue_order, created_at)
             VALUES ('j1', ?1, ?1, 'preset', 'done', 0, '2020-01-01T00:00:00Z')",
            params![path_str],
        )
        .unwrap();

        record_source_identity(&conn, "j1", &path_str);

        let (size, mtime): (i64, i64) = conn
            .query_row(
                "SELECT source_size, source_mtime FROM jobs WHERE id = 'j1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let expected = crate::probe_cache::file_identity(&path_str).unwrap();
        assert_eq!((size, mtime), (expected.size, expected.mtime));
    }

    // A long-running child process standing in for an active HandBrakeCLI encode. Kept
    // cross-platform (Windows has no `sleep`) so the cancel-deadlock regression below runs
    // everywhere — cancel via `Child::kill()` is a process-control path on ALL platforms.
    // It must outlive the test's timeouts so a premature exit can't mask the deadlock.
    fn spawn_long_running_child() -> Child {
        #[cfg(windows)]
        {
            // ~31 pings at ~1s spacing ≈ 30s; killable directly (ping.exe on PATH).
            Command::new("ping")
                .args(["-n", "31", "127.0.0.1"])
                .stdout(Stdio::null())
                .spawn()
                .unwrap()
        }
        #[cfg(not(windows))]
        {
            Command::new("sleep").arg("30").spawn().unwrap()
        }
    }

    // Regression test for the cancel-freeze deadlock: the queue thread must not hold
    // the `current_child` lock across the blocking wait, or `cancel_conversion` (which
    // needs that same lock to kill the child) blocks the main thread and freezes the UI.
    #[test]
    fn cancel_can_kill_child_while_wait_in_progress() {
        use std::sync::mpsc;
        use std::time::Duration;

        let converter = Arc::new(ConverterState::new());

        let child = spawn_long_running_child();
        *converter.current_child.lock().unwrap() = Some(child);

        // Thread A: the queue loop's wait.
        let waiter_rx = {
            let converter = converter.clone();
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let _ = wait_for_active_child(&converter);
                let _ = tx.send(());
            });
            rx
        };

        // Let Thread A enter the wait before cancel races for the lock.
        std::thread::sleep(Duration::from_millis(200));

        // Thread B: emulate cancel_conversion acquiring the lock and killing the child.
        let killed_rx = {
            let converter = converter.clone();
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                if let Some(child) = converter.current_child.lock().unwrap().as_mut() {
                    let _ = child.kill();
                }
                let _ = tx.send(());
            });
            rx
        };

        // Cancel must acquire `current_child` and kill promptly. If the wait holds the
        // lock across the blocking wait, this lock never frees and recv_timeout fails.
        killed_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("cancel could not acquire current_child lock — wait holds it across the wait");

        // And the waiter must observe the killed process and return.
        waiter_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("wait did not return after the child was killed");
    }

    #[test]
    fn decide_cleanup_matrix() {
        // (original_size, converted_size) -> (kept file, space_saved, status).
        // This decision drives an irreversible delete, so every cell is pinned.
        let cases = [
            // Converted is smaller: keep converted, delete the original, count the win.
            (1000i64, 600i64, KeptFile::Converted, 400i64, "done"),
            // Converted is larger: keep original, delete the converted, flag skipped
            // (space_saved is the negative delta, matching the pre-refactor behavior).
            (1000, 1500, KeptFile::Original, -500, "skipped"),
            // Converted equals original: no win, keep original, skipped.
            (1000, 1000, KeptFile::Original, 0, "skipped"),
            // Zero output is UNREACHABLE at the call site: process_queue's zero-byte
            // guard records an error and never calls decide_cleanup (D3). These rows
            // pin only the function's own dead-arm contract (keep original, delete
            // nothing) — do NOT read "done" here as licence to treat 0 bytes as
            // success upstream.
            (1000, 0, KeptFile::Neither, 0, "done"),
            (0, 0, KeptFile::Neither, 0, "skipped"),
        ];
        for (orig, conv, want_kept, want_saved, want_status) in cases {
            let (kept, saved, status) = decide_cleanup(orig, conv);
            assert_eq!(kept, want_kept, "kept for ({orig}, {conv})");
            assert_eq!(saved, want_saved, "space_saved for ({orig}, {conv})");
            assert_eq!(status, want_status, "status for ({orig}, {conv})");
        }
    }

    #[test]
    fn is_in_place_only_when_paths_match() {
        assert!(is_in_place("/m/clip.mp4", "/m/clip.mp4"));
        assert!(!is_in_place("/m/clip.mkv", "/m/clip.mp4"));
        assert!(!is_in_place("/m/clip.mp4", "/m/clip-conv.mp4"));
    }

    #[test]
    fn is_in_place_matches_add_time_path_normalization() {
        // Regression: add-time uses `Path` equality (normalizes `//` and `/.`), but the stored
        // output_path is the normalized join while source_path is verbatim. is_in_place MUST treat
        // these as equal, or the converter routes an in-place job through the distinct-file delete
        // path and destroys the source.
        assert!(is_in_place("/movies//clip.mp4", "/movies/clip.mp4"));
        assert!(is_in_place("/movies/./clip.mp4", "/movies/clip.mp4"));
        // Genuinely different files must still be distinct.
        assert!(!is_in_place("/movies/clip.mp4", "/movies/other.mp4"));
    }

    #[test]
    fn in_place_temp_path_is_marked_hidden_sibling() {
        let temp = in_place_temp_path("/movies/clip.mp4");
        assert_eq!(
            temp,
            std::path::Path::new("/movies/.clip.convertbar-tmp.mp4")
        );
        assert!(temp.to_string_lossy().contains(IN_PLACE_TEMP_MARKER));
    }

    #[test]
    fn in_place_action_maps_decision_to_filesystem_op() {
        assert_eq!(
            in_place_action(KeptFile::Converted, "delete"),
            InPlaceAction::RenameTempOverSource
        );
        assert_eq!(
            in_place_action(KeptFile::Converted, "trash"),
            InPlaceAction::TrashSourceThenRename
        );
        assert_eq!(
            in_place_action(KeptFile::Original, "delete"),
            InPlaceAction::RemoveTemp
        );
        assert_eq!(
            in_place_action(KeptFile::Neither, "trash"),
            InPlaceAction::RemoveTemp
        );
    }

    #[test]
    fn in_place_action_never_disposes_under_keep() {
        // Release-mode backstop for the race where a job flips to 'encoding' between the
        // setting write and Task 4's dequeue. The `else` branch this replaces is
        // TrashSourceThenRename, which on the server routes through DeleteDisposer and
        // permanently removes the user's source. debug_assert! would compile out.
        assert_eq!(
            in_place_action(KeptFile::Converted, "keep"),
            InPlaceAction::RemoveTemp
        );
        // Original already falls into the catch-all `KeptFile::Original | KeptFile::Neither
        // => RemoveTemp` arm for every mode string, "keep" included — this call pins that
        // catch-all, not keep-specific behavior, and cannot fail for any cleanup_mode.
        assert_eq!(
            in_place_action(KeptFile::Original, "keep"),
            InPlaceAction::RemoveTemp
        );
        // Unchanged for the two shipping modes.
        assert_eq!(
            in_place_action(KeptFile::Converted, "delete"),
            InPlaceAction::RenameTempOverSource
        );
        assert_eq!(
            in_place_action(KeptFile::Converted, "trash"),
            InPlaceAction::TrashSourceThenRename
        );
    }

    #[test]
    fn apply_rename_replaces_source_with_temp() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("clip.mp4");
        let temp = dir.path().join(".clip.convertbar-tmp.mp4");
        std::fs::write(&source, b"original").unwrap();
        std::fs::write(&temp, b"reencoded").unwrap();

        apply_in_place_action(
            InPlaceAction::RenameTempOverSource,
            &temp,
            &source,
            &crate::dispose::DeleteDisposer,
        )
        .unwrap();

        assert_eq!(
            std::fs::read(&source).unwrap(),
            b"reencoded",
            "source now holds the re-encode"
        );
        assert!(!temp.exists(), "temp was consumed by the rename");
    }

    #[test]
    fn in_place_trash_mode_disposes_source_then_renames_temp() {
        // Re-encode won (KeptFile::Converted) in trash mode: the decision fn must route to
        // TrashSourceThenRename, and applying it must dispose of the SOURCE (not delete it
        // directly, and not the temp) before renaming the temp over it.
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("clip.mp4");
        let temp = dir.path().join(".clip.convertbar-tmp.mp4");
        std::fs::write(&source, b"original").unwrap();
        std::fs::write(&temp, b"reencoded").unwrap();
        let disposer = RecordingDisposer::default();

        let action = in_place_action(KeptFile::Converted, "trash");
        assert_eq!(action, InPlaceAction::TrashSourceThenRename);

        apply_in_place_action(action, &temp, &source, &disposer).unwrap();

        assert_eq!(
            disposer.0.lock().unwrap().as_slice(),
            [source.to_str().unwrap().to_string()],
            "the disposer must be called with the SOURCE path, not the temp"
        );
        assert_eq!(
            std::fs::read(&source).unwrap(),
            b"reencoded",
            "the temp was renamed over the (now-disposed) source"
        );
        assert!(!temp.exists(), "temp was consumed by the rename");
    }

    #[test]
    fn apply_remove_temp_keeps_source_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("clip.mp4");
        let temp = dir.path().join(".clip.convertbar-tmp.mp4");
        std::fs::write(&source, b"original").unwrap();
        std::fs::write(&temp, b"bigger-reencode").unwrap();

        apply_in_place_action(
            InPlaceAction::RemoveTemp,
            &temp,
            &source,
            &crate::dispose::DeleteDisposer,
        )
        .unwrap();

        assert!(!temp.exists(), "temp was removed");
        assert_eq!(
            std::fs::read(&source).unwrap(),
            b"original",
            "source is left exactly as it was"
        );
    }

    #[test]
    fn in_place_apply_is_fatal_only_for_failed_rename() {
        // A failed rename (either action that was meant to replace the source) is fatal.
        assert!(in_place_apply_is_fatal(
            Some(InPlaceAction::RenameTempOverSource),
            true
        ));
        assert!(in_place_apply_is_fatal(
            Some(InPlaceAction::TrashSourceThenRename),
            true
        ));
        // A successful apply is never fatal, whatever the action.
        assert!(!in_place_apply_is_fatal(
            Some(InPlaceAction::RenameTempOverSource),
            false
        ));
        // THE POINT OF THIS ASSERTION (Finding 5 of the final-review pass): a failed RemoveTemp
        // is benign — the source is correctly kept. RemoveTemp paired with a decision that would
        // have been KeptFile::Converted is exactly what cleanup_mode == "keep" produces for a
        // winning re-encode (in_place_action discards it rather than keeping "both"). Keying
        // fatality on `kept` alone used to misreport this expected, by-design temp-removal
        // failure as "In-place replacement failed"; keying it on the action fixes that.
        assert!(!in_place_apply_is_fatal(
            Some(InPlaceAction::RemoveTemp),
            true
        ));
        // No action taken (only the in_place branch ever sets Some) must never be fatal.
        assert!(!in_place_apply_is_fatal(None, true));
    }

    #[test]
    fn apply_rename_surfaces_failure_when_temp_missing() {
        // The hardening relies on apply_in_place_action returning Err so the job can be failed
        // rather than recorded as a false success. A missing temp makes the rename fail.
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("clip.mp4");
        let temp = dir.path().join(".clip.convertbar-tmp.mp4");
        std::fs::write(&source, b"original").unwrap();

        let result = apply_in_place_action(
            InPlaceAction::RenameTempOverSource,
            &temp,
            &source,
            &crate::dispose::DeleteDisposer,
        );

        assert!(
            result.is_err(),
            "a missing temp must surface as an error, not be swallowed"
        );
        assert_eq!(
            std::fs::read(&source).unwrap(),
            b"original",
            "the source is left intact when the rename could not happen"
        );
    }

    // TrashSourceThenRename disposes the source, then renames the temp onto its path. Those
    // two steps are only safe in that order if the first one actually happened: when the
    // Trash is refused the source is still sitting there, and the rename then overwrites the
    // user's only copy with the re-encode — destroying it outright, with nothing in the Trash
    // to recover. Data loss, not just a bad status row.
    #[test]
    fn in_place_trash_refused_preserves_the_original_instead_of_renaming_over_it() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("clip.mp4");
        let temp = dir.path().join(".clip.convertbar-tmp.mp4");
        std::fs::write(&source, b"original").unwrap();
        std::fs::write(&temp, b"reencoded").unwrap();

        let result = apply_in_place_action(
            InPlaceAction::TrashSourceThenRename,
            &temp,
            &source,
            &crate::dispose::FailingDisposer,
        );

        assert!(
            result.is_err(),
            "a refused Trash must surface so the job fails, not be swallowed"
        );
        assert_eq!(
            std::fs::read(&source).unwrap(),
            b"original",
            "THE POINT OF THIS GUARD: the original must survive a refused Trash — renaming \
             the temp over it here destroys the user's only copy"
        );
        assert!(
            temp.exists(),
            "the temp still holds the re-encoded content and must be kept for recovery"
        );
    }

    // End-to-end counterpart, and the reason the message is derived from the filesystem: the
    // mode alone would report "original may be in Trash" here and send the user hunting in
    // the Trash for a file that never left its folder.
    #[test]
    fn an_in_place_job_whose_trash_is_refused_keeps_the_original_and_says_where_it_is() {
        let (ctx, _sink) =
            test_ctx_with_disposer(test_conn(), Arc::new(crate::dispose::FailingDisposer));
        set_setting(&ctx.db, "cleanup_mode", "trash");
        let dir = tempfile::tempdir().unwrap();
        let script = successful_fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        let src = dir.path().join("in.mp4");
        std::fs::write(&src, b"0123456789").unwrap();
        let original_bytes = std::fs::read(&src).unwrap();
        let p = src.to_str().unwrap();
        queue_job(&ctx.db, "j1", p, p, 10); // in-place: output_path == source_path

        process_queue(&ctx);

        let (status, msg) = job_row(&ctx.db, "j1");
        assert_eq!(
            status, "error",
            "an in-place job that could not replace the source is not a success"
        );
        assert_eq!(
            std::fs::read(&src).unwrap(),
            original_bytes,
            "the original must survive byte-identical, not be replaced by the re-encode"
        );
        let msg = msg.unwrap_or_default();
        assert!(
            msg.contains("left unchanged") && !msg.contains("Trash"),
            "the original never reached the Trash, so the message must not send the user \
             looking for it there — got: {msg}"
        );
    }

    #[test]
    fn recover_interrupted_jobs_preserves_an_in_place_source() {
        // An in-place job (output_path == source_path) interrupted mid-encode: recovery must delete
        // the hidden temp sibling and REQUEUE the job, and must NOT delete the user's original source.
        // The temp carries the source's own extension — an MKV job's partial is `.mkv`, and a
        // recovery that looked for `.mp4` would leave it behind forever. Expected names are
        // literals, not recomputed through `in_place_temp_path`.
        for (name, temp_name) in [
            ("clip.mp4", ".clip.convertbar-tmp.mp4"),
            ("clip.mkv", ".clip.convertbar-tmp.mkv"),
        ] {
            let conn = Connection::open_in_memory().unwrap();
            crate::db::init_db(&conn).unwrap();
            let dir = tempfile::tempdir().unwrap();
            let source = dir.path().join(name);
            std::fs::write(&source, b"original").unwrap();
            let temp = dir.path().join(temp_name);
            std::fs::write(&temp, b"partial").unwrap();
            let s = source.to_str().unwrap();
            conn.execute(
                "INSERT INTO jobs (id, source_path, output_path, preset, status, queue_order, created_at)
                 VALUES ('j', ?1, ?1, 'p', 'encoding', 0, '2020-01-01T00:00:00Z')",
                params![s],
            ).unwrap();

            recover_interrupted_jobs(&conn);

            assert!(
                source.exists(),
                "{name}: the in-place source must NOT be deleted"
            );
            assert!(
                !temp.exists(),
                "{name}: the in-place temp partial must be removed"
            );
            let status: String = conn
                .query_row("SELECT status FROM jobs WHERE id='j'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(status, "queued");
        }
    }

    /// Records every invocation's `-o` value, one per line, then exits 0 having written
    /// nothing (the job then fails on the empty-output guard, which is irrelevant here).
    #[cfg(unix)]
    fn output_recording_fake_handbrake_script(
        dir: &std::path::Path,
        record_to: &std::path::Path,
    ) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join("hb-args.sh");
        std::fs::write(
            &p,
            format!(
                "#!/bin/sh\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = -o ]; then printf '%s\\n' \"$2\" >> '{}'; fi\n  shift\ndone\nexit 0\n",
                record_to.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    /// Records every invocation's full argument list, one line per run, arguments separated by
    /// a tab, then exits 0 having written nothing.
    #[cfg(unix)]
    fn args_recording_fake_handbrake_script(
        dir: &std::path::Path,
        record_to: &std::path::Path,
    ) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join("hb-all-args.sh");
        std::fs::write(
            &p,
            format!(
                "#!/bin/sh\nIFS=\"$(printf '\\t')\"\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
                record_to.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    /// A preset file with one custom preset named `name`, shaped like a HandBrake 1.11.2 export.
    fn write_preset_file(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
        let p = dir.join("presets.json");
        std::fs::write(
            &p,
            format!(
                r#"{{"PresetList":[{{"PresetName":"{name}","Type":1,"Folder":false,"FileFormat":"av_mkv","VideoEncoder":"x265_10bit"}}],"VersionMajor":79}}"#
            ),
        )
        .unwrap();
        p
    }

    fn import(path: &std::path::Path, builtins: &[&str]) -> crate::handbrake::PresetImport {
        crate::handbrake::PresetImport {
            path: path.to_path_buf(),
            builtins: builtins.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    #[cfg(unix)]
    fn the_encode_passes_the_preset_file_exactly_when_one_is_configured() {
        // A custom preset only loads with `--preset-import-file`; `-Z <name>` alone answers
        // "Invalid preset". Without a configured file nothing may change.
        for configured in [false, true] {
            let (ctx, _sink, _disposer) = test_ctx(test_conn());
            let dir = tempfile::tempdir().unwrap();
            let record = dir.path().join("args.txt");
            let script = args_recording_fake_handbrake_script(dir.path(), &record);
            set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
            set_setting(&ctx.db, "preset", "data");
            let file = write_preset_file(dir.path(), "data");
            if configured {
                ctx.preset_import
                    .set(import(&file, &["Fast 1080p30"]))
                    .unwrap();
            } else {
                // Without a file, "data" is just a name; give it a built-in name instead so the
                // run reaches the spawn.
                set_setting(&ctx.db, "preset", "Fast 1080p30");
            }
            let src = real_source(dir.path(), "a.wmv");
            let out = dir.path().join("a.mkv");
            queue_job(
                &ctx.db,
                "j1",
                src.to_str().unwrap(),
                out.to_str().unwrap(),
                1000,
            );

            process_queue(&ctx);

            let recorded = std::fs::read_to_string(&record).expect("the stub ran");
            let args: Vec<&str> = recorded.trim_end().split('\t').collect();
            let flag = args.iter().position(|a| *a == "--preset-import-file");
            if configured {
                let i = flag.expect("the flag is passed when a file is configured");
                assert_eq!(args[i + 1], file.to_str().unwrap());
            } else {
                assert_eq!(flag, None, "no file configured, no flag: {args:?}");
            }
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_preset_file_that_cannot_serve_the_jobs_preset_books_environment_without_spawning() {
        // HandBrake re-reads the file on every run and silently skips one it cannot parse (exit
        // 0), so its own failure is a 21 KB stderr ending in the preset list, classified Unknown.
        // ConvertBar checks first and books an Environment error that says what is wrong.
        enum Case {
            FileDeleted,
            PresetRemoved,
            CollidesWithBuiltin,
        }
        for case in [
            Case::FileDeleted,
            Case::PresetRemoved,
            Case::CollidesWithBuiltin,
        ] {
            let (ctx, _sink, _disposer) = test_ctx(test_conn());
            let dir = tempfile::tempdir().unwrap();
            let record = dir.path().join("args.txt");
            let script = args_recording_fake_handbrake_script(dir.path(), &record);
            set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
            set_setting(&ctx.db, "preset", "data");
            let file = write_preset_file(dir.path(), "data");
            let (builtins, want_in_message): (&[&str], String) = match case {
                // Each arm names the file AND says which of the three things is wrong.
                Case::FileDeleted => {
                    std::fs::remove_file(&file).unwrap();
                    (&["Fast 1080p30"], "cannot be read".to_string())
                }
                Case::PresetRemoved => {
                    write_preset_file(dir.path(), "something else");
                    (&["Fast 1080p30"], "neither in the preset file".to_string())
                }
                Case::CollidesWithBuiltin => (&["data"], "built-in".to_string()),
            };
            ctx.preset_import.set(import(&file, builtins)).unwrap();
            let src = real_source(dir.path(), "a.wmv");
            let out = dir.path().join("a.mkv");
            queue_job(
                &ctx.db,
                "j1",
                src.to_str().unwrap(),
                out.to_str().unwrap(),
                1000,
            );

            process_queue(&ctx);

            let (status, message) = job_row(&ctx.db, "j1");
            assert_eq!(status, "error");
            let message = message.unwrap_or_default();
            assert!(
                message.contains(&want_in_message),
                "the message says what is wrong: {message}"
            );
            assert!(
                message.contains(&file.to_string_lossy().to_string()),
                "the message names the file: {message}"
            );
            assert_eq!(class_of(&ctx.db, "j1").as_deref(), Some("environment"));
            assert!(!record.exists(), "HandBrake must never be spawned");
        }
    }

    #[test]
    #[cfg(unix)]
    fn handbrake_writes_to_the_stored_extension_and_an_in_place_mkv_job_to_an_mkv_temp() {
        // HandBrake picks the container from `-o`'s extension. A distinct job must write to its
        // stored output name as-is, and an in-place MKV job to an `.mkv` temp: an `.mp4` temp
        // would make HandBrake write MP4, and the rename would then put MP4 bytes under `.mkv`.
        let (ctx, _sink, _disposer) = test_ctx(test_conn());
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("outputs.txt");
        let script = output_recording_fake_handbrake_script(dir.path(), &record);
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());

        let distinct_src = real_source(dir.path(), "talk.wmv");
        let distinct_out = dir.path().join("talk.mkv");
        queue_job(
            &ctx.db,
            "distinct",
            distinct_src.to_str().unwrap(),
            distinct_out.to_str().unwrap(),
            1000,
        );
        let in_place = real_source(dir.path(), "movie.mkv");
        let in_place = in_place.to_str().unwrap();
        queue_job(&ctx.db, "in-place", in_place, in_place, 1000);

        process_queue(&ctx);

        let recorded = std::fs::read_to_string(&record).expect("the stub ran");
        // Both rows share queue_order 0, so the encode order is unspecified: compare as a set.
        let mut outputs: Vec<String> = recorded.lines().map(str::to_string).collect();
        outputs.sort();
        let mut expected = vec![
            distinct_out.to_string_lossy().to_string(),
            dir.path()
                .join(".movie.convertbar-tmp.mkv")
                .to_string_lossy()
                .to_string(),
        ];
        expected.sort();
        assert_eq!(outputs, expected);
    }

    #[test]
    fn recover_interrupted_jobs_removes_a_distinct_output_and_keeps_the_source() {
        // A normal (distinct-output) interrupted job: the partial output is removed, the source is
        // untouched, and the job is requeued.
        let conn = Connection::open_in_memory().unwrap();
        crate::db::init_db(&conn).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("in.mkv");
        let output = dir.path().join("in.h265.mp4");
        std::fs::write(&source, b"src").unwrap();
        std::fs::write(&output, b"partial").unwrap();
        conn.execute(
            "INSERT INTO jobs (id, source_path, output_path, preset, status, queue_order, created_at)
             VALUES ('j', ?1, ?2, 'p', 'paused', 0, '2020-01-01T00:00:00Z')",
            params![source.to_str().unwrap(), output.to_str().unwrap()],
        ).unwrap();

        // Remote rows whose host paths happen to exist here too: a distinct output, and an
        // in-place job's temp sibling. Both name files on the host, so both local files survive.
        let remote_out = dir.path().join("remote.h265.mkv");
        let remote_in_place = dir.path().join("remote.mkv");
        let remote_temp = dir.path().join(".remote.convertbar-tmp.mkv");
        for f in [&remote_out, &remote_in_place, &remote_temp] {
            std::fs::write(f, b"a local file").unwrap();
        }
        conn.execute(
            "INSERT INTO jobs (id, source_path, output_path, preset, status, queue_order,
                               created_at, remote_host)
             VALUES ('r', '/elsewhere/remote.wmv', ?1, 'p', 'encoding', 1,
                     '2020-01-01T00:00:00Z', 'unraid'),
                    ('ri', ?2, ?2, 'p', 'paused', 2, '2020-01-01T00:00:00Z', 'unraid')",
            params![
                remote_out.to_str().unwrap(),
                remote_in_place.to_str().unwrap()
            ],
        )
        .unwrap();

        recover_interrupted_jobs(&conn);

        assert!(source.exists(), "the source is never touched");
        assert!(!output.exists(), "the partial output is removed");
        for f in [&remote_out, &remote_in_place, &remote_temp] {
            assert!(
                f.exists(),
                "nothing local is deleted for a remote row: {f:?}"
            );
        }
        for id in ["j", "r", "ri"] {
            let status: String = conn
                .query_row("SELECT status FROM jobs WHERE id=?1", [id], |r| r.get(0))
                .unwrap();
            assert_eq!(status, "queued", "{id}");
        }
    }

    #[test]
    fn recovery_clears_the_stamp_so_a_pre_claim_error_reports_no_duration() {
        // The regression this exists for: an encode stamped Monday 22:00, a crash, a source
        // the user then deletes, a relaunch Tuesday. Recovery re-queues the job, and the
        // vanished-source gate errors it BEFORE the claim — so nothing re-stamps. A stale
        // stamp plus a fresh completed_at reads as a 12-hour encode that never happened.
        //
        // AbsentLocator, not the default PanickingLocator: process_queue resolves the
        // HandBrake path before reaching the vanished-source gate, so this test must
        // declare that it lives in the no-HandBrake world.
        let (ctx, _sink, _disposer) =
            test_ctx_with_locator(test_conn(), Arc::new(crate::handbrake::AbsentLocator));
        let dir = tempfile::tempdir().unwrap();
        // Deliberately never created on disk — this is the vanished source.
        let src = dir.path().join("gone.mp4");
        let out = dir.path().join("gone-conv.mp4");
        queue_job(
            &ctx.db,
            "j1",
            src.to_str().unwrap(),
            out.to_str().unwrap(),
            1000,
        );
        // The interrupted first attempt: stamped, left 'encoding' by the crash.
        ctx.db
            .lock()
            .unwrap()
            .execute(
                "UPDATE jobs SET status = 'encoding', started_at = '2026-08-01T22:00:00+00:00'
                 WHERE id = 'j1'",
                [],
            )
            .unwrap();

        recover_interrupted_jobs(&ctx.db.lock().unwrap());

        assert_eq!(
            started_at_of(&ctx.db, "j1"),
            None,
            "recovery returns the job to 'queued', so the abandoned attempt's start time \
             must not survive into the next one"
        );

        *ctx.converter.is_running.lock().unwrap() = true;
        process_queue(&ctx);

        let (status, _msg) = job_row(&ctx.db, "j1");
        assert_eq!(status, "error", "the vanished source fails the job");
        assert_eq!(
            started_at_of(&ctx.db, "j1"),
            None,
            "a job that errored before ever being claimed has no encode duration to report"
        );
    }

    #[test]
    fn a_recovered_job_restamps_when_it_is_claimed_again() {
        // The other half: clearing on recovery must not leave the retry unmeasured.
        let (ctx, _sink, _disposer) = test_ctx(test_conn());
        queue_job(&ctx.db, "j1", "/src/a.mkv", "/out/a.mp4", 1000);
        ctx.db
            .lock()
            .unwrap()
            .execute(
                "UPDATE jobs SET status = 'encoding', started_at = '2026-08-01T22:00:00+00:00'
                 WHERE id = 'j1'",
                [],
            )
            .unwrap();

        recover_interrupted_jobs(&ctx.db.lock().unwrap());
        claim_job(&ctx.db.lock().unwrap(), "j1");

        let stamped = started_at_of(&ctx.db, "j1").expect("the re-claim stamps a fresh start");
        assert_ne!(
            stamped, "2026-08-01T22:00:00+00:00",
            "the retry is measured from its own start, not the abandoned attempt's"
        );
    }

    #[test]
    fn queue_paused_round_trips_and_defaults_false() {
        let conn = Connection::open_in_memory().unwrap();
        crate::db::init_db(&conn).unwrap();
        // Absent row -> false (no seed, existing DBs need no migration).
        assert!(!is_queue_paused(&conn));
        set_queue_paused(&conn, true);
        assert!(is_queue_paused(&conn));
        set_queue_paused(&conn, false);
        assert!(!is_queue_paused(&conn));
    }

    #[test]
    fn should_auto_resume_only_when_queued_and_not_paused() {
        assert!(
            should_auto_resume(true, false),
            "queued + not paused -> auto-start"
        );
        assert!(
            !should_auto_resume(true, true),
            "a remembered pause blocks auto-start"
        );
        assert!(
            !should_auto_resume(false, false),
            "nothing queued -> nothing to start"
        );
        assert!(!should_auto_resume(false, true));
    }

    // A stand-in for HandBrakeCLI that writes a small non-empty output (the last CLI arg, like -o)
    // and exits 0 — a job that completes successfully, so process_queue reaches its success/cleanup
    // and pause-after-current path.
    fn successful_fake_handbrake_script(dir: &std::path::Path) -> std::path::PathBuf {
        #[cfg(windows)]
        {
            let p = dir.join("hb-ok.cmd");
            std::fs::write(
                &p,
                "@echo off\r\n:loop\r\nif not \"%~2\"==\"\" (\r\nshift\r\ngoto loop\r\n)\r\necho done> \"%~1\"\r\nexit /b 0\r\n",
            )
            .unwrap();
            p
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            let p = dir.join("hb-ok.sh");
            std::fs::write(
                &p,
                "#!/bin/sh\nfor a; do out=\"$a\"; done\necho done > \"$out\"\nexit 0\n",
            )
            .unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        }
    }

    #[test]
    fn only_a_definitive_stat_condemns_a_source() {
        assert!(
            source_is_confirmed_missing(Ok(false)),
            "a clean stat saying the file is not there is the one case that fails the job"
        );
        assert!(
            !source_is_confirmed_missing(Ok(true)),
            "a file that is there is never condemned"
        );
        assert!(
            !source_is_confirmed_missing(Err(std::io::Error::from(
                std::io::ErrorKind::PermissionDenied
            ))),
            "an unreadable parent directory means we cannot tell — fail open rather than \
             report a file that exists as gone"
        );
    }

    #[test]
    fn a_vanished_source_fails_the_job_without_starting_handbrake() {
        // A queued file can be moved, trashed, or consumed by another tool before its turn.
        // Handing the dead path to HandBrakeCLI produces a failure whose reason is buried in a
        // stderr dump, so the queue must stat the source first and fail the job with a message
        // that says what actually happened.
        let (ctx, _sink, _disposer) = test_ctx(test_conn());

        let dir = tempfile::tempdir().unwrap();
        // A fake that DOES write its output: if the guard let the spawn through, out.mp4 exists
        // and the job ends 'done' — so the assertions below can only pass if nothing was started.
        let script = successful_fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        let gone = dir.path().join("gone.mp4"); // deliberately never created
        let out = dir.path().join("out.mp4");
        queue_job(
            &ctx.db,
            "j1",
            gone.to_str().unwrap(),
            out.to_str().unwrap(),
            1000,
        );

        process_queue(&ctx);

        let (status, msg) = job_row(&ctx.db, "j1");
        assert_eq!(status, "error", "a vanished source fails the job");
        assert!(
            msg.unwrap().contains("Source file no longer exists"),
            "the history entry must name the real reason, not HandBrake's stderr"
        );
        assert!(
            !out.exists(),
            "HandBrakeCLI must never be started for a source that is gone"
        );
    }

    #[test]
    fn a_vanished_source_is_recorded_without_a_notification() {
        // The user removed the file themselves, so the history entry is the whole story — a
        // desktop notification would just be noise. record_job_error_quiet (not record_job_error)
        // is the vanished-source path, so TestSink must record zero notifications.
        let (ctx, sink, _disposer) = test_ctx(test_conn());
        // Per-file notifications ON — the setting that makes every other failure path notify.
        set_setting(&ctx.db, "notifications_per_file", "true");

        let dir = tempfile::tempdir().unwrap();
        let script = successful_fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        let gone = dir.path().join("gone.mp4"); // deliberately never created
        queue_job(
            &ctx.db,
            "j1",
            gone.to_str().unwrap(),
            dir.path().join("out.mp4").to_str().unwrap(),
            1000,
        );

        process_queue(&ctx);

        assert_eq!(
            job_row(&ctx.db, "j1").0,
            "error",
            "the job still fails — it is only the notification that is suppressed"
        );
        assert_eq!(
            class_of(&ctx.db, "j1").as_deref(),
            Some("environment"),
            "a vanished source is structurally known to be Environment — never BadSource, \
             since we never got the chance to read the file ourselves"
        );
        assert!(
            sink.notifications.lock().unwrap().is_empty(),
            "the vanished-source path must never notify, even with notifications_per_file on"
        );
    }

    #[test]
    fn pause_after_current_firing_persists_queue_paused() {
        // When "Pause after this" is armed, the job completes and the queue stops — and that stop
        // must be REMEMBERED (queue_paused persisted) so the next launch does not auto-resume.
        let (ctx, _sink, _disposer) = test_ctx(test_conn());
        set_setting(&ctx.db, "cleanup_mode", "delete"); // keep cleanup filesystem-local (no Trash)
        let dir = tempfile::tempdir().unwrap();
        let script = successful_fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        let src = dir.path().join("in.mp4");
        std::fs::write(&src, b"0123456789").unwrap(); // real source (10 bytes) so cleanup/metadata work
        let out = dir.path().join("out.mp4");
        queue_job(
            &ctx.db,
            "j1",
            src.to_str().unwrap(),
            out.to_str().unwrap(),
            10,
        );
        // Arm "pause after this" before the run.
        *ctx.converter.pause_after_current.lock().unwrap() = true;

        process_queue(&ctx);

        assert_eq!(job_row(&ctx.db, "j1").0, "done", "the job completes");
        assert!(
            is_queue_paused(&ctx.db.lock().unwrap()),
            "pause-after-current firing must persist the paused state"
        );
    }

    #[test]
    fn successful_encode_notifies_with_the_file_name_when_notifications_are_enabled() {
        // `test_conn` disables per-file notifications so unrelated tests aren't distracted by
        // them; this test turns the setting back on to pin the positive case a sibling of
        // `pause_after_current_firing_persists_queue_paused` doesn't cover: a successful encode
        // notifies, and the notification body names the file.
        let (ctx, sink, _disposer) = test_ctx(test_conn());
        set_setting(&ctx.db, "notifications_per_file", "true");
        set_setting(&ctx.db, "cleanup_mode", "delete"); // keep cleanup filesystem-local (no Trash)
        let dir = tempfile::tempdir().unwrap();
        let script = successful_fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        let src = dir.path().join("in.mp4");
        std::fs::write(&src, b"0123456789").unwrap(); // real source (10 bytes) so cleanup/metadata work
        let out = dir.path().join("out.mp4");
        queue_job(
            &ctx.db,
            "j1",
            src.to_str().unwrap(),
            out.to_str().unwrap(),
            10,
        );

        process_queue(&ctx);

        assert_eq!(job_row(&ctx.db, "j1").0, "done", "the job completes");
        let notifications = sink.notifications.lock().unwrap();
        assert!(
            notifications
                .iter()
                .any(|(_, body)| body.contains("in.mp4")),
            "a successful encode must notify with the file name, got: {notifications:?}"
        );
    }

    // The v2.0.0 field regression. macOS refused the Trash Apple Event (the app's Automation
    // grant is pinned to a cdhash that every unsigned rebuild changes), `trash::delete`
    // returned Err — and the swallowed `let _ =` still wrote status='done',
    // kept_file='converted' and a positive space_saved while BOTH files sat on disk. Seven
    // jobs recorded ~1.1 GB "saved" that was never freed; the only way to notice was to go
    // look at the folder. A cleanup that did not happen is a failed job, not a silent one.
    #[test]
    fn a_failed_trash_of_the_original_errors_instead_of_claiming_a_false_success() {
        let (ctx, _sink) =
            test_ctx_with_disposer(test_conn(), Arc::new(crate::dispose::FailingDisposer));
        set_setting(&ctx.db, "cleanup_mode", "trash");
        let dir = tempfile::tempdir().unwrap();
        let script = successful_fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        let src = dir.path().join("in.mp4");
        std::fs::write(&src, b"0123456789").unwrap(); // 10 bytes; the fake encode writes fewer
        let out = dir.path().join("out.mp4");
        queue_job(
            &ctx.db,
            "j1",
            src.to_str().unwrap(),
            out.to_str().unwrap(),
            10,
        );

        process_queue(&ctx);

        let (status, msg) = job_row(&ctx.db, "j1");
        assert_eq!(
            status, "error",
            "a job whose original is still on disk has not done what 'done' promises"
        );
        let msg = msg.unwrap_or_default();
        assert!(
            msg.contains("original") && msg.contains("both files remain"),
            "history must say WHAT is wrong on disk, not just that something failed — got: {msg}"
        );
        assert_eq!(
            class_of(&ctx.db, "j1").as_deref(),
            Some("environment"),
            "a refused Trash operation is the environment's fault, never the file's"
        );
        assert!(
            src.exists() && out.exists(),
            "fixture check: both files remaining IS the condition under test"
        );
        assert_eq!(
            saved_of(&ctx.db, "j1"),
            None,
            "nothing was freed, so the run must not book space_saved — the false 1.1 GB \
             total is what hid this bug for a whole queue"
        );
    }

    // The mirror: when the re-encode LOSES, the loser is the new file. A failed disposal
    // there leaves a stray output beside the original, so it fails the same contract.
    #[test]
    fn a_failed_trash_of_the_larger_reencode_errors_too() {
        let (ctx, _sink) =
            test_ctx_with_disposer(test_conn(), Arc::new(crate::dispose::FailingDisposer));
        set_setting(&ctx.db, "cleanup_mode", "trash");
        let dir = tempfile::tempdir().unwrap();
        let script = successful_fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        let src = dir.path().join("in.mp4");
        std::fs::write(&src, b"0").unwrap(); // 1 byte, so the larger fake encode loses
        let out = dir.path().join("out.mp4");
        queue_job(
            &ctx.db,
            "j1",
            src.to_str().unwrap(),
            out.to_str().unwrap(),
            1,
        );

        process_queue(&ctx);

        let (status, msg) = job_row(&ctx.db, "j1");
        assert_eq!(
            status, "error",
            "'skipped' claims the pointless output was cleaned up — it is still there"
        );
        assert!(
            msg.unwrap_or_default().contains("re-encode"),
            "the message must name the file that is stuck, not the one we kept"
        );
        assert!(src.exists() && out.exists(), "fixture check");
    }

    // The verdict comes from the filesystem, not from the primitive's bool. A source that is
    // gone by the time we look satisfies the contract however the delete call reported — else
    // an already-vanished source would be reported as a cleanup failure it isn't.
    #[test]
    fn a_disposer_that_reports_failure_but_removed_the_file_still_completes() {
        let (ctx, _sink) =
            test_ctx_with_disposer(test_conn(), Arc::new(crate::dispose::LyingDisposer));
        set_setting(&ctx.db, "cleanup_mode", "trash");
        let dir = tempfile::tempdir().unwrap();
        let script = successful_fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        let src = dir.path().join("in.mp4");
        std::fs::write(&src, b"0123456789").unwrap();
        let out = dir.path().join("out.mp4");
        queue_job(
            &ctx.db,
            "j1",
            src.to_str().unwrap(),
            out.to_str().unwrap(),
            10,
        );

        process_queue(&ctx);

        assert_eq!(
            job_row(&ctx.db, "j1").0,
            "done",
            "the original is gone, which is all 'done' promises"
        );
        assert!(!src.exists(), "fixture check: the disposer did delete it");
        // Derived from the encode's real size, never a literal: the fake script writes
        // "done\n" on Unix but "done\r\n" on Windows, so a hardcoded delta is a
        // platform-dependent failure rather than a statement about the behavior.
        let encoded = std::fs::metadata(&out).unwrap().len() as i64;
        assert_eq!(
            saved_of(&ctx.db, "j1"),
            Some(10 - encoded),
            "space_saved must be the real delta between the 10-byte source and the encode"
        );
    }

    #[test]
    fn keep_leaves_both_files_and_records_the_normal_space_saved() {
        // Keep is an evaluation mode: the user verifies the encode, deletes originals by
        // hand, then switches to Delete. So space_saved keeps its usual value — it records
        // how much the encode OPTIMIZED, not how many bytes were freed. Zeroing it would
        // blank the one number the user is evaluating.
        let (ctx, _sink, disposer) = test_ctx(test_conn());

        let dir = tempfile::tempdir().unwrap();
        let script = successful_fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        set_setting(&ctx.db, "cleanup_mode", "keep");

        let source = real_source(dir.path(), "movie.mkv");
        let out = dir.path().join("movie.mp4");
        // 1000 is far bigger than the fake encode's few-byte output, so the re-encode wins.
        queue_job(
            &ctx.db,
            "j1",
            source.to_str().unwrap(),
            out.to_str().unwrap(),
            1000,
        );

        process_queue(&ctx);

        assert!(source.exists(), "keep must not remove the source");
        assert!(out.exists(), "keep must not remove the output");
        assert!(
            disposer.0.lock().unwrap().is_empty(),
            "nothing may be routed to the disposer under keep"
        );

        let (status, error) = job_row(&ctx.db, "j1");
        assert_eq!(status, "done");
        assert_eq!(
            error, None,
            "a keep job that left both files as designed is not an error"
        );
        // Derived from the encode's real size, never a literal: the fake script writes
        // "done\n" on Unix but "done\r\n" on Windows.
        let encoded = std::fs::metadata(&out).unwrap().len() as i64;
        assert_eq!(
            saved_of(&ctx.db, "j1"),
            Some(1000 - encoded),
            "keep must record the same delta delete would, even though nothing was disposed"
        );
    }

    #[test]
    fn keep_with_a_larger_output_keeps_both_and_still_records_skipped() {
        let (ctx, _sink, disposer) = test_ctx(test_conn());

        let dir = tempfile::tempdir().unwrap();
        let script = successful_fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        set_setting(&ctx.db, "cleanup_mode", "keep");

        let source = real_source(dir.path(), "movie.mkv");
        let out = dir.path().join("movie.mp4");
        // 3 bytes is smaller than the fake encode's output (5-6 bytes), so the re-encode loses.
        queue_job(
            &ctx.db,
            "j1",
            source.to_str().unwrap(),
            out.to_str().unwrap(),
            3,
        );

        process_queue(&ctx);

        assert!(source.exists());
        assert!(out.exists(), "even a losing output survives under keep");
        assert!(disposer.0.lock().unwrap().is_empty());

        let (status, error) = job_row(&ctx.db, "j1");
        assert_eq!(status, "skipped");
        assert_eq!(
            error, None,
            "a keep job that left both files as designed is not an error"
        );
        // The negative delta, identical to what delete would record for the same sizes: keep
        // changed the disposal and nothing else.
        let encoded = std::fs::metadata(&out).unwrap().len() as i64;
        assert_eq!(saved_of(&ctx.db, "j1"), Some(3 - encoded));
    }

    // The end-to-end counterpart to `in_place_action_never_disposes_under_keep`: that test only
    // checks the pure mapping, which is why the row mis-record this pins (Finding 1 of a later
    // Fable adversarial-review pass) was invisible to it — the wrong record is produced
    // downstream, in process_queue itself. Output IS source for an in-place job, so "keep both"
    // is impossible; in_place_action maps every KeptFile variant to RemoveTemp under keep,
    // discarding the temp unconditionally. Recording ANY row here — even one that correctly said
    // kept_file = "original" — would still fingerprint the untouched source via
    // record_source_identity and permanently hide it from future scans as AlreadyConverted (see
    // cheap_skip_reason in queue_ops.rs). The fix deletes the row entirely instead.
    #[test]
    fn in_place_keep_discards_the_temp_and_leaves_no_row_behind() {
        let (ctx, _sink, disposer) = test_ctx(test_conn());

        let dir = tempfile::tempdir().unwrap();
        let script = successful_fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        set_setting(&ctx.db, "cleanup_mode", "keep");

        let source = real_source(dir.path(), "movie.mkv"); // 10 real bytes on disk
        let original_bytes = std::fs::read(&source).unwrap();
        let p = source.to_str().unwrap();
        // in-place: output_path == source_path. The fake encode's few-byte output is smaller
        // than the 10-byte source, so decide_cleanup says KeptFile::Converted — the exact case
        // Finding 1 was about.
        queue_job(&ctx.db, "j1", p, p, 10);

        process_queue(&ctx);

        assert_eq!(
            std::fs::read(&source).unwrap(),
            original_bytes,
            "the source must survive byte-identical; in-place + keep never touches it"
        );
        let temp = in_place_temp_path(p);
        assert!(
            !temp.exists(),
            "the temp must be discarded, not left as a .convertbar-tmp. leftover"
        );
        assert!(
            disposer.0.lock().unwrap().is_empty(),
            "nothing may be routed to the disposer under keep"
        );

        assert!(
            !job_exists(&ctx.db, "j1"),
            "THE POINT OF THIS TEST: no row may survive an in-place + keep completion, done or \
             otherwise — any recorded row would fingerprint the untouched source and hide it \
             from every future scan as AlreadyConverted"
        );
    }

    // A stand-in for HandBrakeCLI that succeeds like successful_fake_handbrake_script, but takes
    // a beat before finishing — long enough for a test to observe the job sitting 'encoding' and
    // change a setting while it is genuinely mid-flight, short enough not to slow the suite down.
    // Unlike slow_fake_handbrake_script, nothing here ever kills this process early, so the
    // grandchild-pipe concern that rules out `ping`/`timeout` for THAT script (see its comment)
    // does not apply — the process is always allowed to exit on its own.
    fn delayed_success_fake_handbrake_script(dir: &std::path::Path) -> std::path::PathBuf {
        #[cfg(windows)]
        {
            let p = dir.join("hb-delayed-ok.cmd");
            std::fs::write(
                &p,
                "@echo off\r\n:loop\r\nif not \"%~2\"==\"\" (\r\nshift\r\ngoto loop\r\n)\r\nping -n 2 127.0.0.1 >nul\r\necho done> \"%~1\"\r\nexit /b 0\r\n",
            )
            .unwrap();
            p
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            let p = dir.join("hb-delayed-ok.sh");
            std::fs::write(
                &p,
                "#!/bin/sh\nfor a; do out=\"$a\"; done\nsleep 1\necho done > \"$out\"\nexit 0\n",
            )
            .unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        }
    }

    // Finding 1 of the final-review pass, part one: converter.rs used to capture cleanup_mode
    // ONCE at job pickup and never look at it again. A job already encoding when the user
    // clicked "Keep both files" would still apply the STALE, pre-encode mode at completion —
    // for an in-place job that meant `in_place_action(Converted, "delete")` ->
    // RenameTempOverSource, permanently overwriting (destroying) the original the user had just
    // asked to keep. `bcc0bae` fixed that by re-reading cleanup_mode fresh right before the
    // cleanup decision, which closes the ENTIRE duration of the encode.
    //
    // That fix correctly discards the temp (RemoveTemp) and leaves the source untouched, but it
    // still recorded a 'done' row with kept_file/converted_size/space_saved describing a
    // conversion that never happened, and fingerprinted the untouched source via
    // record_source_identity — which cheap_skip_reason's identity check (queue_ops.rs) treats
    // as unconditional proof the file is already converted, forever (even after switching back
    // to Delete). THIS test pins the completion side of that fix from a second-round Fable
    // review: the row must be deleted, not recorded, leaving nothing to lie about and nothing to
    // falsely fingerprint. See the sibling test below for the re-add-after-Delete half.
    #[test]
    fn cleanup_mode_switched_to_keep_mid_encode_leaves_no_row_behind() {
        let (ctx, _sink, _disposer) = test_ctx(test_conn());
        // Stale mode AT PICKUP: if the earlier fix regressed, this is what the job would
        // destructively apply at completion despite the switch to "keep" below.
        set_setting(&ctx.db, "cleanup_mode", "delete");

        let dir = tempfile::tempdir().unwrap();
        let script = delayed_success_fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        let src = real_source(dir.path(), "clip.mp4"); // 10 real bytes on disk
        let original_bytes = std::fs::read(&src).unwrap();
        let p = src.to_str().unwrap();
        // in-place: output_path == source_path. The fake encode's few-byte output is smaller
        // than the 10-byte source, so decide_cleanup would say KeptFile::Converted — the exact
        // decision that "delete" mode would apply destructively, and that "keep" must discard
        // via RemoveTemp instead of recording.
        queue_job(&ctx.db, "j1", p, p, 10);

        run_queue(ctx.clone());
        wait_until("the fake encode to be running", || {
            job_row(&ctx.db, "j1").0 == "encoding"
        });

        // The switch happens WHILE the job above is mid-encode — after pickup captured the old
        // mode, before the job reaches its cleanup decision.
        crate::settings_ops::update_setting(&ctx, "cleanup_mode", "keep").unwrap();

        wait_until("the queue thread to finish", || {
            !*ctx.converter.is_running.lock().unwrap()
        });

        assert!(
            !job_exists(&ctx.db, "j1"),
            "THE POINT OF THIS TEST: the completion backstop must delete the row entirely, not \
             record a 'done' row that lies about a conversion that never happened and \
             fingerprints the untouched source, permanently hiding it from future scans"
        );
        assert_eq!(
            std::fs::read(&src).unwrap(),
            original_bytes,
            "the original must survive byte-identical: a job that was 'encoding' under 'delete' \
             when the user switched to 'keep' must honor the switch, not the stale mode captured \
             at pickup"
        );
        let temp = in_place_temp_path(p);
        assert!(
            !temp.exists(),
            "keep discards a winning in-place re-encode (RemoveTemp) rather than leaving a temp \
             sibling around — this is a wasted encode, not a kept second file"
        );
    }

    // Finding 1, part two: with the row gone and no fingerprint recorded (previous test), the
    // file must be fully eligible for conversion again once the user switches back to Delete —
    // not silently skipped forever. Before this fix, record_source_identity stamped the
    // untouched source's (size, mtime) onto the wrongly-recorded 'done' row, and
    // cheap_skip_reason's identity check is unconditional, so the file was skipped as
    // AlreadyConverted on every future add/scan, including after switching back to Delete. With
    // the row deleted, add_files must queue it like any other unconverted file, and a second run
    // must actually convert it in place.
    #[test]
    fn file_dropped_by_keep_backstop_converts_after_switching_back_to_delete() {
        let (ctx, _sink, _disposer) = test_ctx(test_conn());
        set_setting(&ctx.db, "cleanup_mode", "delete");

        let dir = tempfile::tempdir().unwrap();
        let script = delayed_success_fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        let src = real_source(dir.path(), "clip.mp4");
        let p = src.to_str().unwrap();

        // A literal empty suffix keeps this preset in place for an `.mp4` source. Intake still
        // needs the preset's metadata for the output's container (ADR 0004), and the fake
        // encoder cannot answer `--preset-export`, so the cache is seeded (container mp4).
        crate::handbrake::seed_preset_cache(&ctx);
        let preset: String = ctx
            .db
            .lock()
            .unwrap()
            .query_row("SELECT value FROM settings WHERE key = 'preset'", [], |r| {
                r.get(0)
            })
            .unwrap();
        crate::settings_ops::set_preset_suffix(&ctx, &preset, "").unwrap();

        queue_job(&ctx.db, "j1", p, p, 10);

        run_queue(ctx.clone());
        wait_until("the fake encode to be running", || {
            job_row(&ctx.db, "j1").0 == "encoding"
        });
        crate::settings_ops::update_setting(&ctx, "cleanup_mode", "keep").unwrap();
        wait_until("the first run to finish", || {
            !*ctx.converter.is_running.lock().unwrap()
        });
        assert!(
            !job_exists(&ctx.db, "j1"),
            "setup: the keep backstop must have dropped the first job's row"
        );

        // The escape hatch the fix promises: switch back to Delete...
        crate::settings_ops::update_setting(&ctx, "cleanup_mode", "delete").unwrap();

        // ...and re-add the SAME file.
        let add_result = crate::queue_ops::add_files(&ctx, &[p.to_string()]).unwrap();
        assert_eq!(
            add_result.added.len(),
            1,
            "THE POINT OF THIS TEST: no fingerprint survived the backstop, so re-adding the \
             same file must queue it again, not silently skip it as AlreadyConverted \
             (skipped: {:?})",
            add_result.skipped
        );

        run_queue(ctx.clone());
        wait_until("the second run to finish", || {
            !*ctx.converter.is_running.lock().unwrap()
        });

        let new_id = add_result.added[0].id.clone();
        let (status, error) = job_row(&ctx.db, &new_id);
        assert_eq!(
            status, "done",
            "the file must actually convert this time under Delete (error: {error:?})"
        );
    }

    #[test]
    fn claim_queue_slot_refuses_while_an_update_is_installing() {
        // Both sides serialize on the same is_running mutex, so the gate is atomic rather
        // than check-then-act.
        let converter = ConverterState::new();
        converter
            .installing
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(!claim_queue_slot(&converter));
        assert!(
            !*converter.is_running.lock().unwrap(),
            "a refused claim must not leave is_running set"
        );

        converter
            .installing
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(claim_queue_slot(&converter));
        assert!(*converter.is_running.lock().unwrap());
        assert!(
            !claim_queue_slot(&converter),
            "second claim is refused while running"
        );
    }
    /// A stand-in for HandBrakeCLI that records the nice value it was given, then exits.
    /// `ps -o nice=` is used rather than /proc so the same script works on macOS and Linux.
    ///
    /// The `sleep 0.2` closes a race: the parent sets the priority just *after* spawn, so a stub
    /// that measured itself immediately would be sampling concurrently with the call it is meant
    /// to observe. The parent path is a match plus one syscall against the child's execve, so the
    /// parent wins in practice — but "in practice" is how flaky CI tests are written.
    #[cfg(unix)]
    fn nice_recording_fake_handbrake_script(
        dir: &std::path::Path,
        record_to: &std::path::Path,
    ) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join("hb-nice.sh");
        std::fs::write(
            &p,
            format!(
                "#!/bin/sh\nsleep 0.2\nps -o nice= -p $$ | tr -d ' ' > {}\nexit 0\n",
                record_to.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    /// Proves `process_queue` actually reads the setting and applies it to the process it
    /// spawned — Task 1's unit tests only prove the mechanism works when called directly.
    ///
    /// `low` is asserted rather than `idle` because `low` is nice 10 on both Unix platforms,
    /// while `idle` is a non-nice background class on macOS that this probe cannot see.
    #[test]
    #[cfg(unix)]
    fn process_queue_applies_the_configured_priority_to_the_child() {
        let (ctx, _sink, _disposer) = test_ctx(test_conn());

        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("nice.txt");
        let script = nice_recording_fake_handbrake_script(dir.path(), &record);
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        set_setting(&ctx.db, "encode_priority", "low");

        let src = real_source(dir.path(), "a.mp4");
        let out = dir.path().join("out.mp4");
        queue_job(
            &ctx.db,
            "j1",
            src.to_str().unwrap(),
            out.to_str().unwrap(),
            1000,
        );

        process_queue(&ctx);

        let recorded = std::fs::read_to_string(&record)
            .expect("the stub ran and recorded its nice value")
            .trim()
            .to_string();
        assert_eq!(
            recorded, "10",
            "the encode must run at the configured priority, not the parent's"
        );
    }

    /// The default path must be untouched: a user who never opens Settings gets exactly the
    /// spawn behavior they had before this feature existed.
    #[test]
    #[cfg(unix)]
    fn process_queue_leaves_the_child_at_the_parent_priority_by_default() {
        let (ctx, _sink, _disposer) = test_ctx(test_conn());

        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("nice.txt");
        let script = nice_recording_fake_handbrake_script(dir.path(), &record);
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        // No encode_priority row at all — core seeds none.

        let src = real_source(dir.path(), "a.mp4");
        let out = dir.path().join("out.mp4");
        queue_job(
            &ctx.db,
            "j1",
            src.to_str().unwrap(),
            out.to_str().unwrap(),
            1000,
        );

        process_queue(&ctx);

        let recorded = std::fs::read_to_string(&record).unwrap().trim().to_string();
        let parent_nice = unsafe { libc::getpriority(libc::PRIO_PROCESS as _, 0) };
        assert_eq!(
            recorded,
            parent_nice.to_string(),
            "with no setting stored, the child must inherit the parent's priority untouched"
        );
    }

    /// The third tier, end to end. Runs on every Unix platform: `Idle` is nice 19 everywhere,
    /// so the same `ps` probe sees it.
    #[test]
    #[cfg(unix)]
    fn process_queue_applies_the_idle_tier() {
        let (ctx, _sink, _disposer) = test_ctx(test_conn());

        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("nice.txt");
        let script = nice_recording_fake_handbrake_script(dir.path(), &record);
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        set_setting(&ctx.db, "encode_priority", "idle");

        let src = real_source(dir.path(), "a.mp4");
        let out = dir.path().join("out.mp4");
        queue_job(
            &ctx.db,
            "j1",
            src.to_str().unwrap(),
            out.to_str().unwrap(),
            1000,
        );

        process_queue(&ctx);

        let recorded = std::fs::read_to_string(&record).unwrap().trim().to_string();
        assert_eq!(recorded, "19");
    }

    /// Windows counterpart to `nice_recording_fake_handbrake_script`. Instead of `ps -o nice=`,
    /// the stub shells out to `powershell` to read `(Get-Process -Id $PID).PriorityClass` and
    /// redirects it to `record_to`.
    ///
    /// `$PID` there is PowerShell's *own* automatic variable — it names the `powershell.exe`
    /// process this `.cmd` launches as a child, not the `.cmd` itself (cmd.exe has no `%PID%`
    /// equivalent to read instead). See the comment on the test below for why measuring that
    /// grandchild is still a valid proxy for the priority class `creation_flags` actually set.
    #[cfg(windows)]
    fn priority_recording_fake_handbrake_script(
        dir: &std::path::Path,
        record_to: &std::path::Path,
    ) -> std::path::PathBuf {
        let p = dir.join("hb-priority.cmd");
        std::fs::write(
            &p,
            format!(
                "@echo off\r\npowershell -NoProfile -Command \"(Get-Process -Id $PID).PriorityClass\" > \"{}\"\r\nexit /b 0\r\n",
                record_to.display()
            ),
        )
        .unwrap();
        p
    }

    /// Proves `process_queue` actually threads `encode_priority` into the Windows spawn path
    /// (the `#[cfg(windows)] cmd.creation_flags(...)` block in the body above) rather than just
    /// proving, as `priority::creation_flags`'s own unit test does, that the tier-to-flag
    /// mapping is correct in isolation. Deleting that block, or passing the wrong flags, leaves
    /// this the only thing that would go red — everything else in the suite (including the
    /// mapping test) is silent to it.
    ///
    /// What is actually measured is not the stub itself but its PowerShell *grandchild*
    /// (`priority_recording_fake_handbrake_script`'s `$PID` is PowerShell's own pid, not the
    /// `.cmd`'s) — the process `creation_flags` sets the priority class of is the `cmd.exe`
    /// Windows implicitly spawns to run a `.cmd` passed to `CreateProcess`, one level up from
    /// what gets measured. That is only a valid proxy because of one specific, documented
    /// `CreateProcess` rule (Scheduling Priorities, under `dwCreationFlags`): a child spawned
    /// with no priority-class flag of its own defaults to `NORMAL_PRIORITY_CLASS` — *unless*
    /// the creating process is itself `IDLE_PRIORITY_CLASS` or `BELOW_NORMAL_PRIORITY_CLASS`,
    /// in which case the child inherits the parent's class instead of defaulting to normal.
    /// PowerShell is launched with no priority flags, so it inherits `cmd.exe`'s class under
    /// that exception.
    ///
    /// That exception covers exactly the two classes `creation_flags` sets (`BelowNormal` for
    /// `low`, `Idle` for `idle`), which is why asserting `low` here is sound. It is also a hard
    /// constraint: the rule does NOT cover `NORMAL_PRIORITY_CLASS`, so this technique cannot be
    /// reused to assert `normal` — a grandchild of a `Normal`-class `cmd.exe` would report
    /// `Normal` regardless of what `creation_flags` actually passed, because normal is the
    /// unconditional default, not an inherited value. If a future change swapped `low`'s mapped
    /// class for anything other than `BelowNormal`/`Idle`, this test would start failing for a
    /// reason unrelated to the bug it hunts (grandchild no longer inherits) rather than
    /// detecting the real regression — worth remembering before "simplifying" the tier mapping.
    /// `normal` itself stays covered only by `priority::creation_flags`'s direct-call unit test
    /// and Unix's `normal_leaves_the_child_untouched`, per the same reasoning
    /// `nice_recording_...`'s sibling tests already apply by testing `low`/`idle` end-to-end.
    ///
    /// UNCOMPILED: written on macOS, no Windows target available here. The inheritance rule
    /// above was confirmed against Microsoft's documented `CreateProcess` behavior (not left as
    /// an open assumption), but the test itself has not run on Windows. See the mutation-fix
    /// report for what would verify it.
    #[test]
    #[cfg(windows)]
    fn process_queue_applies_the_configured_priority_class_to_the_child_on_windows() {
        let (ctx, _sink, _disposer) = test_ctx(test_conn());

        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("priority.txt");
        let script = priority_recording_fake_handbrake_script(dir.path(), &record);
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        set_setting(&ctx.db, "encode_priority", "low");

        let src = real_source(dir.path(), "a.mp4");
        let out = dir.path().join("out.mp4");
        queue_job(
            &ctx.db,
            "j1",
            src.to_str().unwrap(),
            out.to_str().unwrap(),
            1000,
        );

        process_queue(&ctx);

        let recorded = std::fs::read_to_string(&record)
            .expect("the stub ran and recorded its priority class")
            .trim()
            .to_string();
        assert_eq!(
            recorded, "BelowNormal",
            "the encode must run at the configured priority class, not the parent's"
        );
    }
    // --- Task 5: per-file hook fire points -------------------------------------------------
    //
    // Every test below that names a hook runs a REAL queue against `successful_fake_handbrake_
    // script` with `handbrake_path` configured, which is what makes an `AbsentLocator` fixture
    // work: a configured path short-circuits HandBrake discovery.

    /// A hooks fixture wired for a real encode: the fake HandBrake installed as the configured
    /// path, and a tempdir to keep sources/outputs in.
    fn hook_encode_fixture(ctx: &Arc<Ctx>) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let script = successful_fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        let source = real_source(dir.path(), "movie.mkv");
        (dir, source)
    }

    /// The single sent webhook body, parsed. Fails loud when the count is not exactly one, so a
    /// test can never assert against a body it did not actually cause.
    fn only_webhook_body(hooks: &crate::hooks::RecordingHookRunner) -> serde_json::Value {
        let sent = hooks.webhooks.lock().unwrap();
        assert_eq!(sent.len(), 1, "expected exactly one webhook");
        serde_json::from_str(&sent[0].body).unwrap()
    }

    #[test]
    fn done_job_fires_post_convert_once_with_the_result_path() {
        let (ctx, _sink, _disp, hooks) = test_ctx_hooks(test_conn());
        set_setting(
            &ctx.db,
            "post_convert_webhook_url",
            "http://receiver.invalid/hook",
        );

        let (dir, source) = hook_encode_fixture(&ctx);
        let out = dir.path().join("movie.mp4");
        // 1000 declared bytes against the fake's few-byte output: the re-encode wins, so the
        // job books 'done' with kept_file = 'converted'.
        queue_job(
            &ctx.db,
            "j1",
            source.to_str().unwrap(),
            out.to_str().unwrap(),
            1000,
        );

        process_queue(&ctx);
        assert_eq!(job_row(&ctx.db, "j1").0, "done");

        let body = only_webhook_body(&hooks);
        assert_eq!(body["event"], "post-convert");
        assert_eq!(body["status"], "done");
        assert_eq!(body["result_path"], body["output_path"]);
        assert_eq!(body["job_id"], "j1");
        // Present and null for a local job, so a receiver can read them unconditionally.
        for key in ["remote_host", "skip_reason"] {
            assert_eq!(body.get(key), Some(&serde_json::Value::Null), "{key}");
        }
    }

    #[test]
    fn skipped_job_fires_with_result_path_equal_to_the_source() {
        // Converted came out larger, so the original was kept and the encode discarded.
        // A receiver told to scan output_path would scan a file that no longer exists.
        let (ctx, _sink, disposer, hooks) = test_ctx_hooks(test_conn());
        set_setting(
            &ctx.db,
            "post_convert_webhook_url",
            "http://receiver.invalid/hook",
        );

        let (dir, source) = hook_encode_fixture(&ctx);
        let out = dir.path().join("movie.mp4");
        // 3 declared bytes is smaller than the fake encode's output (5-6 bytes), so the
        // re-encode loses: status 'skipped', kept_file 'original', output disposed.
        queue_job(
            &ctx.db,
            "j1",
            source.to_str().unwrap(),
            out.to_str().unwrap(),
            3,
        );

        process_queue(&ctx);

        assert_eq!(job_row(&ctx.db, "j1").0, "skipped");
        assert_eq!(
            disposer.0.lock().unwrap().as_slice(),
            [out.to_str().unwrap().to_string()],
            "the losing re-encode really was discarded — result_path must not name it"
        );
        assert!(!out.exists());

        let body = only_webhook_body(&hooks);
        assert_eq!(body["status"], "skipped");
        assert_eq!(
            body.get("skip_reason"),
            Some(&serde_json::Value::Null),
            "a larger re-encode is a skip with no reason: something WAS encoded"
        );
        assert_eq!(body["result_path"], body["source_path"]);
        assert_ne!(
            body["result_path"], body["output_path"],
            "output_path names a file that was just deleted"
        );
    }

    #[test]
    fn error_job_fires_through_a_real_failure_arm() {
        // Driven through an actual failing encode, NOT by calling record_job_error_quiet
        // directly: that is what makes this catch the hook being attached to the
        // record_job_error wrapper and thereby missing the direct call at the vanished-source
        // gate, which is the one error booking that bypasses the wrapper.
        let (ctx, _sink, _disp, hooks) = test_ctx_hooks(test_conn());
        set_setting(
            &ctx.db,
            "post_convert_webhook_url",
            "http://receiver.invalid/hook",
        );

        let dir = tempfile::tempdir().unwrap();
        // A fake that DOES write its output: if the gate let the spawn through the job would
        // end 'done', so the assertions below can only pass on the vanished-source arm.
        let script = successful_fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        let gone = dir.path().join("gone.mkv"); // deliberately never created
        let out = dir.path().join("gone.mp4");
        queue_job(
            &ctx.db,
            "j1",
            gone.to_str().unwrap(),
            out.to_str().unwrap(),
            1000,
        );

        process_queue(&ctx);

        let (status, msg) = job_row(&ctx.db, "j1");
        assert_eq!(status, "error");
        assert!(
            msg.unwrap().contains("Source file no longer exists"),
            "this must be the record_job_error_quiet arm, not a wrapper arm"
        );

        let body = only_webhook_body(&hooks);
        assert_eq!(body["status"], "error");
        assert!(body["result_path"].is_null());
    }

    #[test]
    fn no_hook_fires_when_nothing_is_configured() {
        let (ctx, _sink, _disp, hooks) = test_ctx_hooks(test_conn());

        let (dir, source) = hook_encode_fixture(&ctx);
        let out = dir.path().join("movie.mp4");
        queue_job(
            &ctx.db,
            "j1",
            source.to_str().unwrap(),
            out.to_str().unwrap(),
            1000,
        );

        process_queue(&ctx);

        // Guards the guard: the conversion really happened, so "nothing sent" is the hook
        // config being off rather than the queue never running.
        assert_eq!(job_row(&ctx.db, "j1").0, "done");
        assert!(hooks.webhooks.lock().unwrap().is_empty());
        assert!(hooks.commands.lock().unwrap().is_empty());
    }

    #[test]
    fn in_place_keep_deletes_the_row_and_fires_nothing() {
        // The row is deleted rather than booked, so there is no conversion to report.
        let (ctx, _sink, _disp, hooks) = test_ctx_hooks(test_conn());
        set_setting(
            &ctx.db,
            "post_convert_webhook_url",
            "http://receiver.invalid/hook",
        );
        set_setting(&ctx.db, "cleanup_mode", "keep");

        let (_dir, source) = hook_encode_fixture(&ctx);
        let p = source.to_str().unwrap();
        // in-place: output_path == source_path, and the job reaches 'encoding' before the
        // fresh cleanup_mode read sees "keep".
        queue_job(&ctx.db, "j1", p, p, 10);

        process_queue(&ctx);

        assert!(
            !job_exists(&ctx.db, "j1"),
            "the arrangement must actually reach the row-deleting branch"
        );
        assert!(hooks.webhooks.lock().unwrap().is_empty());
        assert!(hooks.commands.lock().unwrap().is_empty());
    }

    #[test]
    fn a_failing_hook_does_not_fail_the_job() {
        let (ctx, _sink, _disp) = test_ctx_with_hook_runner(
            test_conn(),
            std::sync::Arc::new(crate::hooks::FailingHookRunner),
        );
        set_setting(
            &ctx.db,
            "post_convert_webhook_url",
            "http://receiver.invalid/hook",
        );

        let (dir, source) = hook_encode_fixture(&ctx);
        let out = dir.path().join("movie.mp4");
        queue_job(
            &ctx.db,
            "j1",
            source.to_str().unwrap(),
            out.to_str().unwrap(),
            1000,
        );

        process_queue(&ctx);

        assert_eq!(
            job_row(&ctx.db, "j1").0,
            "done",
            "a broken receiver is not a failed encode"
        );
    }

    #[test]
    fn hook_failure_notifies_once_per_run_not_once_per_file() {
        // A broken receiver on a 200-file queue must not produce 200 notifications.
        // The flag lives on ConverterState, so this also pins that it resets between runs.
        let (ctx, sink, _disp) = test_ctx_with_hook_runner(
            test_conn(),
            std::sync::Arc::new(crate::hooks::FailingHookRunner),
        );
        set_setting(
            &ctx.db,
            "post_convert_webhook_url",
            "http://receiver.invalid/hook",
        );

        let dir = tempfile::tempdir().unwrap();
        let script = successful_fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());

        let queue_three = |run: &str| {
            for i in 0..3 {
                let src = real_source(dir.path(), &format!("{run}-{i}.mkv"));
                let out = dir.path().join(format!("{run}-{i}.mp4"));
                queue_job(
                    &ctx.db,
                    &format!("{run}-{i}"),
                    src.to_str().unwrap(),
                    out.to_str().unwrap(),
                    1000,
                );
            }
        };
        let hook_notes = || {
            sink.notifications
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, body)| body.contains("hook"))
                .count()
        };

        queue_three("a");
        process_queue(&ctx);

        assert_eq!(
            sink.payloads("hook-failed").len(),
            3,
            "all three failures must still be surfaced as events — only the toast is deduped"
        );
        assert_eq!(
            hook_notes(),
            1,
            "expected exactly one hook-failure notification per run"
        );

        // Second run: the flag is per-run, so a later run may notify again.
        queue_three("b");
        process_queue(&ctx);
        assert_eq!(
            hook_notes(),
            2,
            "the once-per-run flag must reset at the top of every run, not latch forever"
        );
    }

    /// Books a completed job row directly, for the tests below that call
    /// `fire_post_convert` without running a queue.
    fn book_done_job(db: &Arc<Mutex<Connection>>, id: &str) {
        queue_job(db, id, "/media/s.mkv", "/media/o.mkv", 100);
        db.lock()
            .unwrap()
            .execute(
                "UPDATE jobs SET status='done', kept_file='converted', converted_size=50, \
                 space_saved=50, completed_at='2026-01-01T00:00:00+00:00' WHERE id=?1",
                params![id],
            )
            .unwrap();
    }

    #[test]
    fn shutdown_skips_the_hook_entirely() {
        // is_shutting_down is otherwise only checked at the loop head, so a quit would block
        // the queue thread for up to the timeout and could orphan a command child.
        let (ctx, _sink, _disp, hooks) = test_ctx_hooks(test_conn());
        set_setting(
            &ctx.db,
            "post_convert_webhook_url",
            "http://receiver.invalid/hook",
        );
        // The row MUST exist: fire_post_convert returns early when load_job_payload finds
        // nothing, so without it this test passes even with the shutdown guard deleted.
        book_done_job(&ctx.db, "j1");

        kill_active_child(&ctx.converter); // this is how the shutdown flag is armed
        crate::hooks::fire_post_convert(&ctx, "j1");
        assert!(hooks.webhooks.lock().unwrap().is_empty());
    }

    #[test]
    fn the_shutdown_arrangement_does_fire_when_not_shutting_down() {
        // Guards the guard: proves the arrangement above is capable of firing, so a green
        // shutdown test means the guard worked rather than that nothing happened at all.
        let (ctx, _sink, _disp, hooks) = test_ctx_hooks(test_conn());
        set_setting(
            &ctx.db,
            "post_convert_webhook_url",
            "http://receiver.invalid/hook",
        );
        book_done_job(&ctx.db, "j1");
        crate::hooks::fire_post_convert(&ctx, "j1");
        assert_eq!(hooks.webhooks.lock().unwrap().len(), 1);
    }

    /// Asserts, from inside a hook, that `ctx.db` is free. `try_lock`, never `lock`: a real
    /// regression must FAIL the test, not hang it forever. Shared by the per-file and the
    /// queue-drained lock-discipline tests below — CLAUDE.md names this invariant as the one
    /// behind two shipped deadlocks, and the drain path re-acquires the lock after dispatch,
    /// which is a second chance to get it wrong.
    #[derive(Default)]
    struct LockProbeRunner {
        db: Mutex<Option<Arc<Mutex<Connection>>>>,
        was_free: Mutex<bool>,
    }
    impl LockProbeRunner {
        fn probe(&self) -> Result<(), String> {
            let db = self.db.lock().unwrap().clone().expect("db handle set");
            let verdict = match db.try_lock() {
                Ok(_) => {
                    *self.was_free.lock().unwrap() = true;
                    Ok(())
                }
                Err(_) => Err("ctx.db was held across the hook".into()),
            };
            verdict
        }
    }
    impl crate::hooks::HookRunner for LockProbeRunner {
        fn run_webhook(&self, _r: &crate::hooks::WebhookRequest) -> Result<(), String> {
            self.probe()
        }
        fn run_command(&self, _r: &crate::hooks::CommandRequest) -> Result<(), String> {
            self.probe()
        }
    }

    #[test]
    fn the_db_lock_is_not_held_while_a_hook_runs() {
        // The invariant most likely to regress, and the one that has already caused two
        // shipped deadlocks. A hook is slower than an emit, so the window is wider here.
        let probe = Arc::new(LockProbeRunner::default());
        let (ctx, _sink, _disp) = test_ctx_with_hook_runner(test_conn(), probe.clone());
        *probe.db.lock().unwrap() = Some(ctx.db.clone());
        set_setting(
            &ctx.db,
            "post_convert_webhook_url",
            "http://receiver.invalid/hook",
        );
        book_done_job(&ctx.db, "j1");

        crate::hooks::fire_post_convert(&ctx, "j1");
        assert!(
            *probe.was_free.lock().unwrap(),
            "ctx.db must be released before the hook runs"
        );
    }

    #[test]
    fn a_hook_failure_emits_hook_failed() {
        let (ctx, sink, _disp) = test_ctx_with_hook_runner(
            test_conn(),
            std::sync::Arc::new(crate::hooks::FailingHookRunner),
        );
        set_setting(
            &ctx.db,
            "post_convert_webhook_url",
            "http://receiver.invalid/hook",
        );
        book_done_job(&ctx.db, "j1");
        crate::hooks::fire_post_convert(&ctx, "j1");

        let events = sink.payloads("hook-failed");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["event"], "post-convert");
    }

    #[test]
    fn a_job_cancelled_while_encoding_fires_nothing() {
        // cancel_conversion books status='error' itself and THEN kills the child, so the
        // failure arm's `current_status != Some("error")` guard skips record_job_error and
        // neither fire point is reached. Driven through a real control::cancel_conversion —
        // a hand-written error row would not exercise that guard.
        let (ctx, _sink, _disp, hooks) = test_ctx_hooks(test_conn());
        set_setting(
            &ctx.db,
            "post_convert_webhook_url",
            "http://receiver.invalid/hook",
        );

        let dir = tempfile::tempdir().unwrap();
        let script = slow_fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        let source = real_source(dir.path(), "movie.mkv");
        let out = dir.path().join("movie.mp4");
        queue_job(
            &ctx.db,
            "j1",
            source.to_str().unwrap(),
            out.to_str().unwrap(),
            1000,
        );

        run_queue(ctx.clone());
        wait_until("the fake encode to be running", || {
            job_row(&ctx.db, "j1").0 == "encoding"
                && ctx.converter.current_child.lock().unwrap().is_some()
        });

        crate::control::cancel_conversion(&ctx).unwrap();
        wait_until("the queue thread to exit", || {
            !*ctx.converter.is_running.lock().unwrap()
        });

        let (status, msg) = job_row(&ctx.db, "j1");
        assert_eq!(status, "error");
        assert_eq!(
            msg.as_deref(),
            Some("Cancelled by user"),
            "the arrangement must be a real cancel, not some other failure"
        );
        assert!(
            hooks.webhooks.lock().unwrap().is_empty(),
            "a user cancel is not a conversion result: {:?}",
            hooks.webhooks.lock().unwrap()
        );
    }

    #[test]
    fn a_job_cancelled_while_queued_fires_nothing() {
        // No encode ever ran, so process_queue never sees the row. `remove_job` is what the
        // UI's cancel does to a still-queued job.
        let (ctx, _sink, _disp, hooks) = test_ctx_hooks(test_conn());
        set_setting(
            &ctx.db,
            "post_convert_webhook_url",
            "http://receiver.invalid/hook",
        );

        let dir = tempfile::tempdir().unwrap();
        let script = successful_fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        for id in ["j1", "j2"] {
            let src = real_source(dir.path(), &format!("{id}.mkv"));
            let out = dir.path().join(format!("{id}.mp4"));
            queue_job(
                &ctx.db,
                id,
                src.to_str().unwrap(),
                out.to_str().unwrap(),
                1000,
            );
        }

        crate::queue_ops::remove_job(&ctx, "j1").unwrap();
        process_queue(&ctx);

        // The surviving job DID fire, so "j1 fired nothing" is a real observation rather
        // than a queue that never ran.
        let body = only_webhook_body(&hooks);
        assert_eq!(
            body["job_id"], "j2",
            "a job cancelled while queued must never reach a fire point"
        );
    }

    #[test]
    fn command_hook_receives_unmapped_paths_while_the_webhook_is_mapped() {
        let (ctx, _sink, _disp, hooks) = test_ctx_hooks(test_conn());
        set_setting(
            &ctx.db,
            "post_convert_webhook_url",
            "http://receiver.invalid/hook",
        );
        set_setting(&ctx.db, "post_convert_command", "/bin/true");

        let (dir, source) = hook_encode_fixture(&ctx);
        let out = dir.path().join("movie.mp4");
        // The spec's example is `/media => /data`; a test cannot write under /media, so the
        // rule is anchored at the tempdir the real files actually live in. The behaviour under
        // test — webhook paths rewritten, command paths raw — is identical.
        set_setting(
            &ctx.db,
            "hook_path_map",
            &format!("{} => /data", dir.path().to_str().unwrap()),
        );
        queue_job(
            &ctx.db,
            "j1",
            source.to_str().unwrap(),
            out.to_str().unwrap(),
            1000,
        );

        process_queue(&ctx);
        assert_eq!(job_row(&ctx.db, "j1").0, "done");

        let webhook_body = only_webhook_body(&hooks);
        // `/data` not `/data/`: on Windows the untouched remainder keeps its `\` separator.
        assert!(
            webhook_body["result_path"]
                .as_str()
                .unwrap()
                .starts_with("/data"),
            "webhook paths are rewritten: {webhook_body}"
        );

        let commands = hooks.commands.lock().unwrap();
        assert_eq!(commands.len(), 1);
        let raw = commands[0]
            .env
            .iter()
            .find(|(k, _)| k == "CONVERTBAR_RESULT_PATH")
            .unwrap();
        assert_eq!(
            raw.1,
            out.to_str().unwrap(),
            "commands get raw paths; scripts rewrite them"
        );
    }

    #[test]
    fn server_policy_ignores_a_stored_command_row() {
        // A convertbar.db copied from a desktop install must not make the container execute
        // the desktop user's command.
        let (ctx, _sink, _disp, hooks) = test_ctx_hooks_with_policy(test_conn(), false);
        // post_convert_command is deliberately absent from settings_ops::ALLOWED_KEYS, so it
        // can only get into the DB the way a copied database would: written directly.
        set_setting(&ctx.db, "post_convert_command", "/bin/true");
        // The webhook stays allowed, so a green result means the COMMAND was refused rather
        // than the whole hook config reading as off.
        set_setting(
            &ctx.db,
            "post_convert_webhook_url",
            "http://receiver.invalid/hook",
        );

        let (dir, source) = hook_encode_fixture(&ctx);
        let out = dir.path().join("movie.mp4");
        queue_job(
            &ctx.db,
            "j1",
            source.to_str().unwrap(),
            out.to_str().unwrap(),
            1000,
        );

        process_queue(&ctx);

        assert_eq!(
            hooks.webhooks.lock().unwrap().len(),
            1,
            "the webhook still fires"
        );
        assert!(hooks.commands.lock().unwrap().is_empty());
    }

    // --- Task 6: the once-per-drain queue-drained hook --------------------------------------
    //
    // Same arrangement as the Task 5 tests above: a REAL queue against
    // `successful_fake_handbrake_script` installed as `handbrake_path`, which is what lets an
    // `AbsentLocator` fixture run an encode.

    /// Installs the fake HandBrake and hands back the tempdir every source and output lives in.
    fn drain_fixture(ctx: &Arc<Ctx>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let script = successful_fake_handbrake_script(dir.path());
        set_setting(&ctx.db, "handbrake_path", script.to_str().unwrap());
        dir
    }

    /// Queues one job whose source really exists, sized (1000 declared bytes against the fake's
    /// few-byte output) so the re-encode wins and the job books 'done'. `order` is explicit
    /// because `queue_job` writes queue_order 0 for everything, and these tests assert on which
    /// job ran before a pause.
    fn queue_real_job(ctx: &Arc<Ctx>, dir: &tempfile::TempDir, id: &str, order: i64) {
        let src = real_source(dir.path(), &format!("{id}.mkv"));
        let out = dir.path().join(format!("{id}.mp4"));
        queue_job(
            &ctx.db,
            id,
            src.to_str().unwrap(),
            out.to_str().unwrap(),
            1000,
        );
        set_queue_order(ctx, id, order);
    }

    /// A job row's `completed_at` verbatim, for asserting the watermark against the value the
    /// payload actually reported rather than against "something non-empty".
    fn completed_at_of(db: &Arc<Mutex<Connection>>, id: &str) -> String {
        db.lock()
            .unwrap()
            .query_row(
                "SELECT completed_at FROM jobs WHERE id = ?1",
                params![id],
                |r| r.get::<_, Option<String>>(0),
            )
            .unwrap()
            .expect("a reported job has a completed_at")
    }

    fn set_queue_order(ctx: &Arc<Ctx>, id: &str, order: i64) {
        ctx.db
            .lock()
            .unwrap()
            .execute(
                "UPDATE jobs SET queue_order = ?2 WHERE id = ?1",
                params![id, order],
            )
            .unwrap();
    }

    #[test]
    fn a_true_drain_fires_queue_drained_and_advances_the_watermark() {
        let (ctx, _sink, _disp, hooks) = test_ctx_hooks(test_conn());
        set_setting(
            &ctx.db,
            "queue_drained_webhook_url",
            "http://receiver.invalid/hook",
        );

        let dir = drain_fixture(&ctx);
        queue_real_job(&ctx, &dir, "j1", 0);
        queue_real_job(&ctx, &dir, "j2", 1);

        process_queue(&ctx);
        assert_eq!(job_row(&ctx.db, "j1").0, "done");
        assert_eq!(job_row(&ctx.db, "j2").0, "done");

        let sent = hooks.webhooks.lock().unwrap();
        assert_eq!(sent.len(), 1, "exactly one drain payload per run");
        let body: serde_json::Value = serde_json::from_str(&sent[0].body).unwrap();
        assert_eq!(body["event"], "queue-drained");
        assert_eq!(body["completed"], 2);
        assert_eq!(body["jobs"].as_array().unwrap().len(), 2);

        // The watermark's VALUE, not merely that it is non-empty: it must be the newest
        // completed_at IN THE REPORTED SET. Stamping the clock instead would look identical to
        // a non-empty assertion while silently skipping any job that completed between the
        // last reported one and the write — exactly the loss this design exists to prevent.
        let last_reported = body["jobs"].as_array().unwrap().last().unwrap()["job_id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            setting_value(&ctx.db, "last_queue_drained_at_webhook"),
            completed_at_of(&ctx.db, &last_reported),
            "the watermark is computed from the reported set, never from the clock"
        );
    }

    #[test]
    fn pause_after_current_fires_no_queue_drained() {
        // This is the Windows pause path (control.rs:46-53), so without the drained gate every
        // pause on Windows would emit a spurious drain mid-run. Drive the flag, not the platform.
        let (ctx, _sink, _disp, hooks) = test_ctx_hooks(test_conn());
        set_setting(
            &ctx.db,
            "queue_drained_webhook_url",
            "http://receiver.invalid/hook",
        );

        let dir = drain_fixture(&ctx);
        queue_real_job(&ctx, &dir, "j1", 0);
        queue_real_job(&ctx, &dir, "j2", 1);
        crate::control::pause_after_current(&ctx).unwrap();

        process_queue(&ctx);

        // The arrangement really ran and really stopped short: one job finished, one is still
        // waiting. That is what makes the silence below the gate rather than an inert queue.
        assert_eq!(job_row(&ctx.db, "j1").0, "done");
        assert_eq!(job_row(&ctx.db, "j2").0, "queued");
        assert!(
            hooks.webhooks.lock().unwrap().is_empty(),
            "a pause is not a drain — a job is still queued"
        );

        // Positive control: same ctx, same hook config, run on to a true drain. The hook fires,
        // so the silence above was the `drained` gate and not a hook that could never have fired.
        process_queue(&ctx);
        assert_eq!(job_row(&ctx.db, "j2").0, "done");
        assert_eq!(hooks.webhooks.lock().unwrap().len(), 1);
    }

    #[test]
    fn jobs_completed_before_a_pause_appear_in_the_drain_that_follows() {
        // The regression test for the in-memory accumulator this design rejects: a run-local
        // Vec would lose everything completed before the pause.
        let (ctx, _sink, _disp, hooks) = test_ctx_hooks(test_conn());
        set_setting(
            &ctx.db,
            "queue_drained_webhook_url",
            "http://receiver.invalid/hook",
        );

        let dir = drain_fixture(&ctx);
        queue_real_job(&ctx, &dir, "j1", 0);
        crate::control::pause_after_current(&ctx).unwrap();
        process_queue(&ctx);
        assert_eq!(job_row(&ctx.db, "j1").0, "done");
        assert!(
            hooks.webhooks.lock().unwrap().is_empty(),
            "run 1 ended on the pause break, not a drain"
        );

        queue_real_job(&ctx, &dir, "j2", 1);
        process_queue(&ctx);
        assert_eq!(job_row(&ctx.db, "j2").0, "done");

        let body: serde_json::Value =
            serde_json::from_str(&hooks.webhooks.lock().unwrap()[0].body).unwrap();
        assert_eq!(body["jobs"].as_array().unwrap().len(), 2, "both runs' jobs");
        let ids: Vec<&str> = body["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|j| j["job_id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            ["j1", "j2"],
            "the job from before the pause is still reported, oldest first"
        );
    }

    #[test]
    fn a_drain_with_nothing_new_fires_nothing() {
        let (ctx, _sink, _disp, hooks) = test_ctx_hooks(test_conn());
        set_setting(
            &ctx.db,
            "queue_drained_webhook_url",
            "http://receiver.invalid/hook",
        );

        let dir = drain_fixture(&ctx);
        queue_real_job(&ctx, &dir, "j1", 0);
        process_queue(&ctx);
        // Positive control: the first drain DID fire against this exact config, so the silence
        // below is "nothing completed since the watermark" and not a hook that never worked.
        assert_eq!(hooks.webhooks.lock().unwrap().len(), 1);
        hooks.webhooks.lock().unwrap().clear();

        process_queue(&ctx); // a true drain again, but nothing has completed since
        assert!(hooks.webhooks.lock().unwrap().is_empty());
    }

    #[test]
    fn a_failed_drain_hook_does_not_advance_the_watermark() {
        // Re-reporting is harmless for a rescan; silent loss is not.
        let (ctx, sink, _disp) = test_ctx_with_hook_runner(
            test_conn(),
            std::sync::Arc::new(crate::hooks::FailingHookRunner),
        );
        set_setting(
            &ctx.db,
            "queue_drained_webhook_url",
            "http://receiver.invalid/hook",
        );

        let dir = drain_fixture(&ctx);
        queue_real_job(&ctx, &dir, "j1", 0);
        process_queue(&ctx);

        // Positive control: the dispatch really happened and really failed. Without it, a
        // watermark left empty because the hook never fired at all would read as a pass.
        assert_eq!(job_row(&ctx.db, "j1").0, "done");
        let failed = sink.payloads("hook-failed");
        assert_eq!(failed.len(), 1, "the drain hook must have been attempted");
        assert_eq!(failed[0]["event"], "queue-drained");

        assert_eq!(setting_value(&ctx.db, "last_queue_drained_at_webhook"), "");
    }

    #[test]
    fn drain_output_dirs_exclude_error_jobs_and_dedupe() {
        // Two successes in ONE directory plus a failure in the same directory. The successes
        // collapse to a single entry, and the error contributes none: it has no kept_file, so
        // no result_path and no output_dir. Rescanning a directory for a file that was never
        // produced is at best wasted work.
        let (ctx, _sink, _disp, hooks) = test_ctx_hooks(test_conn());
        set_setting(
            &ctx.db,
            "queue_drained_webhook_url",
            "http://receiver.invalid/hook",
        );

        let dir = drain_fixture(&ctx);
        queue_real_job(&ctx, &dir, "j1", 0);
        queue_real_job(&ctx, &dir, "j2", 1);
        // Same directory, but this source is deliberately never created, so the vanished-source
        // gate books status='error' with kept_file left NULL.
        let gone = dir.path().join("gone.mkv");
        let gone_out = dir.path().join("gone.mp4");
        queue_job(
            &ctx.db,
            "j3",
            gone.to_str().unwrap(),
            gone_out.to_str().unwrap(),
            1000,
        );
        set_queue_order(&ctx, "j3", 2);

        process_queue(&ctx);

        assert_eq!(job_row(&ctx.db, "j1").0, "done");
        assert_eq!(job_row(&ctx.db, "j2").0, "done");
        assert_eq!(job_row(&ctx.db, "j3").0, "error");

        let body = only_webhook_body(&hooks);
        assert_eq!(body["completed"], 2);
        assert_eq!(body["output_dirs"].as_array().unwrap().len(), 1);
        assert_eq!(body["output_dirs"][0], dir.path().to_str().unwrap());
        assert_eq!(body["errors"], 1);
    }

    #[test]
    fn the_db_lock_is_not_held_while_the_drain_hook_runs() {
        // `the_db_lock_is_not_held_while_a_hook_runs` covers fire_post_convert only. The drain
        // path is the riskier one: it releases ctx.db, dispatches, and then RE-ACQUIRES the
        // lock to write the watermark. Nothing else in the suite would catch a refactor that
        // hoists that write back inside the first guarded block, or wraps dispatch in the
        // guard — RecordingHookRunner and TestSink never touch ctx.db.
        let probe = Arc::new(LockProbeRunner::default());
        let (ctx, _sink, _disp) = test_ctx_with_hook_runner(test_conn(), probe.clone());
        *probe.db.lock().unwrap() = Some(ctx.db.clone());
        set_setting(
            &ctx.db,
            "queue_drained_webhook_url",
            "http://receiver.invalid/hook",
        );

        let dir = drain_fixture(&ctx);
        queue_real_job(&ctx, &dir, "j1", 0);
        process_queue(&ctx);

        assert_eq!(job_row(&ctx.db, "j1").0, "done");
        assert!(
            *probe.was_free.lock().unwrap(),
            "ctx.db must be released before the drain hook runs"
        );
        // The probe returns Ok, so the dispatch succeeded and the watermark MUST have been
        // written — which is what proves the post-dispatch re-acquire really ran rather than
        // the whole tail being skipped.
        assert_eq!(
            setting_value(&ctx.db, "last_queue_drained_at_webhook"),
            completed_at_of(&ctx.db, "j1")
        );
    }

    #[test]
    fn a_backlog_larger_than_one_batch_drains_in_batches_within_a_single_call() {
        // The E2BIG wedge this bound exists for: command_env puts the whole payload into
        // CONVERTBAR_PAYLOAD, Linux caps one env string at 128 KiB, and an over-cap spawn
        // fails -> watermark correctly refuses to advance -> the next payload is BIGGER. It
        // never self-heals. Batching bounds each payload, and the loop drains the whole
        // backlog in one call rather than one batch per queue run.
        let (ctx, _sink, _disp, hooks) = test_ctx_hooks(test_conn());
        set_setting(
            &ctx.db,
            "queue_drained_webhook_url",
            "http://receiver.invalid/hook",
        );

        // 250 history rows with strictly increasing completed_at, written directly: running
        // 250 real encodes would take minutes and prove nothing extra about the batching.
        let total = 250;
        for i in 0..total {
            let id = format!("h{i:04}");
            queue_job(
                &ctx.db,
                &id,
                &format!("/media/{id}.mkv"),
                &format!("/media/{id}.mp4"),
                1000,
            );
            ctx.db
                .lock()
                .unwrap()
                .execute(
                    "UPDATE jobs SET status='done', kept_file='converted', converted_size=500, \
                     space_saved=500, completed_at=?2 WHERE id=?1",
                    params![
                        id,
                        format!("2026-01-01T00:00:{:02}.{:06}+00:00", i / 1000, i)
                    ],
                )
                .unwrap();
        }

        crate::hooks::fire_queue_drained(&ctx);

        let sent = hooks.webhooks.lock().unwrap();
        assert_eq!(
            sent.len(),
            3,
            "250 jobs at ~100 per batch is three payloads"
        );
        let sizes: Vec<usize> = sent
            .iter()
            .map(|w| {
                serde_json::from_str::<serde_json::Value>(&w.body).unwrap()["jobs"]
                    .as_array()
                    .unwrap()
                    .len()
            })
            .collect();
        // 99, not 100: a FULL batch is cut back to the last completed_at boundary so a tie
        // group can never straddle it (see `a_tie_group_straddling_a_batch_boundary_loses_no_job`).
        // Here every timestamp is distinct, so that trailing "group" is a single row and costs
        // one slot per full batch. The final batch is short, so it goes out intact.
        assert_eq!(sizes, [99, 99, 52], "the batch boundary rule is applied");
        assert!(
            sizes.iter().all(|n| *n <= 100),
            "the bound is what keeps CONVERTBAR_PAYLOAD under the exec limits"
        );

        // Every job reported exactly once, and the watermark ends on the newest of them.
        let mut seen: Vec<String> = Vec::new();
        for w in sent.iter() {
            let body: serde_json::Value = serde_json::from_str(&w.body).unwrap();
            for j in body["jobs"].as_array().unwrap() {
                seen.push(j["job_id"].as_str().unwrap().to_string());
            }
        }
        seen.sort();
        seen.dedup();
        assert_eq!(
            seen.len(),
            total,
            "batching must not drop or duplicate a job"
        );
        assert_eq!(
            setting_value(&ctx.db, "last_queue_drained_at_webhook"),
            completed_at_of(&ctx.db, &format!("h{:04}", total - 1))
        );
    }

    #[test]
    fn a_failed_batch_stops_the_drain_without_advancing_the_watermark() {
        // The batch loop must keep the all-or-nothing rule per batch: a refusal mid-backlog
        // stops immediately rather than marching the watermark past jobs the receiver never
        // heard about.
        let (ctx, sink, _disp) = test_ctx_with_hook_runner(
            test_conn(),
            std::sync::Arc::new(crate::hooks::FailingHookRunner),
        );
        set_setting(
            &ctx.db,
            "queue_drained_webhook_url",
            "http://receiver.invalid/hook",
        );
        for i in 0..150 {
            let id = format!("h{i:04}");
            queue_job(
                &ctx.db,
                &id,
                &format!("/media/{id}.mkv"),
                &format!("/media/{id}.mp4"),
                1000,
            );
            ctx.db
                .lock()
                .unwrap()
                .execute(
                    "UPDATE jobs SET status='done', kept_file='converted', converted_size=500, \
                     space_saved=500, completed_at=?2 WHERE id=?1",
                    params![id, format!("2026-01-01T00:00:00.{:06}+00:00", i)],
                )
                .unwrap();
        }

        crate::hooks::fire_queue_drained(&ctx);

        // Positive control: the first batch really was attempted and really was refused, so an
        // empty watermark cannot pass by way of nothing having fired at all.
        let failed = sink.payloads("hook-failed");
        assert_eq!(failed.len(), 1, "exactly the first batch, then it stopped");
        assert_eq!(failed[0]["event"], "queue-drained");
        assert_eq!(setting_value(&ctx.db, "last_queue_drained_at_webhook"), "");
    }

    /// Books `count` completed history rows whose `completed_at` is `stamp(i)`. Direct row
    /// writes: the batching behaviour under test is about the SQL window, and running hundreds
    /// of real encodes would take minutes while proving nothing extra.
    fn book_history(ctx: &Arc<Ctx>, count: usize, stamp: impl Fn(usize) -> String) {
        book_history_prefixed(ctx, "h", count, stamp)
    }

    /// `book_history` with a caller-chosen id prefix, so a test can book a SECOND wave of
    /// completions without colliding with the first wave's ids.
    fn book_history_prefixed(
        ctx: &Arc<Ctx>,
        prefix: &str,
        count: usize,
        stamp: impl Fn(usize) -> String,
    ) {
        for i in 0..count {
            let id = format!("{prefix}{i:04}");
            queue_job(
                &ctx.db,
                &id,
                &format!("/media/{id}.mkv"),
                &format!("/media/{id}.mp4"),
                1000,
            );
            ctx.db
                .lock()
                .unwrap()
                .execute(
                    "UPDATE jobs SET status='done', kept_file='converted', converted_size=500, \
                     space_saved=500, completed_at=?2 WHERE id=?1",
                    params![id, stamp(i)],
                )
                .unwrap();
        }
    }

    /// Every job_id across every sent webhook, in send order.
    fn reported_job_ids(hooks: &crate::hooks::RecordingHookRunner) -> Vec<String> {
        hooks
            .webhooks
            .lock()
            .unwrap()
            .iter()
            .flat_map(|w| {
                let body: serde_json::Value = serde_json::from_str(&w.body).unwrap();
                body["jobs"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|j| j["job_id"].as_str().unwrap().to_string())
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    #[test]
    fn a_tie_group_straddling_a_batch_boundary_loses_no_job() {
        // The hazard the batch bound introduced: rows sharing one completed_at get cut in half
        // by the LIMIT, the watermark advances to that shared value, and the next pass's strict
        // `>` SKIPS the far half — silently, forever. A full batch is therefore truncated back
        // to the last timestamp boundary so the tie group comes back whole next iteration.
        let (ctx, _sink, _disp, hooks) = test_ctx_hooks(test_conn());
        set_setting(
            &ctx.db,
            "queue_drained_webhook_url",
            "http://receiver.invalid/hook",
        );

        // Rows 99, 100 and 101 share one completed_at, so the 100-job batch boundary falls
        // INSIDE the tie group (row 99 is the batch's last row; 100 and 101 are outside it).
        let total = 150;
        book_history(&ctx, total, |i| {
            let effective = if (99..=101).contains(&i) { 99 } else { i };
            format!("2026-01-01T00:00:00.{effective:06}+00:00")
        });

        crate::hooks::fire_queue_drained(&ctx);

        let reported = reported_job_ids(&hooks);
        let mut unique = reported.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(
            unique.len(),
            total,
            "every job must be reported — the tie group was cut and its far half skipped"
        );
        assert_eq!(
            reported.len(),
            total,
            "and none re-sent: truncation must not replay the rows it kept"
        );

        // The truncation really happened: the first batch stopped SHORT of the bound rather
        // than ending mid-tie. Without it the first payload would hold exactly 100.
        let first_batch = hooks.webhooks.lock().unwrap()[0].body.clone();
        let first: serde_json::Value = serde_json::from_str(&first_batch).unwrap();
        assert_eq!(
            first["jobs"].as_array().unwrap().len(),
            99,
            "the batch is cut back to the last timestamp boundary"
        );
    }

    #[test]
    fn a_tie_group_larger_than_a_whole_batch_is_still_sent() {
        // The arm where truncation would empty the batch: every row shares one timestamp, so
        // the group cannot be split. It must go out whole rather than deadlock the loop or
        // send nothing — the residual (rows past the batch sharing that stamp) is logged, not
        // silent.
        let (ctx, _sink, _disp, hooks) = test_ctx_hooks(test_conn());
        set_setting(
            &ctx.db,
            "queue_drained_webhook_url",
            "http://receiver.invalid/hook",
        );

        book_history(&ctx, 100, |_| {
            "2026-01-01T00:00:00.000000+00:00".to_string()
        });

        crate::hooks::fire_queue_drained(&ctx);

        let reported = reported_job_ids(&hooks);
        assert_eq!(reported.len(), 100, "the unsplittable group is sent whole");
        assert_eq!(
            setting_value(&ctx.db, "last_queue_drained_at_webhook"),
            "2026-01-01T00:00:00.000000+00:00",
            "and the watermark still advances, so the loop terminates"
        );
    }

    /// Books three completed rows and a watermark that leaves two of them reportable, so
    /// "the watermark did not move" is a real observation against a real value rather than the
    /// empty default an absent watermark would also read as. Shared by the shutdown pair below.
    fn drain_backlog_behind_a_watermark(ctx: &Arc<Ctx>) -> String {
        set_setting(
            &ctx.db,
            "queue_drained_webhook_url",
            "http://receiver.invalid/hook",
        );
        book_history(&ctx.clone(), 3, |i| format!("2026-01-01T00:00:0{i}+00:00"));
        let watermark = "2026-01-01T00:00:00+00:00".to_string();
        set_setting(&ctx.db, "last_queue_drained_at_webhook", &watermark);
        watermark
    }

    #[test]
    fn a_drain_during_shutdown_sends_nothing_and_leaves_the_watermark_alone() {
        // The bug this pins: `dispatch` bails on is_shutting_down WITHOUT reporting a failure,
        // and the old "did the failure counter move?" signal read that as a success. The
        // watermark then advanced past jobs nothing was ever sent for — no log, no hook-failed,
        // no notification — and because the next drain selects `completed_at > watermark`, they
        // could never be reported again. In a backlog the loop keeps going while more remain,
        // so an entire History can be watermarked away in one pass. Reachable from `docker
        // stop`, an app quit, and an auto-update install.
        let (ctx, sink, _disp, hooks) = test_ctx_hooks(test_conn());
        let watermark = drain_backlog_behind_a_watermark(&ctx);

        kill_active_child(&ctx.converter); // this is how the shutdown flag is armed
        crate::hooks::fire_queue_drained(&ctx);

        assert!(
            hooks.webhooks.lock().unwrap().is_empty(),
            "a shutdown must send nothing: {:?}",
            hooks.webhooks.lock().unwrap()
        );
        assert!(hooks.commands.lock().unwrap().is_empty());
        assert!(
            sink.payloads("hook-failed").is_empty(),
            "a deliberate skip is not a failure — it must not be reported as one"
        );
        assert_eq!(
            setting_value(&ctx.db, "last_queue_drained_at_webhook"),
            watermark,
            "the watermark must not move past jobs nothing was sent for"
        );
    }

    #[test]
    fn the_same_drain_arrangement_advances_the_watermark_when_not_shutting_down() {
        // Guards the guard: identical fixture, no shutdown. Proves the test above observes the
        // skip rather than an arrangement that could never have fired or advanced at all.
        let (ctx, _sink, _disp, hooks) = test_ctx_hooks(test_conn());
        let watermark = drain_backlog_behind_a_watermark(&ctx);

        crate::hooks::fire_queue_drained(&ctx);

        assert_eq!(hooks.webhooks.lock().unwrap().len(), 1);
        assert_ne!(
            setting_value(&ctx.db, "last_queue_drained_at_webhook"),
            watermark
        );
        assert_eq!(
            setting_value(&ctx.db, "last_queue_drained_at_webhook"),
            completed_at_of(&ctx.db, "h0002"),
            "a delivered drain advances to the newest reported row"
        );
    }

    #[test]
    fn a_refused_drain_leaves_a_pre_existing_watermark_where_it_was() {
        // The `Failed` arm of the same decision, against a NON-EMPTY starting watermark:
        // `a_failed_drain_hook_does_not_advance_the_watermark` asserts against "", which a
        // never-written watermark also satisfies. This one can only pass if the value survived.
        let (ctx, sink, _disp) = test_ctx_with_hook_runner(
            test_conn(),
            std::sync::Arc::new(crate::hooks::FailingHookRunner),
        );
        let watermark = drain_backlog_behind_a_watermark(&ctx);

        crate::hooks::fire_queue_drained(&ctx);

        let failed = sink.payloads("hook-failed");
        assert_eq!(failed.len(), 1, "the drain hook must have been attempted");
        assert_eq!(failed[0]["event"], "queue-drained");
        assert_eq!(
            setting_value(&ctx.db, "last_queue_drained_at_webhook"),
            watermark
        );
    }

    // --- Work that arrives while the queue is busy -------------------------------------------

    /// A drain hook that does, from inside itself, exactly what a watched folder does when a
    /// file lands mid-hook: enqueue a job and ask the queue to run. `run_queue` is refused —
    /// this thread IS the queue — and that refusal returns silently, which is the whole bug.
    ///
    /// Doing the enqueue INSIDE the hook rather than from a second thread that races a sleeping
    /// hook is deliberate: it puts the arrival unambiguously inside the hook's window with no
    /// timing to lose, and a sleep long enough to be safe would be a sleep long enough to be
    /// slow. It also models the real case — the hook's own side effects (a library rescan that
    /// moves files) are what produce the new file.
    #[derive(Default)]
    struct EnqueueDuringHookRunner {
        ctx: Mutex<Option<Arc<Ctx>>>,
        dir: Mutex<Option<std::path::PathBuf>>,
        fired: Mutex<bool>,
        /// Which of the two ways into the queue this run models. Both must record the refusal;
        /// only one of them did when this was first fixed.
        via: StartPath,
    }

    /// How the mid-hook arrival asks for the queue. `RunQueue` is the watcher's ingest path
    /// (`watcher.rs`); `StartQueue` is `control::start_queue`, which is what BOTH heads call
    /// after an add — `useFileIntake.ts` for the desktop UI, `routes/converter.rs` for the
    /// server — because `queue_ops::add_files` does not start the queue itself.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    enum StartPath {
        #[default]
        RunQueue,
        StartQueue,
    }

    impl crate::hooks::HookRunner for EnqueueDuringHookRunner {
        fn run_webhook(&self, _r: &crate::hooks::WebhookRequest) -> Result<(), String> {
            // Once only: the second pass drains too and fires this hook again, and an
            // unconditional enqueue would keep the queue running forever.
            if std::mem::replace(&mut *self.fired.lock().unwrap(), true) {
                return Ok(());
            }
            let ctx = self.ctx.lock().unwrap().clone().expect("ctx handle set");
            let dir = self.dir.lock().unwrap().clone().expect("dir handle set");
            let src = real_source(&dir, "late.mkv");
            let out = dir.join("late.mp4");
            queue_job(
                &ctx.db,
                "late",
                src.to_str().unwrap(),
                out.to_str().unwrap(),
                1000,
            );
            match self.via {
                StartPath::RunQueue => {
                    // The refusal under test. It must be REFUSED — otherwise this test would be
                    // measuring a second queue thread instead of the re-check.
                    assert!(
                        !claim_queue_slot(&ctx.converter),
                        "the queue must still hold is_running while its own drain hook runs"
                    );
                    run_queue(ctx.clone());
                }
                StartPath::StartQueue => {
                    crate::control::start_queue(&ctx).unwrap();
                    assert!(
                        *ctx.converter.is_running.lock().unwrap(),
                        "start_queue must not have released the slot this run holds"
                    );
                }
            }
            Ok(())
        }
        fn run_command(&self, _r: &crate::hooks::CommandRequest) -> Result<(), String> {
            Ok(())
        }
    }

    /// Runs one job to a true drain with a hook that, mid-drain, enqueues a second job and asks
    /// for the queue through `via`. Asserts the late job is converted anyway.
    fn assert_a_mid_hook_arrival_is_converted(via: StartPath) {
        let runner = Arc::new(EnqueueDuringHookRunner {
            via,
            ..Default::default()
        });
        let (ctx, _sink, _disp) = test_ctx_with_hook_runner(test_conn(), runner.clone());
        *runner.ctx.lock().unwrap() = Some(ctx.clone());
        set_setting(
            &ctx.db,
            "queue_drained_webhook_url",
            "http://receiver.invalid/hook",
        );

        let dir = drain_fixture(&ctx);
        *runner.dir.lock().unwrap() = Some(dir.path().to_path_buf());
        queue_real_job(&ctx, &dir, "j1", 0);

        // Claim the slot the way `run_queue` would, so the hook's start really is refused.
        // process_queue then runs inline on this thread: no sleeps, no polling, and a regression
        // fails rather than flakes.
        *ctx.converter.is_running.lock().unwrap() = true;
        process_queue(&ctx);

        assert_eq!(job_row(&ctx.db, "j1").0, "done");
        assert_eq!(
            job_row(&ctx.db, "late").0,
            "done",
            "the job that arrived during the drain hook was stranded ({via:?})"
        );
        assert!(
            !ctx.converter.take_work_arrived_while_busy(),
            "the flag must be consumed, or the next drain loops for nothing"
        );
        assert!(
            !*ctx.converter.is_running.lock().unwrap(),
            "the slot must be released after the extra pass"
        );
    }

    #[test]
    fn a_job_queued_while_the_drain_hook_runs_is_still_converted() {
        // The stranding this fix exists for, on the watcher's ingest path. `claim_queue_slot`
        // refuses for as long as the queue holds is_running, and the drain hook can hold that
        // open for minutes (batches × mechanisms × a timeout that goes to 300s). `run_queue`
        // returns silently on the refusal, the tray already says idle, and before this fix
        // nothing ever looked again: the file sat 'queued' until some unrelated later event.
        assert_a_mid_hook_arrival_is_converted(StartPath::RunQueue);
    }

    #[test]
    fn a_job_added_through_start_queue_while_the_drain_hook_runs_is_still_converted() {
        // The SAME stranding on the path a user actually takes. Every user-initiated add goes
        // through `control::start_queue` — `useFileIntake.ts` calls `startQueue()` after
        // `addFiles`, the server head's `routes/converter.rs` does the same, and
        // `queue_ops::add_files` does not start the queue itself. `start_queue` used to
        // short-circuit on its own `is_running` read and never reach `claim_queue_slot`, so it
        // recorded nothing and this file stayed stranded even after the watcher path was fixed.
        assert_a_mid_hook_arrival_is_converted(StartPath::StartQueue);
    }

    #[test]
    fn a_set_flag_with_an_empty_queue_does_not_start_another_pass() {
        // The spin guard. The flag is advisory — a refusal can race a clear_queue/remove_job
        // that deletes the very row it was about — so the DB, not the flag, decides. A test that
        // regressed this would hang rather than fail, which is why the flag is consumed
        // unconditionally and the re-check is authoritative.
        let (ctx, _sink, _disp, hooks) = test_ctx_hooks(test_conn());
        set_setting(
            &ctx.db,
            "queue_drained_webhook_url",
            "http://receiver.invalid/hook",
        );

        let dir = drain_fixture(&ctx);
        queue_real_job(&ctx, &dir, "j1", 0);
        ctx.converter
            .work_arrived_while_busy
            .store(true, std::sync::atomic::Ordering::SeqCst);

        process_queue(&ctx);

        assert_eq!(job_row(&ctx.db, "j1").0, "done");
        assert_eq!(
            hooks.webhooks.lock().unwrap().len(),
            1,
            "one pass, one drain payload — the flag alone must not buy a second pass"
        );
    }

    #[test]
    fn a_refusal_because_the_queue_is_running_records_that_work_arrived() {
        let converter = ConverterState::new();
        assert!(claim_queue_slot(&converter));
        assert!(
            !claim_queue_slot(&converter),
            "the second claim must be refused"
        );
        assert!(
            converter.take_work_arrived_while_busy(),
            "somebody wanted work done and was turned away"
        );
        assert!(
            !converter.take_work_arrived_while_busy(),
            "and the flag is consumed by the read"
        );
    }

    #[test]
    fn an_outstanding_refusal_with_an_empty_queue_does_not_produce_another_pass() {
        // The DB, never the flag, decides — and this is the case where it matters most. A
        // blocked release leaves the refusal set and hands it to this same check, so the
        // false-release arm is not an exception to the rule: with nothing queued it buys another
        // release attempt, not another pass. An empty pass is not free — it re-enters
        // `fire_queue_drained`, which re-dispatches a pinned mechanism's whole backlog at up to
        // 300s a batch — so a hook whose side effect starts the queue could otherwise refuse
        // itself into a livelock, each refusal buying a pass that produces the next refusal.
        //
        // An empty queue never reaches HandBrake resolution, hence the PanickingLocator fixture:
        // one `menu-bar-update` is emitted per pass, which makes the emit count the pass count.
        let (ctx, sink, _disp) = test_ctx(test_conn());
        *ctx.converter.is_running.lock().unwrap() = true;
        ctx.converter
            .work_arrived_while_busy
            .store(true, std::sync::atomic::Ordering::SeqCst);

        process_queue(&ctx);

        assert_eq!(
            sink.payloads("menu-bar-update").len(),
            1,
            "exactly one pass: the refusal referred to no queued job"
        );
        assert!(
            !ctx.converter.take_work_arrived_while_busy(),
            "and the refusal was consumed, not left to trigger a later run"
        );
        assert!(
            !*ctx.converter.is_running.lock().unwrap(),
            "the slot is released"
        );
    }

    #[test]
    fn releasing_the_slot_honours_a_refusal_that_lands_in_the_same_instant() {
        // The consume/release race. Reading the flag and then letting `RunningGuard` drop are
        // two steps, and a refusal landing between them sets a flag nobody will read for this
        // run — the millisecond window restored rather than eliminated. Consuming the flag and
        // releasing `is_running` inside ONE critical section — the same one `claim_queue_slot`
        // takes — is what makes a refusal either seen by this run or refused into the next.
        let converter = ConverterState::new();
        assert!(claim_queue_slot(&converter));
        assert!(!claim_queue_slot(&converter), "a start refused right now");

        assert!(
            !release_queue_slot_unless_work_arrived(&converter),
            "an outstanding refusal must block the release"
        );
        assert!(
            *converter.is_running.lock().unwrap(),
            "and the slot must stay claimed, so no second queue thread can start underneath"
        );
        assert!(
            converter
                .work_arrived_while_busy
                .load(std::sync::atomic::Ordering::SeqCst),
            "a blocked release must LEAVE the refusal for the DB-backed decision point — \
             consuming it here is what would force a branch that loops on the flag alone"
        );

        // Which is what the caller then does: consume it, decide against the DB, come back.
        assert!(converter.take_work_arrived_while_busy());
        assert!(
            release_queue_slot_unless_work_arrived(&converter),
            "with the refusal settled, the release goes through"
        );
        assert!(!*converter.is_running.lock().unwrap());
    }

    #[test]
    fn a_disarmed_running_guard_does_not_clear_a_slot_someone_else_claimed() {
        // Why `disarm` exists. Once the slot is released, another thread may claim it before
        // this one returns; a guard that still cleared `is_running` on drop would free a slot a
        // live queue thread is holding, and a THIRD claim would then succeed — two queues at
        // once, which is exactly what the claim is for.
        let converter = ConverterState::new();
        assert!(claim_queue_slot(&converter));
        {
            let mut guard = RunningGuard::new(&converter);
            assert!(release_queue_slot_unless_work_arrived(&converter));
            guard.disarm();
            assert!(claim_queue_slot(&converter), "another run takes the slot");
        }
        assert!(
            *converter.is_running.lock().unwrap(),
            "the disarmed guard must leave the new owner's claim alone"
        );
    }

    #[test]
    fn an_install_refusal_does_not_record_that_work_arrived() {
        // The update interlock is not "work arrived": nothing was queued, and
        // `resume_queue_after_install` re-triggers the queue itself. Recording it here would
        // make the pass that follows an install do a pointless extra lap — and, worse, teach
        // the flag to mean something other than "a start was refused with work behind it".
        let converter = ConverterState::new();
        converter
            .installing
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(!claim_queue_slot(&converter));
        assert!(
            !converter.take_work_arrived_while_busy(),
            "an install holding the interlock must not set the flag"
        );
    }

    // --- Per-mechanism drain watermarks -------------------------------------------------------

    /// A webhook that works alongside a command that does not. This is not an exotic pairing:
    /// it is the deployment the feature was built for (a Stash rescan webhook plus a
    /// `stashdupe` command) meeting the misconfiguration the README calls the most common one
    /// (a hook script left non-executable).
    #[derive(Default)]
    struct WorkingWebhookFailingCommandRunner {
        webhooks: Mutex<Vec<crate::hooks::WebhookRequest>>,
        commands: Mutex<Vec<crate::hooks::CommandRequest>>,
    }
    impl crate::hooks::HookRunner for WorkingWebhookFailingCommandRunner {
        fn run_webhook(&self, r: &crate::hooks::WebhookRequest) -> Result<(), String> {
            self.webhooks.lock().unwrap().push(r.clone());
            Ok(())
        }
        fn run_command(&self, r: &crate::hooks::CommandRequest) -> Result<(), String> {
            self.commands.lock().unwrap().push(r.clone());
            Err("Permission denied (os error 13)".into())
        }
    }

    /// The job ids in one webhook body, in payload order.
    fn body_job_ids(body: &str) -> Vec<String> {
        let v: serde_json::Value = serde_json::from_str(body).unwrap();
        v["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|j| j["job_id"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn a_failing_command_does_not_pin_the_working_webhook() {
        // With ONE watermark shared by both mechanisms, a webhook that delivers plus a command
        // that fails collapses to "failed", the watermark never moves, and the working receiver
        // gets the identical oldest batch on every drain forever — never the new jobs. Past
        // QUEUE_DRAINED_BATCH unreported jobs it would never see them at all until the command
        // is fixed. Each mechanism therefore carries its own watermark.
        let runner = Arc::new(WorkingWebhookFailingCommandRunner::default());
        let (ctx, sink, _disp) = test_ctx_with_hook_runner(test_conn(), runner.clone());
        set_setting(
            &ctx.db,
            "queue_drained_webhook_url",
            "http://receiver.invalid/hook",
        );
        // Written directly: queue_drained_command is deliberately absent from ALLOWED_KEYS.
        set_setting(&ctx.db, "queue_drained_command", "/config/hooks/drained.sh");

        book_history(&ctx, 3, |i| format!("2026-01-01T00:00:0{i}+00:00"));
        crate::hooks::fire_queue_drained(&ctx);

        // Positive control: the command really was attempted and really was refused, so an
        // un-advanced command watermark cannot pass by way of nothing having fired.
        assert_eq!(runner.commands.lock().unwrap().len(), 1);
        let failed = sink.payloads("hook-failed");
        assert_eq!(failed.len(), 1);
        assert!(
            failed[0]["reason"]
                .as_str()
                .unwrap()
                .starts_with("command:"),
            "the failure must name the mechanism: {:?}",
            failed[0]["reason"]
        );

        assert_eq!(runner.webhooks.lock().unwrap().len(), 1);
        assert_eq!(
            setting_value(&ctx.db, "last_queue_drained_at_webhook"),
            completed_at_of(&ctx.db, "h0002"),
            "the webhook delivered, so ITS watermark advances"
        );
        assert_eq!(
            setting_value(&ctx.db, "last_queue_drained_at_command"),
            "",
            "the command failed, so its own watermark stays put and it will retry"
        );

        // A later drain, with new work behind it. The webhook must receive the NEW jobs — not
        // the batch it has already been given.
        book_history_prefixed(&ctx, "n", 2, |i| format!("2026-01-02T00:00:0{i}+00:00"));
        crate::hooks::fire_queue_drained(&ctx);

        let sent = runner.webhooks.lock().unwrap();
        assert_eq!(sent.len(), 2, "the webhook fired again");
        assert_eq!(
            body_job_ids(&sent[1].body),
            ["n0000", "n0001"],
            "the working webhook moves on; at-least-once covers a retry, not an infinite replay"
        );
        assert_eq!(
            setting_value(&ctx.db, "last_queue_drained_at_command"),
            "",
            "and the broken command is still pinned where it was"
        );
        // The command's own loop keeps retrying from ITS watermark, so it re-offers the OLDEST
        // batch — which now includes the new rows, since nothing has ever been delivered to it.
        let commands = runner.commands.lock().unwrap();
        assert_eq!(commands.len(), 2);
        let payload: serde_json::Value = serde_json::from_str(
            &commands[1]
                .env
                .iter()
                .find(|(k, _)| k == "CONVERTBAR_PAYLOAD")
                .unwrap()
                .1,
        )
        .unwrap();
        assert_eq!(
            payload["jobs"].as_array().unwrap().len(),
            5,
            "the command retries its whole unreported backlog, oldest first"
        );
    }

    #[test]
    fn a_mechanism_that_is_not_configured_advances_no_watermark_and_is_not_a_failure() {
        // "Not configured" must not read as "failed" — otherwise a webhook-only install would
        // be held back by the command watermark it never had, which is the same starvation
        // from the other direction.
        let (ctx, sink, _disp, hooks) = test_ctx_hooks(test_conn());
        set_setting(
            &ctx.db,
            "queue_drained_webhook_url",
            "http://receiver.invalid/hook",
        );

        book_history(&ctx, 2, |i| format!("2026-01-01T00:00:0{i}+00:00"));
        crate::hooks::fire_queue_drained(&ctx);

        assert_eq!(hooks.webhooks.lock().unwrap().len(), 1);
        assert!(hooks.commands.lock().unwrap().is_empty());
        assert!(
            sink.payloads("hook-failed").is_empty(),
            "an unconfigured mechanism is not a failure"
        );
        assert_eq!(
            setting_value(&ctx.db, "last_queue_drained_at_webhook"),
            completed_at_of(&ctx.db, "h0001")
        );
        assert_eq!(
            setting_value(&ctx.db, "last_queue_drained_at_command"),
            "",
            "an unconfigured mechanism has no watermark to advance"
        );
    }

    #[test]
    fn an_upgrade_seeds_both_watermarks_from_the_pre_split_key() {
        // Without the migration, upgrading to per-mechanism watermarks makes both keys absent,
        // an absent watermark sorts before every timestamp, and the user's receiver is handed
        // their entire History again. The legacy row is left in place on purpose so a rollback
        // still finds it.
        let conn = test_conn();
        let watermark = "2026-01-01T00:00:05+00:00";
        conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('last_queue_drained_at', ?1)",
            params![watermark],
        )
        .unwrap();
        // Re-running init_db is what an upgrade does on its next boot.
        crate::db::init_db(&conn).unwrap();
        let (ctx, _sink, _disp, hooks) = test_ctx_hooks(conn);

        assert_eq!(
            setting_value(&ctx.db, "last_queue_drained_at_webhook"),
            watermark
        );
        assert_eq!(
            setting_value(&ctx.db, "last_queue_drained_at_command"),
            watermark
        );
        assert_eq!(
            setting_value(&ctx.db, "last_queue_drained_at"),
            watermark,
            "the legacy row survives, so a rollback does not replay History"
        );

        // And it is a seed, not a burst: a job that completed BEFORE the old watermark is not
        // re-reported, while one after it is.
        set_setting(
            &ctx.db,
            "queue_drained_webhook_url",
            "http://receiver.invalid/hook",
        );
        book_history(&ctx, 1, |_| "2026-01-01T00:00:01+00:00".to_string());
        book_history_prefixed(&ctx, "n", 1, |_| "2026-01-01T00:00:09+00:00".to_string());
        crate::hooks::fire_queue_drained(&ctx);

        let sent = hooks.webhooks.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(body_job_ids(&sent[0].body), ["n0000"]);
    }

    #[test]
    fn the_migration_never_drags_an_advanced_watermark_backwards() {
        // init_db runs on EVERY boot, not just the upgrade one. INSERT OR IGNORE is what keeps
        // a key that has since advanced from being reset to the stale legacy value — which
        // would re-report every job in between, on every restart.
        let conn = test_conn();
        conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) \
             VALUES ('last_queue_drained_at', '2026-01-01T00:00:00+00:00')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) \
             VALUES ('last_queue_drained_at_webhook', '2026-06-01T00:00:00+00:00')",
            [],
        )
        .unwrap();

        crate::db::init_db(&conn).unwrap();

        let (ctx, _sink, _disp, _hooks) = test_ctx_hooks(conn);
        assert_eq!(
            setting_value(&ctx.db, "last_queue_drained_at_webhook"),
            "2026-06-01T00:00:00+00:00"
        );
        assert_eq!(
            setting_value(&ctx.db, "last_queue_drained_at_command"),
            "2026-01-01T00:00:00+00:00",
            "the key that had not advanced is still seeded"
        );
    }

    /// A fake HandBrakeCLI that writes `content` to its `-o` and records its `-i`.
    #[cfg(unix)]
    fn input_recording_fake_handbrake_script(
        dir: &std::path::Path,
        content: &str,
        record_to: &std::path::Path,
    ) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join("hb-remote.sh");
        std::fs::write(
            &p,
            format!(
                "#!/bin/sh\nif [ \"$1\" = --scan ]; then\n  [ -f '{scan}.slow' ] && sleep 1\n  [ -f '{scan}' ] && cat '{scan}'\n  exit 0\nfi\nwhile [ $# -gt 0 ]; do\n  case $1 in\n    -i) printf '%s\\n' \"$2\" >> '{rec}' ;;\n    -o) out=$2 ;;\n  esac\n  shift\ndone\ncase $out in */ramdisk/*) [ -f '{ram}' ] && . '{ram}' ;; esac\nprintf '%s' '{content}' > \"$out\"\nexit 0\n",
                ram = dir.join("on-ram.sh").display(),
                scan = dir.join("scan.out").display(),
                rec = record_to.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    /// A remote world: a root directory standing in for the host's share, the ssh shim running the
    /// real remote scripts against it, and a fake HandBrake. Paths are canonical so the host's
    /// `realpath` agrees with them.
    #[cfg(unix)]
    struct RemoteWorld {
        _tmp: tempfile::TempDir,
        root: std::path::PathBuf,
        hb_inputs: std::path::PathBuf,
        ctx: Arc<Ctx>,
        sink: Arc<TestSink>,
        hooks: Arc<crate::hooks::RecordingHookRunner>,
    }

    #[cfg(unix)]
    impl RemoteWorld {
        fn new(result: &str) -> Self {
            Self::build(result, None)
        }

        /// A world whose server can make RAM disks and has a size of 1 GB set.
        fn with_ram_disk(result: &str) -> (Self, crate::ramdisk::testing::FakeRamDisk) {
            let fake = crate::ramdisk::testing::FakeRamDisk::default();
            let world = Self::build(result, Some(fake.clone()));
            set_setting(&world.ctx.db, "remote_ram_disk_gb", "1");
            set_setting(
                &world.ctx.db,
                "post_convert_webhook_url",
                "http://receiver.invalid/hook",
            );
            (world, fake)
        }

        fn build(result: &str, ram: Option<crate::ramdisk::testing::FakeRamDisk>) -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let base = std::fs::canonicalize(tmp.path()).unwrap();
            let root = base.join("share");
            std::fs::create_dir_all(&root).unwrap();
            let hb_inputs = base.join("hb-inputs");
            let hb = input_recording_fake_handbrake_script(&base, result, &hb_inputs);
            let sink = Arc::new(TestSink::default());
            let hooks = Arc::new(crate::hooks::RecordingHookRunner::default());
            let ctx = Ctx::new(
                test_conn(),
                sink.clone(),
                Arc::new(RecordingDisposer::default()),
                Arc::new(crate::handbrake::StubLocator(hb.to_string_lossy().into())),
                crate::hooks::HookSetup {
                    runner: hooks.clone(),
                    allow_stored_command: true,
                },
            );
            set_setting(&ctx.db, "cleanup_mode", "delete");
            let mut setup = crate::remote::testing::shim_setup(
                &base,
                &[("unraid", root.to_string_lossy().as_ref())],
            );
            setup.ram = ram.map(|t| crate::ramdisk::RamDisks::new(Box::new(t), &setup.staging));
            std::fs::create_dir_all(&setup.staging).unwrap();
            std::fs::write(setup.staging.join("not-ours.txt"), "someone else's").unwrap();
            ctx.remote.set(setup).unwrap();
            RemoteWorld {
                _tmp: tmp,
                root,
                hb_inputs,
                ctx,
                sink,
                hooks,
            }
        }

        fn setup(&self) -> &crate::remote::RemoteSetup {
            self.ctx.remote.get().unwrap()
        }

        fn host_file(&self, rel: &str, content: &str, mode: u32) -> String {
            use std::os::unix::fs::PermissionsExt;
            let p = self.root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, content).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
            p.to_string_lossy().into_owned()
        }

        fn queue_remote(&self, id: &str, source: &str, output: &str) {
            let size = std::fs::metadata(source).unwrap().len() as i64;
            queue_job(&self.ctx.db, id, source, output, size);
            self.ctx
                .db
                .lock()
                .unwrap()
                .execute(
                    "UPDATE jobs SET remote_host = 'unraid' WHERE id = ?1",
                    params![id],
                )
                .unwrap();
        }

        fn row(
            &self,
            id: &str,
        ) -> (
            String,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<String>,
        ) {
            self.ctx
                .db
                .lock()
                .unwrap()
                .query_row(
                    "SELECT status, converted_size, source_size, source_mtime, error_message
                     FROM jobs WHERE id = ?1",
                    params![id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .unwrap()
        }

        /// Nothing of a job is left in staging, and what the staging directory held besides
        /// ConvertBar's own files survived.
        fn staging_is_empty(&self) -> bool {
            let staging = &self.setup().staging;
            assert_eq!(
                std::fs::read_to_string(staging.join("not-ours.txt"))
                    .ok()
                    .as_deref(),
                Some("someone else's"),
                "emptying staging touched a file ConvertBar did not write"
            );
            ["source", "result"].iter().all(|sub| {
                std::fs::read_dir(staging.join(sub)).map_or(true, |mut d| d.next().is_none())
            })
        }

        fn ram_folder(&self) -> std::path::PathBuf {
            self.setup().staging.join("ramdisk")
        }

        /// The `-i` of every HandBrake run, as "ram", "ssd" or the path itself.
        fn encoded_on(&self) -> Vec<String> {
            std::fs::read_to_string(&self.hb_inputs)
                .unwrap_or_default()
                .lines()
                .map(|l| {
                    if std::path::Path::new(l).starts_with(self.ram_folder().join("source")) {
                        "ram".to_string()
                    } else if std::path::Path::new(l)
                        .starts_with(self.setup().staging.join("source"))
                    {
                        "ssd".to_string()
                    } else {
                        l.to_string()
                    }
                })
                .collect()
        }

        /// What HandBrake does in place of its normal run while its output is on the RAM disk.
        fn on_the_ram_disk(&self, script: &str) {
            std::fs::write(self.hb_inputs.with_file_name("on-ram.sh"), script).unwrap();
        }

        fn set_job(&self, id: &str, assignment: &str) {
            let db = self.ctx.db.lock().unwrap();
            let sql = format!("UPDATE jobs SET {assignment} WHERE id = ?1");
            assert_eq!(db.execute(&sql, params![id]).unwrap(), 1);
        }

        fn pushes(&self) -> usize {
            crate::remote::testing::shim_log(self.setup())
                .iter()
                .filter(|s| *s == "push")
                .count()
        }

        fn pushed(&self) -> bool {
            crate::remote::testing::shim_log(self.setup())
                .iter()
                .any(|s| s == "push")
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_remote_in_place_job_replaces_the_original_on_its_host_keeping_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let world = RemoteWorld::new("smaller");
        let film = world.host_file("show/film.mkv", "the original, much larger", 0o640);
        world.queue_remote("j1", &film, &film);

        process_queue(&world.ctx);

        let (status, converted, size, mtime, error) = world.row("j1");
        assert_eq!(status, "done", "{error:?}");
        assert_eq!(converted, Some(7));
        assert_eq!(std::fs::read_to_string(&film).unwrap(), "smaller");
        assert_eq!(
            std::fs::metadata(&film).unwrap().permissions().mode() & 0o777,
            0o640,
            "the replaced file keeps the original's mode"
        );
        // The fingerprint is the host's stat of the replaced file, never a staging stat: a
        // re-scan stats the file on the host, and only that can recognize it as done.
        let now = crate::probe_cache::file_identity(&film).unwrap();
        assert_eq!((size, mtime), (Some(now.size), Some(now.mtime)));
        // HandBrake read the staged copy, never the path on the host.
        let inputs = std::fs::read_to_string(&world.hb_inputs).unwrap();
        assert_eq!(
            inputs.trim(),
            crate::remote::staged_source(&world.setup().staging, &film)
                .to_string_lossy()
                .as_ref()
        );
        assert_eq!(
            crate::remote::testing::shim_log(world.setup()),
            ["inspect", "stat", "pull", "stat", "push", "finalize"]
        );
        let left: Vec<_> = std::fs::read_dir(world.root.join("show"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(left, ["film.mkv"], "no marked temp is left beside it");
        assert!(world.staging_is_empty(), "staging ends empty");
        let phases: Vec<serde_json::Value> = world
            .sink
            .payloads("job-phase")
            .into_iter()
            .map(|p| p["phase"].clone())
            .collect();
        assert_eq!(
            phases,
            [
                serde_json::json!("Pulling…"),
                serde_json::Value::Null,
                serde_json::json!("Pushing…"),
                serde_json::json!("Verifying…"),
                serde_json::Value::Null
            ]
        );
    }

    #[test]
    #[cfg(unix)]
    fn the_low_disk_gate_for_a_remote_job_measures_staging_and_leaves_it_queued() {
        let world = RemoteWorld::new("smaller");
        // A host path with no local counterpart: measuring it here fails open and never gates,
        // so only a measurement of staging trips the gate.
        let film = "/no-such-dir-on-this-machine/film.mkv";
        queue_job(&world.ctx.db, "j1", film, film, 1);
        world
            .ctx
            .db
            .lock()
            .unwrap()
            .execute("UPDATE jobs SET remote_host = 'unraid'", [])
            .unwrap();
        // More than any disk has: the gate trips on staging's volume.
        set_setting(&world.ctx.db, "low_disk_min_gb", "1000000000");

        process_queue(&world.ctx);

        assert_eq!(world.row("j1").0, "queued");
        let pause = world.ctx.converter.low_disk_pause().expect("gated");
        assert_eq!(
            pause.path,
            world.setup().staging.to_string_lossy(),
            "the reason names staging, not a path on the host"
        );
        assert!(
            crate::remote::testing::shim_log(world.setup()).is_empty(),
            "nothing ran on the host"
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_job_that_fits_is_staged_on_a_disk_of_its_own_and_the_ssd_stays_untouched() {
        let (world, disk) = RemoteWorld::with_ram_disk("smaller");
        let film = world.host_file("film.mkv", "the original, much larger", 0o644);
        let other = world.host_file("other.mkv", "another original, larger", 0o644);
        world.queue_remote("j1", &film, &film);
        world.queue_remote("j2", &other, &other);
        world.set_job("j2", "queue_order = 1");
        // Looked at from inside the turn: after it, staging is empty either way. The free space
        // of the SSD does not matter to a job that writes nothing there.
        let ssd = world.setup().staging.clone();
        for step in ["pull", "push"] {
            crate::remote::testing::hook_before(
                world.setup(),
                step,
                &format!(
                    "cd '{}' && {{ [ -e source ] || [ -e result ]; }} && touch wrote-to-ssd\nexit 0",
                    ssd.display()
                ),
            );
        }
        set_setting(&world.ctx.db, "low_disk_min_gb", "1000000000");

        process_queue(&world.ctx);

        for (id, path) in [("j1", &film), ("j2", &other)] {
            assert_eq!(world.row(id).0, "done", "{:?}", world.row(id).4);
            assert_eq!(std::fs::read_to_string(path).unwrap(), "smaller");
        }
        assert_eq!(world.encoded_on(), ["ram", "ram"]);
        assert!(!ssd.join("wrote-to-ssd").exists());
        assert_eq!(
            disk.calls(),
            [
                "attach 1073741824",
                "mount /dev/disk91",
                "remove /dev/disk91",
                "attach 1073741824",
                "mount /dev/disk92",
                "remove /dev/disk92"
            ],
            "one disk for each job, gone before the next"
        );
        assert!(world.staging_is_empty());
        assert!(!world.ram_folder().exists());
    }

    #[test]
    #[cfg(unix)]
    fn every_other_job_uses_the_ssd_and_makes_no_disk() {
        // 97 % of 1 GiB is 1041529569 bytes: twice 520764784 fits, one byte more does not.
        let cases: [(&str, &str, &str, bool, bool); 9] = [
            ("the largest that fits", "1", "520764784", false, true),
            ("one byte too large", "1", "520764785", false, false),
            ("unknown size", "1", "NULL", false, false),
            ("size zero", "1", "0", false, false),
            ("off", "0", "24", false, false),
            ("not a number", "lots", "24", false, false),
            ("infinite", "inf", "24", false, false),
            ("negative", "-4", "24", false, false),
            ("memory is short", "1", "24", true, false),
        ];
        for (case, setting, size, short, on_ram) in cases {
            let (world, disk) = RemoteWorld::with_ram_disk("smaller");
            let film = world.host_file("film.mkv", "the original, much larger", 0o644);
            world.queue_remote("j1", &film, &film);
            world.set_job("j1", &format!("original_size = {size}"));
            set_setting(&world.ctx.db, "remote_ram_disk_gb", setting);
            disk.set(|d| d.memory_is_short = short);

            process_queue(&world.ctx);

            assert_eq!(world.row("j1").0, "done", "{case}");
            let place = if on_ram { "ram" } else { "ssd" };
            assert_eq!(world.encoded_on(), [place], "{case}");
            assert_eq!(disk.calls().is_empty(), !on_ram, "{case}");
        }

        // A size over a quarter of the memory (16 GiB in the fake) counts as that quarter.
        let (world, disk) = RemoteWorld::with_ram_disk("smaller");
        let film = world.host_file("film.mkv", "the original, much larger", 0o644);
        world.queue_remote("j1", &film, &film);
        set_setting(&world.ctx.db, "remote_ram_disk_gb", "500");
        process_queue(&world.ctx);
        assert_eq!(disk.calls()[0], "attach 17179869184");

        // A size that is set, on a machine that can make no RAM disk.
        let world = RemoteWorld::new("smaller");
        let film = world.host_file("film.mkv", "the original, much larger", 0o644);
        world.queue_remote("j1", &film, &film);
        set_setting(&world.ctx.db, "remote_ram_disk_gb", "4");
        process_queue(&world.ctx);
        assert_eq!(world.row("j1").0, "done");
        assert_eq!(world.encoded_on(), ["ssd"]);

        // A local job never asks for one, whatever its size.
        let (world, disk) = RemoteWorld::with_ram_disk("smaller");
        let film = world.host_file("film.mkv", "the original, much larger", 0o644);
        queue_job(&world.ctx.db, "j1", &film, &film, 24);
        process_queue(&world.ctx);
        assert_eq!(world.row("j1").0, "done");
        assert_eq!(world.encoded_on(), [film]);
        assert!(disk.calls().is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn the_disk_goes_at_the_end_of_every_turn_however_it_ends() {
        type Prepare = fn(&RemoteWorld, &str);
        let cases: [(&str, &str, &str, Prepare); 4] = [
            (
                "no gain",
                "a re-encode larger than the original",
                "skipped",
                |_, _| {},
            ),
            ("gone", "smaller", "error", |_, film| {
                std::fs::remove_file(film).unwrap()
            }),
            ("outage", "smaller", "error", |w, _| {
                crate::remote::testing::fail_unreachable(w.setup(), "push")
            }),
            ("empty output", "", "error", |_, _| {}),
        ];
        for (case, result, status, prepare) in cases {
            let (world, disk) = RemoteWorld::with_ram_disk(result);
            let film = world.host_file("film.mkv", "the original, much larger", 0o644);
            world.queue_remote("j1", &film, &film);
            prepare(&world, &film);

            process_queue(&world.ctx);

            assert_eq!(world.row("j1").0, status, "{case}");
            assert_eq!(disk.calls().last().unwrap(), "remove /dev/disk91", "{case}");
            assert_eq!(disk.calls().len(), 3, "{case}: no second attempt");
            assert!(!world.ram_folder().exists(), "{case}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_cancel_on_the_ram_disk_removes_it_and_the_job_does_not_run_again() {
        for step in ["pull", "push"] {
            let (world, disk) = RemoteWorld::with_ram_disk("smaller");
            let film = world.host_file("film.mkv", "the original, much larger", 0o644);
            world.queue_remote("j1", &film, &film);
            // Full as well: the Cancel wins.
            disk.set(|d| d.full_once = (step == "pull").then_some("source"));
            crate::remote::testing::hook_before(
                world.setup(),
                step,
                "exec >/dev/null 2>&1\nsleep 30",
            );

            std::thread::scope(|s| {
                let queue = s.spawn(|| process_queue(&world.ctx));
                world.wait_for_step(step);
                crate::control::cancel_conversion(&world.ctx).unwrap();
                queue.join().unwrap();
            });

            let (status, _, _, _, error) = world.row("j1");
            assert_eq!(
                (status.as_str(), error.as_deref()),
                ("error", Some("Cancelled by user")),
                "{step}"
            );
            assert_eq!(disk.calls().last().unwrap(), "remove /dev/disk91", "{step}");
            assert_eq!(disk.calls().len(), 3, "{step}");
            assert!(world.staging_is_empty(), "{step}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_disk_that_fills_during_the_encode_sends_the_job_to_the_ssd_and_nothing_short_is_pushed() {
        // Whatever HandBrake says. The first case is the dangerous one: exit 0 and a short
        // result that would win the size comparison and replace the original.
        for (case, on_ram) in [
            ("short, exit 0", "printf x > \"$out\"; exit 0"),
            ("empty, exit 0", ": > \"$out\"; exit 0"),
            (
                "an error",
                "printf x > \"$out\"; echo 'No space left on device' >&2; exit 4",
            ),
        ] {
            let (world, disk) = RemoteWorld::with_ram_disk("smaller");
            let film = world.host_file("film.mkv", "the original, much larger", 0o644);
            let other = world.host_file("other.mkv", "another original, larger", 0o644);
            world.queue_remote("j1", &film, &film);
            world.queue_remote("j2", &other, &other);
            world.set_job("j2", "queue_order = 1, original_size = NULL");
            disk.set(|d| d.full_once = Some("result"));
            world.on_the_ram_disk(on_ram);

            process_queue(&world.ctx);

            let (status, converted, _, _, error) = world.row("j1");
            assert_eq!((status.as_str(), converted), ("done", Some(7)), "{case}");
            assert_eq!(error, None, "{case}");
            assert_eq!(std::fs::read_to_string(&film).unwrap(), "smaller", "{case}");
            assert_eq!(
                world.encoded_on(),
                ["ram", "ssd", "ssd"],
                "{case}: again at once, on the SSD"
            );
            let done: Vec<_> = world
                .sink
                .payloads("job-completed")
                .iter()
                .map(|p| p["job_id"].as_str().unwrap().to_string())
                .collect();
            assert_eq!(done, ["j1", "j2"], "{case}: at its old place in the queue");
            assert_eq!(world.pushes(), 2, "{case}: one push for each job");
            assert_eq!(disk.calls().len(), 3, "{case}: one disk, gone");
            let events = world.webhook_events();
            assert_eq!(events.len(), 2, "{case}: one post-convert for each job");
            assert!(events.iter().all(|e| e["status"] == "done"), "{case}");
            assert!(world.sink.payloads("job-error").is_empty(), "{case}");
            assert!(world.staging_is_empty(), "{case}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_pull_that_fails_on_a_full_disk_is_neither_an_outage_nor_an_error() {
        // 255 is how an unreachable host answers, and also how ssh ends when it cannot write the
        // file here. With the disk full it says nothing about the host.
        for code in [255, 1] {
            let (world, disk) = RemoteWorld::with_ram_disk("smaller");
            let film = world.host_file("film.mkv", "the original, much larger", 0o644);
            world.queue_remote("j1", &film, &film);
            disk.set(|d| d.full_once = Some("source"));
            crate::remote::testing::hook_before(
                world.setup(),
                "pull",
                &format!("mv \"$0\" \"$0.used\"\nexit {code}"),
            );

            process_queue(&world.ctx);

            assert_eq!(world.row("j1").0, "done", "{code}: {:?}", world.row("j1").4);
            assert_eq!(world.encoded_on(), ["ssd"], "{code}");
            assert_eq!(world.ctx.converter.unreachable_stop(), None, "{code}");
            assert_eq!(world.setting(UNREACHABLE_JOB_KEY), None, "{code}");
            assert_ne!(
                world.setting("queue_paused").as_deref(),
                Some("true"),
                "{code}"
            );
            assert_eq!(world.webhook_events().len(), 1, "{code}");
            assert_eq!(disk.calls().len(), 3, "{code}");
        }

        // With room left on the disk, 255 is the outage it always was.
        let (world, _disk) = RemoteWorld::with_ram_disk("smaller");
        let film = world.host_file("film.mkv", "the original, much larger", 0o644);
        world.queue_remote("j1", &film, &film);
        crate::remote::testing::fail_unreachable(world.setup(), "pull");
        process_queue(&world.ctx);
        assert_eq!(world.row("j1").0, "error");
        assert!(world.ctx.converter.unreachable_stop().is_some());
    }

    #[test]
    #[cfg(unix)]
    fn a_cancel_and_a_quit_win_over_a_full_disk() {
        for quit in [false, true] {
            let (world, disk) = RemoteWorld::with_ram_disk("smaller");
            let film = world.host_file("film.mkv", "the original, much larger", 0o644);
            world.queue_remote("j1", &film, &film);
            disk.set(|d| d.full_once = Some("result"));
            let started = world.root.join("started");
            world.on_the_ram_disk(&format!("touch '{}'; exec sleep 30", started.display()));

            std::thread::scope(|s| {
                let queue = s.spawn(|| process_queue(&world.ctx));
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
                while !started.exists() {
                    assert!(std::time::Instant::now() < deadline, "never encoded");
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                if quit {
                    kill_active_child(&world.ctx.converter);
                } else {
                    crate::control::cancel_conversion(&world.ctx).unwrap();
                }
                queue.join().unwrap();
            });

            let (status, _, _, _, error) = world.row("j1");
            if quit {
                assert_eq!(status, "encoding", "left for the next start's recovery");
                assert!(
                    !disk.calls().iter().any(|c| c.starts_with("remove")),
                    "left mounted, where the next start finds it: a server that ends between \
                     unmount and detach leaves a disk that nothing can find again"
                );
            } else {
                assert_eq!(
                    (status.as_str(), error.as_deref()),
                    ("error", Some("Cancelled by user"))
                );
            }
            assert_eq!(world.encoded_on(), ["ram"]);
            assert!(!world.pushed());
        }
    }
    #[test]
    #[cfg(unix)]
    fn a_cancel_that_meets_the_way_back_into_the_queue_still_wins() {
        // The row is queued again while the disk is being removed, but for the user the job still
        // runs. A Cancel then must not be lost.
        let (world, disk) = RemoteWorld::with_ram_disk("smaller");
        let film = world.host_file("film.mkv", "the original, much larger", 0o644);
        world.queue_remote("j1", &film, &film);
        disk.set(|d| {
            d.full_once = Some("result");
            d.remove_takes = std::time::Duration::from_secs(1);
        });

        std::thread::scope(|s| {
            let queue = s.spawn(|| process_queue(&world.ctx));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while disk.calls().len() < 3 {
                assert!(std::time::Instant::now() < deadline, "never removed");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert_eq!(world.row("j1").0, "queued");
            crate::control::cancel_conversion(&world.ctx).unwrap();
            queue.join().unwrap();
        });

        let (status, _, _, _, error) = world.row("j1");
        assert_eq!(
            (status.as_str(), error.as_deref()),
            ("error", Some("Cancelled by user"))
        );
        assert_eq!(world.encoded_on(), ["ram"], "it does not run again");
    }

    #[test]
    #[cfg(unix)]
    fn an_in_place_job_that_leaves_a_full_disk_is_dropped_when_the_mode_turned_keep() {
        // Under `keep` no in-place job may wait in the queue: it would be pulled and encoded a
        // second time, for a result that is thrown away.
        let (world, disk) = RemoteWorld::with_ram_disk("smaller");
        let film = world.host_file("film.mkv", "the original, much larger", 0o644);
        world.queue_remote("j1", &film, &film);
        disk.set(|d| d.full_once = Some("result"));
        let (at, go) = (world.root.join("at"), world.root.join("go"));
        world.on_the_ram_disk(&format!(
            "touch '{}'; while [ ! -e '{}' ]; do sleep 0.05; done",
            at.display(),
            go.display()
        ));

        std::thread::scope(|s| {
            let queue = s.spawn(|| process_queue(&world.ctx));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while !at.exists() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            crate::settings_ops::update_setting(&world.ctx, "cleanup_mode", "keep").unwrap();
            std::fs::write(&go, "").unwrap();
            queue.join().unwrap();
        });

        assert_eq!(world.encoded_on(), ["ram"]);
        let left: i64 = world
            .ctx
            .db
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM jobs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 0);
        assert!(!world.sink.payloads("queue-updated").is_empty());
        assert_eq!(
            std::fs::read_to_string(&film).unwrap(),
            "the original, much larger"
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_disk_that_cannot_be_made_sends_the_job_to_the_ssd_without_an_error() {
        for mount_fails in [false, true] {
            let (world, disk) = RemoteWorld::with_ram_disk("smaller");
            let film = world.host_file("film.mkv", "the original, much larger", 0o644);
            world.queue_remote("j1", &film, &film);
            disk.set(|d| {
                d.attach_fails = !mount_fails;
                d.mount_fails = mount_fails;
            });

            process_queue(&world.ctx);

            assert_eq!(world.row("j1").0, "done", "mount fails: {mount_fails}");
            assert_eq!(world.encoded_on(), ["ssd"]);
            let mut want = vec!["attach 1073741824"];
            if mount_fails {
                want.extend(["mount /dev/disk91", "remove /dev/disk91"]);
            }
            assert_eq!(disk.calls(), want, "tried once, and nothing left behind");
            assert_eq!(world.webhook_events().len(), 1, "one post-convert event");
            assert_eq!(world.pushes(), 1);
            assert!(world.sink.payloads("job-error").is_empty());
        }

        // A row that cannot be put back is booked: left `encoding`, nothing would run or cancel it
        // until the next start.
        let (world, disk) = RemoteWorld::with_ram_disk("smaller");
        let film = world.host_file("film.mkv", "the original, much larger", 0o644);
        world.queue_remote("j1", &film, &film);
        disk.set(|d| d.attach_fails = true);
        world
            .ctx
            .db
            .lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER stay BEFORE UPDATE OF status ON jobs WHEN NEW.status = 'queued'
                 BEGIN SELECT RAISE(ABORT, 'disk I/O error'); END",
            )
            .unwrap();
        process_queue(&world.ctx);
        let (status, _, _, _, error) = world.row("j1");
        assert_eq!(status, "error");
        assert!(error.unwrap().contains("disk I/O error"));

        // Marked "SSD only", it then meets the low-disk stop like any other job, and keeps its
        // mark: with room again, it does not ask for a disk a second time.
        let (world, disk) = RemoteWorld::with_ram_disk("smaller");
        let film = world.host_file("film.mkv", "the original, much larger", 0o644);
        world.queue_remote("j1", &film, &film);
        disk.set(|d| d.attach_fails = true);
        set_setting(&world.ctx.db, "low_disk_min_gb", "1000000000");
        process_queue(&world.ctx);
        assert_eq!(world.row("j1").0, "queued");
        assert!(world.ctx.converter.low_disk_pause().is_some());
        disk.set(|d| d.attach_fails = false);
        set_setting(&world.ctx.db, "low_disk_min_gb", "0");
        process_queue(&world.ctx);
        assert_eq!(world.row("j1").0, "done");
        assert_eq!(world.encoded_on(), ["ssd"]);
        assert_eq!(disk.calls(), ["attach 1073741824"]);
    }

    #[test]
    #[cfg(unix)]
    fn a_job_published_before_an_outage_is_still_booked_done_when_no_disk_can_be_made() {
        // ADR 0007's edge needs the marker that the job was re-queued after an outage. The turn
        // that failed to make a disk never looked at the host, so it must not spend it.
        let (world, disk) = RemoteWorld::with_ram_disk("unused");
        disk.set(|d| d.attach_fails = true);
        let source = world.root.join("talk.wmv").to_string_lossy().into_owned();
        let output = world.host_file("talk.mkv", "published", 0o644);
        queue_job(&world.ctx.db, "j1", &source, &output, 100);
        world.set_job("j1", "remote_host = 'unraid'");
        write_setting(
            &world.ctx.db.lock().unwrap(),
            REQUEUED_AFTER_OUTAGE_KEY,
            Some("j1"),
        );

        process_queue(&world.ctx);

        let (status, converted, _, _, error) = world.row("j1");
        assert_eq!((status.as_str(), converted), ("done", Some(9)), "{error:?}");
        assert_eq!(world.setting(REQUEUED_AFTER_OUTAGE_KEY), None);
    }

    #[test]
    #[cfg(unix)]
    fn a_disk_that_cannot_be_removed_sends_later_jobs_to_the_ssd_until_it_goes() {
        let (world, disk) = RemoteWorld::with_ram_disk("smaller");
        let films: Vec<String> = (1..=2)
            .map(|n| world.host_file(&format!("film{n}.mkv"), "the original, much larger", 0o644))
            .collect();
        disk.set(|d| d.remove_fails = true);
        world.queue_remote("j1", &films[0], &films[0]);
        world.queue_remote("j2", &films[1], &films[1]);
        world.set_job("j2", "queue_order = 1");

        process_queue(&world.ctx);

        assert_eq!(world.row("j1").0, "done", "its result stands");
        assert_eq!(world.row("j2").0, "done");
        assert_eq!(world.encoded_on(), ["ram", "ssd"]);
        assert_eq!(
            disk.calls(),
            [
                "attach 1073741824",
                "mount /dev/disk91",
                "remove /dev/disk91",
                "remove /dev/disk91"
            ],
            "the second job tries again, and makes none beside it"
        );

        // It is tried again whatever the next job uses, above all while memory is short: the disk
        // may be what makes it short.
        disk.set(|d| {
            d.remove_fails = false;
            d.memory_is_short = true;
        });
        let film = world.host_file("film4.mkv", "the original, much larger", 0o644);
        world.queue_remote("j4", &film, &film);
        process_queue(&world.ctx);
        assert_eq!(world.encoded_on(), ["ram", "ssd", "ssd"]);
        assert_eq!(disk.calls().len(), 5, "removed at last");
        assert!(!world.ram_folder().exists());

        disk.set(|d| d.memory_is_short = false);
        let film = world.host_file("film3.mkv", "the original, much larger", 0o644);
        world.queue_remote("j3", &film, &film);
        process_queue(&world.ctx);
        assert_eq!(world.row("j3").0, "done");
        assert_eq!(world.encoded_on(), ["ram", "ssd", "ssd", "ram"]);
        assert!(!world.ram_folder().exists());
    }

    #[test]
    #[cfg(unix)]
    fn a_transfer_killed_by_nobody_here_is_booked_not_left_encoding() {
        // Only a cancel or a shutdown owns a killed transfer. Anything else that kills ssh
        // (the OOM killer, a stray `kill`) is a failure: unbooked, the row would sit at
        // `encoding` until the next restart.
        for step in ["pull", "push"] {
            let world = RemoteWorld::new("smaller");
            let film = world.host_file("film.mkv", "the original, much larger", 0o644);
            world.queue_remote("j1", &film, &film);
            crate::remote::testing::hook_before(world.setup(), step, "kill -9 $PPID");

            process_queue(&world.ctx);

            let (status, _, _, _, error) = world.row("j1");
            assert_eq!(status, "error", "{step}");
            assert!(
                error.as_deref().unwrap_or_default().contains("interrupted"),
                "{step}: {error:?}"
            );
            assert_eq!(
                std::fs::read_to_string(&film).unwrap(),
                "the original, much larger",
                "{step}"
            );
            assert!(world.staging_is_empty(), "{step}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_cancel_during_a_transfer_is_booked_and_leaves_the_original() {
        // The push runs after HandBrake has exited; the job must still be current so Cancel
        // reaches it, and no half-pushed temp may stay on the host. Nothing local is deleted.
        for step in ["pull", "push"] {
            let world = RemoteWorld::new("smaller");
            let film = world.host_file("film.mkv", "the original, much larger", 0o644);
            world.queue_remote("j1", &film, &film);
            // Off the transfer's pipes, or the orphaned sleep holds stderr open after the kill.
            crate::remote::testing::hook_before(
                world.setup(),
                step,
                "exec >/dev/null 2>&1\nsleep 30",
            );

            std::thread::scope(|s| {
                let queue = s.spawn(|| process_queue(&world.ctx));
                world.wait_for_step(step);
                crate::control::cancel_conversion(&world.ctx).unwrap();
                queue.join().unwrap();
            });

            let (status, _, _, _, error) = world.row("j1");
            assert_eq!(
                (status.as_str(), error.as_deref()),
                ("error", Some("Cancelled by user")),
                "{step}"
            );
            assert_eq!(
                std::fs::read_to_string(&film).unwrap(),
                "the original, much larger",
                "{step}"
            );
            assert!(
                !world.root.join(".film.convertbar-tmp.mkv").exists(),
                "{step}"
            );
            assert!(world.staging_is_empty(), "{step}");
            assert!(
                world.ctx.converter.current_job_id.lock().unwrap().is_none(),
                "{step}"
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn pause_freezes_a_transfer_and_between_transfers_waits_for_the_job() {
        use std::time::Duration;
        // During a transfer the ssh process is the current child: Pause stops it, Resume
        // continues it.
        let world = RemoteWorld::new("smaller");
        let film = world.host_file("film.mkv", "the original, much larger", 0o644);
        world.queue_remote("j1", &film, &film);
        crate::remote::testing::hook_before(world.setup(), "pull", "exec >/dev/null 2>&1\nsleep 1");
        std::thread::scope(|s| {
            let queue = s.spawn(|| process_queue(&world.ctx));
            world.wait_for_step("pull");
            crate::control::pause_conversion(&world.ctx).unwrap();
            assert_eq!(world.row("j1").0, "paused");
            // Long enough for the hook to finish: a frozen ssh never starts the pull itself.
            std::thread::sleep(Duration::from_millis(1500));
            assert_eq!(world.row("j1").0, "paused");
            assert!(!world.ran("stat", 2), "the pull is frozen, not finished");
            crate::control::resume_conversion(&world.ctx).unwrap();
            queue.join().unwrap();
        });
        assert_eq!(world.row("j1").0, "done");

        // During finalize there is no child to stop: Pause arms pause-after-current, and Cancel
        // is refused, because a finalize past its last line has already replaced the file.
        let world = RemoteWorld::new("smaller");
        let film = world.host_file("film.mkv", "the original, much larger", 0o644);
        let other = world.host_file("other.mkv", "another original, larger", 0o644);
        world.queue_remote("j1", &film, &film);
        world.queue_remote("j2", &other, &other);
        world
            .ctx
            .db
            .lock()
            .unwrap()
            .execute("UPDATE jobs SET queue_order = 1 WHERE id = 'j2'", [])
            .unwrap();
        crate::remote::testing::hook_before(world.setup(), "finalize", "sleep 1");
        std::thread::scope(|s| {
            let queue = s.spawn(|| process_queue(&world.ctx));
            world.wait_for_step("finalize");
            crate::control::pause_conversion(&world.ctx).unwrap();
            assert!(crate::control::get_pause_after_current(&world.ctx));
            let refused = crate::control::cancel_conversion(&world.ctx).unwrap_err();
            assert_eq!(refused, "finishing on unraid; try again in a moment");
            queue.join().unwrap();
        });
        assert_eq!(world.row("j1").0, "done");
        assert_eq!(std::fs::read_to_string(&film).unwrap(), "smaller");
        assert_eq!(world.row("j2").0, "queued", "paused after the current job");
        assert_eq!(world.setting("queue_paused").as_deref(), Some("true"));
        assert!(
            world.ctx.converter.finalizing_on.lock().unwrap().is_none(),
            "Cancel works again once the turn is over"
        );

        // The job that Pause armed for ends in an error instead (its original changed during
        // finalize): the queue still pauses after it, and only Resume with nothing frozen
        // takes the pause back.
        for resume in [false, true] {
            let world = RemoteWorld::new("smaller");
            let film = world.host_file("film.mkv", "the original, much larger", 0o644);
            let other = world.host_file("other.mkv", "another original, larger", 0o644);
            world.queue_remote("j1", &film, &film);
            world.queue_remote("j2", &other, &other);
            world
                .ctx
                .db
                .lock()
                .unwrap()
                .execute("UPDATE jobs SET queue_order = 1 WHERE id = 'j2'", [])
                .unwrap();
            crate::remote::testing::hook_before(
                world.setup(),
                "finalize",
                &format!("sleep 1\nprintf ' edited' >> '{film}'"),
            );
            std::thread::scope(|s| {
                let queue = s.spawn(|| process_queue(&world.ctx));
                world.wait_for_step("finalize");
                crate::control::pause_conversion(&world.ctx).unwrap();
                if resume {
                    crate::control::resume_conversion(&world.ctx).unwrap();
                }
                queue.join().unwrap();
            });
            assert_eq!(world.row("j1").0, "error", "resume {resume}");
            if resume {
                assert_eq!(world.row("j2").0, "done", "the pause was taken back");
            } else {
                assert_eq!(world.row("j2").0, "queued", "paused after the failed job");
                assert_eq!(world.setting("queue_paused").as_deref(), Some("true"));
            }
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_finalize_stream_cut_short_runs_nothing_on_the_host() {
        // The whole body arrives, but not the line that calls it: a connection dropped there
        // must leave the host exactly as it was, so the script is a function called last.
        let world = RemoteWorld::new("smaller");
        let film = world.host_file("film.mkv", "the original, much larger", 0o644);
        world.queue_remote("j1", &film, &film);
        crate::remote::testing::cut_stream_after(world.setup(), "finalize", "^  stat -c");

        process_queue(&world.ctx);

        let (status, _, _, _, error) = world.row("j1");
        assert_eq!(status, "error", "{error:?}");
        assert_eq!(
            std::fs::read_to_string(&film).unwrap(),
            "the original, much larger",
            "nothing replaced"
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_job_outside_the_current_roots_is_refused_before_the_pull() {
        // A row whose path lies under no configured root of its host (a root dropped from the
        // configuration after the add): nothing there may be replaced.
        let world = RemoteWorld::new("smaller");
        let elsewhere = world.root.parent().unwrap().join("old-root/film.mkv");
        std::fs::create_dir_all(elsewhere.parent().unwrap()).unwrap();
        std::fs::write(&elsewhere, "the original, much larger").unwrap();
        let film = elsewhere.to_string_lossy().into_owned();
        world.queue_remote("j1", &film, &film);

        process_queue(&world.ctx);

        let (status, _, _, _, error) = world.row("j1");
        assert_eq!(status, "error");
        assert!(error.unwrap().contains("outside the remote roots"));
        assert_eq!(
            std::fs::read_to_string(&elsewhere).unwrap(),
            "the original, much larger"
        );
        assert!(crate::remote::testing::shim_log(world.setup()).is_empty());

        // Named under the root, but a directory on the way became a symlink out of it after the
        // add: only the host can tell, and finalize would replace through the link.
        let world = RemoteWorld::new("smaller");
        let outside = world.root.parent().unwrap().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("film.mkv"), "the original, much larger").unwrap();
        std::os::unix::fs::symlink(&outside, world.root.join("Show")).unwrap();
        let film = world
            .root
            .join("Show/film.mkv")
            .to_string_lossy()
            .into_owned();
        world.queue_remote("j1", &film, &film);

        process_queue(&world.ctx);

        let (status, _, _, _, error) = world.row("j1");
        assert_eq!(status, "error");
        assert!(error.unwrap().contains("outside the remote roots"));
        assert_eq!(
            std::fs::read_to_string(outside.join("film.mkv")).unwrap(),
            "the original, much larger"
        );
        assert!(!world.ran("pull", 1), "nothing pulled through the link");
    }

    #[cfg(unix)]
    impl RemoteWorld {
        fn names_in(&self, rel: &str) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(self.root.join(rel))
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }

        /// Queues an in-place job for a path that does not exist on the host.
        fn queue_remote_missing(&self, id: &str, path: &str) {
            queue_job(&self.ctx.db, id, path, path, 1);
            self.ctx
                .db
                .lock()
                .unwrap()
                .execute(
                    "UPDATE jobs SET remote_host = 'unraid' WHERE id = ?1",
                    params![id],
                )
                .unwrap();
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_remote_new_name_is_published_and_the_original_deleted_or_kept_by_the_mode() {
        for (mode, originals_left) in [("delete", false), ("keep", true)] {
            let world = RemoteWorld::new("smaller");
            set_setting(&world.ctx.db, "cleanup_mode", mode);
            let wmv = world.host_file("talk.wmv", "the original, much larger", 0o600);
            let mkv = world.root.join("talk.mkv").to_string_lossy().into_owned();
            world.queue_remote("j1", &wmv, &mkv);

            process_queue(&world.ctx);

            let (status, _, _, _, error) = world.row("j1");
            assert_eq!(status, "done", "{mode}: {error:?}");
            assert_eq!(std::fs::read_to_string(&mkv).unwrap(), "smaller", "{mode}");
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    std::fs::metadata(&mkv).unwrap().permissions().mode() & 0o777,
                    0o600,
                    "{mode}: the new name takes over the original's mode"
                );
            }
            let mut want = vec!["talk.mkv".to_string()];
            if originals_left {
                want.push("talk.wmv".to_string());
            }
            assert_eq!(world.names_in(""), want, "{mode}");
            assert!(world.staging_is_empty(), "{mode}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_remote_job_whose_original_wins_or_turns_keep_in_place_pushes_nothing() {
        // The re-encode is larger: skipped, the original untouched, nothing uploaded.
        let world = RemoteWorld::new("a re-encode far larger than the original");
        let film = world.host_file("film.mkv", "small", 0o644);
        world.queue_remote("j1", &film, &film);
        process_queue(&world.ctx);
        assert_eq!(world.row("j1").0, "skipped");
        assert_eq!(std::fs::read_to_string(&film).unwrap(), "small");
        assert!(!world.pushed());

        // The mode became keep while an in-place job was already past the queue: its result is
        // discarded and the row dropped, exactly as locally, and nothing reaches the host.
        let world = RemoteWorld::new("smaller");
        let film = world.host_file("film.mkv", "the original, much larger", 0o644);
        world.queue_remote("j1", &film, &film);
        set_setting(&world.ctx.db, "cleanup_mode", "keep");
        process_queue(&world.ctx);
        let rows: i64 = world
            .ctx
            .db
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM jobs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0);
        assert_eq!(
            std::fs::read_to_string(&film).unwrap(),
            "the original, much larger"
        );
        assert!(!world.pushed());
        assert!(world.staging_is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn the_mode_turning_keep_during_the_push_keeps_the_original() {
        // A push can take many minutes. Finalize goes by the mode as it is when finalize begins,
        // or a switch to keep mid-upload still deletes (or replaces) the original on the host.
        for in_place in [true, false] {
            let world = RemoteWorld::new("smaller");
            set_setting(&world.ctx.db, "cleanup_mode", "delete");
            let name = if in_place { "film.mkv" } else { "film.wmv" };
            let source = world.host_file(name, "the original, much larger", 0o644);
            let output = world.root.join("film.mkv").to_string_lossy().into_owned();
            world.queue_remote("j1", &source, &output);
            crate::remote::testing::hook_before(world.setup(), "push", "sleep 1");

            std::thread::scope(|s| {
                let queue = s.spawn(|| process_queue(&world.ctx));
                world.wait_for_step("push");
                set_setting(&world.ctx.db, "cleanup_mode", "keep");
                queue.join().unwrap();
            });

            assert_eq!(
                std::fs::read_to_string(&source).unwrap(),
                "the original, much larger",
                "in place: {in_place}"
            );
            if in_place {
                // Discarded as the local keep backstop does: no row, and no temp left behind.
                let rows: i64 = world
                    .ctx
                    .db
                    .lock()
                    .unwrap()
                    .query_row("SELECT COUNT(*) FROM jobs", [], |r| r.get(0))
                    .unwrap();
                assert_eq!(rows, 0);
                assert_eq!(world.names_in(""), ["film.mkv"]);
            } else {
                assert_eq!(world.row("j1").0, "done");
                assert_eq!(std::fs::read_to_string(&output).unwrap(), "smaller");
                assert_eq!(world.names_in(""), ["film.mkv", "film.wmv"]);
            }
            assert!(world.staging_is_empty(), "in place: {in_place}");
        }
    }

    /// One finalize refusal: what the host is made to do just before finalize, what the error
    /// must say, and which files must be left behind.
    #[cfg(unix)]
    struct Refusal {
        name: &'static str,
        before_finalize: &'static str,
        message: &'static str,
        temp_left: bool,
        original: &'static str,
        target: Option<&'static str>,
    }

    #[test]
    #[cfg(unix)]
    fn every_finalize_refusal_names_what_happened_and_leaves_the_files_it_promises() {
        let original = "the original, much larger";
        let cases = [
            Refusal {
                name: "the original changed since the pull",
                before_finalize: "printf ' edited' >> \"$ROOT/talk.wmv\"",
                message: "changed since it was pulled",
                temp_left: true,
                original: "the original, much larger edited",
                target: None,
            },
            Refusal {
                name: "the pushed result does not match",
                before_finalize: "printf 'x' >> \"$ROOT/.talk.convertbar-tmp.mkv\"",
                message: "did not match",
                temp_left: false,
                original,
                target: None,
            },
            Refusal {
                name: "the name appeared on the host",
                before_finalize: "printf 'somebody else' > \"$ROOT/talk.mkv\"",
                message: "already exists",
                temp_left: true,
                original,
                target: Some("somebody else"),
            },
        ];
        for case in cases {
            let world = RemoteWorld::new("smaller");
            let wmv = world.host_file("talk.wmv", original, 0o644);
            let mkv = world.root.join("talk.mkv");
            world.queue_remote("j1", &wmv, &mkv.to_string_lossy());
            crate::remote::testing::hook_before(
                world.setup(),
                "finalize",
                &format!("ROOT='{}'\n{}", world.root.display(), case.before_finalize),
            );

            process_queue(&world.ctx);

            let (status, _, _, _, error) = world.row("j1");
            let error = error.unwrap_or_default();
            assert_eq!(status, "error", "{}", case.name);
            assert!(error.contains(case.message), "{}: {error}", case.name);
            assert_eq!(
                std::fs::read_to_string(&wmv).unwrap(),
                case.original,
                "{}",
                case.name
            );
            let temp = world.root.join(".talk.convertbar-tmp.mkv");
            assert_eq!(temp.exists(), case.temp_left, "{}", case.name);
            if case.temp_left {
                assert!(
                    error.contains(&*temp.to_string_lossy()),
                    "{}: the message names the temp left behind: {error}",
                    case.name
                );
            }
            assert_eq!(
                std::fs::read_to_string(&mkv).ok().as_deref(),
                case.target,
                "{}: nothing was published or overwritten",
                case.name
            );
            assert!(world.staging_is_empty(), "{}", case.name);
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_remote_chown_failure_leaves_both_files() {
        let world = RemoteWorld::new("smaller");
        let film = world.host_file("film.mkv", "the original, much larger", 0o644);
        world.queue_remote("j1", &film, &film);
        crate::remote::testing::failing_program(world.setup(), "finalize", "chown");

        process_queue(&world.ctx);

        let (status, _, _, _, error) = world.row("j1");
        assert_eq!(status, "error");
        assert!(error.unwrap().contains("owner, group and mode"));
        assert_eq!(
            std::fs::read_to_string(&film).unwrap(),
            "the original, much larger"
        );
        assert!(world.root.join(".film.convertbar-tmp.mkv").exists());
    }

    #[test]
    #[cfg(unix)]
    fn a_short_download_is_an_error_and_nothing_is_encoded() {
        let world = RemoteWorld::new("smaller");
        let film = world.host_file("film.mkv", "the original, much larger", 0o644);
        world.queue_remote("j1", &film, &film);
        // Truncated after the baseline stat, before the stream: fewer bytes arrive than expected.
        crate::remote::testing::hook_before(
            world.setup(),
            "pull",
            &format!("printf 'short' > '{film}'"),
        );

        process_queue(&world.ctx);

        let (status, _, _, _, error) = world.row("j1");
        assert_eq!(status, "error");
        assert!(error.unwrap().contains("short"));
        assert!(!world.hb_inputs.exists(), "HandBrake never ran");
        assert!(!world.pushed());
    }

    #[test]
    #[cfg(unix)]
    fn only_a_definitely_missing_remote_source_is_no_longer_there() {
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: root reads any directory");
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let world = RemoteWorld::new("smaller");
        let gone = world.root.join("gone.mkv").to_string_lossy().into_owned();
        world.queue_remote_missing("j1", &gone);
        let locked = world.host_file("locked/film.mkv", "x", 0o644);
        world.queue_remote("j2", &locked, &locked);
        let dir = world.root.join("locked");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();

        process_queue(&world.ctx);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(
            world.row("j1").4.as_deref(),
            Some("Source file no longer exists")
        );
        let (status, _, _, _, error) = world.row("j2");
        assert_eq!(status, "error");
        assert_ne!(
            error.as_deref(),
            Some("Source file no longer exists"),
            "a source the host cannot look at is not a vanished one"
        );
        assert_eq!(
            class_of(&world.ctx.db, "j2").as_deref(),
            Some("environment")
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_condemned_remote_source_is_fingerprinted_by_the_hosts_stat() {
        let world = RemoteWorld::new("unused");
        let base = world.root.parent().unwrap().to_path_buf();
        let hb = bad_source_fake_handbrake_script(&base);
        set_setting(&world.ctx.db, "handbrake_path", &hb.to_string_lossy());
        let film = world.host_file("film.mkv", "broken bytes", 0o644);
        world.queue_remote("j1", &film, &film);

        process_queue(&world.ctx);

        assert_eq!(class_of(&world.ctx.db, "j1").as_deref(), Some("bad_source"));
        let on_host = crate::probe_cache::file_identity(&film).unwrap();
        let (_, _, size, mtime, _) = world.row("j1");
        assert_eq!((size, mtime), (Some(on_host.size), Some(on_host.mtime)));
    }

    #[test]
    #[cfg(unix)]
    fn a_remote_file_already_at_the_target_is_skipped_after_the_pull_and_says_so() {
        // The target is H.265 1080p. The add could not probe a file on the host, so the staged
        // copy is probed: an HEVC 720p source cannot improve, an H.264 one can, and with the
        // setting off nothing is probed at all.
        for (case, setting, codec, skipped) in [
            ("hevc 720p", "true", "hevc", true),
            ("h264 720p", "true", "h264", false),
            ("setting off", "false", "hevc", false),
        ] {
            let world = RemoteWorld::new("smaller");
            let base = world.root.parent().unwrap().to_path_buf();
            std::fs::write(
                base.join("scan.out"),
                format!(
                    "JSON Title Set: {{\"TitleList\": [{{\"Geometry\": {{\"Height\": 720}}, \
                     \"VideoCodec\": \"{codec}\"}}]}}\n"
                ),
            )
            .unwrap();
            let preset: String = world
                .ctx
                .db
                .lock()
                .unwrap()
                .query_row("SELECT value FROM settings WHERE key = 'preset'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            world.ctx.preset_cache.lock().unwrap().insert(
                preset,
                crate::handbrake::PresetMetadata {
                    codec: "h265".into(),
                    resolution: "1080p".into(),
                    quality: "22".into(),
                    preset: "data".into(),
                    device: String::new(),
                    container: "mkv".into(),
                },
            );
            set_setting(&world.ctx.db, "skip_by_source_media", setting);
            set_setting(&world.ctx.db, "notifications_per_file", "true");
            set_setting(
                &world.ctx.db,
                "post_convert_webhook_url",
                "http://receiver.invalid/hook",
            );
            let film = world.host_file("film.mkv", "the original, much larger", 0o644);
            world.queue_remote("j1", &film, &film);

            process_queue(&world.ctx);

            let body = only_webhook_body(&world.hooks);
            assert_eq!(body["remote_host"], "unraid", "{case}");
            let (status, kept, converted, saved, reason): (
                String,
                Option<String>,
                Option<i64>,
                Option<i64>,
                Option<String>,
            ) = world
                .ctx
                .db
                .lock()
                .unwrap()
                .query_row(
                    "SELECT status, kept_file, converted_size, space_saved, skip_reason
                     FROM jobs WHERE id = 'j1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .unwrap();
            let notes = world.sink.notifications.lock().unwrap().clone();
            if skipped {
                assert_eq!(
                    (status.as_str(), kept.as_deref(), converted, saved),
                    ("skipped", Some("original"), None, Some(0)),
                    "{case}"
                );
                assert_eq!(reason.as_deref(), Some("already_at_target"), "{case}");
                assert_eq!(body["skip_reason"], "already_at_target", "{case}");
                assert_eq!(body["status"], "skipped", "{case}");
                assert!(!world.hb_inputs.exists(), "{case}: nothing encoded");
                assert!(!world.pushed(), "{case}: nothing pushed");
                assert_eq!(
                    std::fs::read_to_string(&film).unwrap(),
                    "the original, much larger",
                    "{case}"
                );
                assert!(
                    notes
                        .iter()
                        .any(|(_, b)| b.contains("already at the target")),
                    "{case}: {notes:?}"
                );
                assert!(
                    notes
                        .iter()
                        .all(|(_, b)| !b.contains("converted was larger")),
                    "{case}: {notes:?}"
                );
            } else {
                assert_eq!(status, "done", "{case}");
                assert_eq!(reason, None, "{case}");
                assert!(body["skip_reason"].is_null(), "{case}");
                assert!(world.pushed(), "{case}");
            }
            assert!(world.staging_is_empty(), "{case}");
        }
    }

    #[cfg(unix)]
    impl RemoteWorld {
        /// Whether the shim has run `step` at least `times` times.
        fn ran(&self, step: &str, times: usize) -> bool {
            crate::remote::testing::shim_log(self.setup())
                .iter()
                .filter(|s| *s == step)
                .count()
                >= times
        }

        fn wait_for_step(&self, step: &str) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while !self.ran(step, 1) {
                assert!(std::time::Instant::now() < deadline, "{step} never started");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }

        fn setting(&self, key: &str) -> Option<String> {
            read_setting_opt(&self.ctx.db.lock().unwrap(), key)
        }

        /// Starts the queue the way Start does, and waits for the run to end.
        fn start_and_wait(&self) {
            crate::control::start_queue(&self.ctx).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while self.ctx.converter.is_running() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the queue never stopped"
                );
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }

        fn webhook_events(&self) -> Vec<serde_json::Value> {
            self.hooks
                .webhooks
                .lock()
                .unwrap()
                .iter()
                .map(|r| serde_json::from_str(&r.body).unwrap())
                .collect()
        }
    }

    #[test]
    #[cfg(unix)]
    fn an_unreachable_host_stops_the_queue_and_the_next_start_takes_the_job_back() {
        for step in ["stat", "pull", "push", "finalize"] {
            let world = RemoteWorld::new("smaller");
            set_setting(
                &world.ctx.db,
                "post_convert_webhook_url",
                "http://receiver.invalid/hook",
            );
            set_setting(
                &world.ctx.db,
                "queue_drained_webhook_url",
                "http://receiver.invalid/drained",
            );
            set_setting(&world.ctx.db, "notifications_queue_done", "true");
            let film = world.host_file("film.mkv", "the original, much larger", 0o644);
            let other = world.host_file("other.mkv", "another original, larger", 0o644);
            world.queue_remote("j1", &film, &film);
            world.queue_remote("j2", &other, &other);
            world
                .ctx
                .db
                .lock()
                .unwrap()
                .execute("UPDATE jobs SET queue_order = 1 WHERE id = 'j2'", [])
                .unwrap();
            crate::remote::testing::fail_unreachable(world.setup(), step);

            process_queue(&world.ctx);

            assert_eq!(world.row("j1").0, "error", "{step}");
            assert_eq!(
                class_of(&world.ctx.db, "j1").as_deref(),
                Some("unreachable"),
                "{step}"
            );
            let message = world.row("j1").4.unwrap();
            assert!(
                message.contains("unraid") && message.contains(step),
                "{step}: {message}"
            );
            assert_eq!(
                world.row("j2").0,
                "queued",
                "{step}: the job behind it waits"
            );
            assert_eq!(
                world.setting("queue_paused").as_deref(),
                Some("true"),
                "{step}"
            );
            assert_eq!(
                world.setting(UNREACHABLE_JOB_KEY).as_deref(),
                Some("j1"),
                "{step}"
            );
            let stop = UnreachableStop {
                host: "unraid".into(),
                step: step.into(),
            };
            assert_eq!(world.ctx.converter.unreachable_stop(), Some(stop), "{step}");
            assert_eq!(
                world.sink.payloads("queue-paused-unreachable"),
                [serde_json::json!({"host": "unraid", "step": step})],
                "{step}"
            );
            let sent = world.webhook_events();
            assert_eq!(sent.len(), 1, "{step}: one post-convert, no queue-drained");
            assert_eq!(sent[0]["event"], "post-convert", "{step}");
            assert_eq!(sent[0]["failure_class"], "unreachable", "{step}");
            assert_eq!(sent[0]["remote_host"], "unraid", "{step}");
            assert!(
                world
                    .sink
                    .notifications
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|(_, b)| !b.contains("complete")),
                "{step}: an outage is not a drain"
            );
            assert!(world.staging_is_empty(), "{step}");
            assert_eq!(
                world.root.join(".film.convertbar-tmp.mkv").exists(),
                step == "finalize",
                "{step}: only a push that landed leaves its temp, for the next push to overwrite"
            );

            crate::remote::testing::reachable_again(world.setup());
            // Slow the re-run's first stat once, to look at the row while it runs again: its
            // `completed_at` is gone, so the queue-drained batch cannot count it as finished.
            crate::remote::testing::hook_before(world.setup(), "stat", "sleep 1\nrm -f \"$0\"");
            let stats = |w: &RemoteWorld| {
                crate::remote::testing::shim_log(w.setup())
                    .iter()
                    .filter(|s| *s == "stat")
                    .count()
            };
            let before = stats(&world);
            crate::control::start_queue(&world.ctx).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while stats(&world) == before {
                assert!(std::time::Instant::now() < deadline, "{step}: never re-ran");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let completed_at: Option<String> = world
                .ctx
                .db
                .lock()
                .unwrap()
                .query_row("SELECT completed_at FROM jobs WHERE id = 'j1'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(completed_at, None, "{step}");
            world.start_and_wait();

            let (status, _, _, _, error) = world.row("j1");
            assert_eq!((status.as_str(), error), ("done", None), "{step}");
            assert_eq!(
                world.setting(REQUEUED_AFTER_OUTAGE_KEY),
                None,
                "{step}: the re-queue marker ends with the job's turn"
            );
            assert_eq!(class_of(&world.ctx.db, "j1"), None, "{step}");
            assert_eq!(world.row("j2").0, "done", "{step}");
            assert_eq!(std::fs::read_to_string(&film).unwrap(), "smaller", "{step}");
            assert!(
                !world.root.join(".film.convertbar-tmp.mkv").exists(),
                "{step}"
            );
            assert_eq!(world.setting(UNREACHABLE_JOB_KEY), None, "{step}");
            assert_eq!(
                world.setting("queue_paused").as_deref(),
                Some("false"),
                "{step}"
            );
            assert_eq!(world.ctx.converter.unreachable_stop(), None, "{step}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn the_remembered_job_is_taken_back_only_while_nothing_else_holds_its_path() {
        let world = RemoteWorld::new("smaller");
        let film = world.host_file("film.mkv", "the original, much larger", 0o644);
        world.queue_remote("j1", &film, &film);
        crate::remote::testing::fail_unreachable(world.setup(), "stat");
        process_queue(&world.ctx);
        assert_eq!(world.setting(UNREACHABLE_JOB_KEY).as_deref(), Some("j1"));

        // The same file queued again by hand meanwhile: that row is the one that runs.
        crate::remote::testing::reachable_again(world.setup());
        world.queue_remote("j2", &film, &film);
        world.start_and_wait();
        assert_eq!(world.row("j1").0, "error");
        assert_eq!(world.row("j2").0, "done");
        assert_eq!(
            world.setting(UNREACHABLE_JOB_KEY),
            None,
            "forgotten either way"
        );

        // Clearing the queue forgets the stop: the next start takes nothing back.
        let world = RemoteWorld::new("smaller");
        let film = world.host_file("film.mkv", "the original, much larger", 0o644);
        world.queue_remote("j1", &film, &film);
        crate::remote::testing::fail_unreachable(world.setup(), "stat");
        process_queue(&world.ctx);
        crate::queue_ops::clear_queue(&world.ctx).unwrap();
        assert_eq!(world.setting(UNREACHABLE_JOB_KEY), None);
        assert_eq!(world.ctx.converter.unreachable_stop(), None);
        crate::remote::testing::reachable_again(world.setup());
        world.start_and_wait();
        assert_eq!(world.row("j1").0, "error", "its error row stays in history");
    }

    #[test]
    #[cfg(unix)]
    fn a_new_name_job_whose_finalize_landed_before_the_drop_is_booked_done() {
        // The connection dropped after finalize published talk.mkv and deleted talk.wmv. Only
        // that job, re-queued after its outage, is booked done from what is on the host; any
        // other job whose source vanished is today's quiet "no longer exists".
        // With no recorded original size, nothing is claimed as saved rather than a negative.
        for (case, after_outage, original, saved) in [
            ("the edge", true, Some(100), 91),
            ("the edge, no original size", true, None, 0),
            ("not after an outage", false, Some(100), 0),
        ] {
            let done = after_outage;
            let world = RemoteWorld::new("unused");
            set_setting(
                &world.ctx.db,
                "post_convert_webhook_url",
                "http://receiver.invalid/hook",
            );
            let source = world.root.join("talk.wmv").to_string_lossy().into_owned();
            let output = world.host_file("talk.mkv", "published", 0o644);
            queue_job(&world.ctx.db, "j1", &source, &output, 100);
            world
                .ctx
                .db
                .lock()
                .unwrap()
                .execute(
                    "UPDATE jobs SET remote_host = 'unraid', status = 'error',
                            failure_class = 'unreachable', error_message = 'x',
                            original_size = ?1",
                    params![original],
                )
                .unwrap();
            if after_outage {
                write_setting(
                    &world.ctx.db.lock().unwrap(),
                    UNREACHABLE_JOB_KEY,
                    Some("j1"),
                );
            } else {
                world
                    .ctx
                    .db
                    .lock()
                    .unwrap()
                    .execute("UPDATE jobs SET status = 'queued'", [])
                    .unwrap();
            }

            world.start_and_wait();

            let (status, converted, _, _, error) = world.row("j1");
            if done {
                assert_eq!((status.as_str(), converted), ("done", Some(9)), "{case}");
                let booked_saved: i64 = world
                    .ctx
                    .db
                    .lock()
                    .unwrap()
                    .query_row("SELECT space_saved FROM jobs WHERE id = 'j1'", [], |r| {
                        r.get(0)
                    })
                    .unwrap();
                assert_eq!(booked_saved, saved, "{case}");
                assert_eq!(world.webhook_events()[0]["status"], "done", "{case}");
            } else {
                assert_eq!(
                    (status.as_str(), error.as_deref()),
                    ("error", Some("Source file no longer exists")),
                    "{case}"
                );
            }
            assert!(!world.hb_inputs.exists(), "{case}: nothing encoded");
        }
    }

    #[test]
    fn finalize_begins_only_for_a_job_still_running() {
        // The gap between the push and finalize holds only the local checksum, so no queue-level
        // test can land a Cancel in it; this pins the decision taken there. A row Cancel booked
        // in that gap must not be finalized, or the host's file is replaced under a job the
        // user was told was cancelled.
        let (ctx, _sink, _disposer) =
            test_ctx_with_locator(test_conn(), Arc::new(crate::handbrake::AbsentLocator));
        // Switched during the push: finalize decides by the mode as it is now, not at pickup.
        write_setting(&ctx.db.lock().unwrap(), "cleanup_mode", Some("keep"));
        for (status, begins) in [("encoding", true), ("paused", true), ("error", false)] {
            queue_job(&ctx.db, "j1", "/share/a.mkv", "/share/a.mkv", 1);
            ctx.db
                .lock()
                .unwrap()
                .execute("UPDATE jobs SET status = ?1", params![status])
                .unwrap();

            assert_eq!(
                begin_finalize(&ctx, "j1", "unraid"),
                begins.then(|| "keep".to_string()),
                "{status}"
            );
            assert_eq!(
                ctx.converter.finalizing_on.lock().unwrap().take(),
                begins.then(|| "unraid".to_string()),
                "{status}"
            );
            ctx.db
                .lock()
                .unwrap()
                .execute("DELETE FROM jobs", [])
                .unwrap();
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_cancel_between_transfers_stops_the_job_where_it_is() {
        // Neither the stat nor the staged copy's media probe has a child to kill: the Cancel
        // only books the row, and the queue thread must notice before it does more. The probe
        // is cancelled both when it finds the file at the target and when it does not. The
        // cancelled stat may also come back failed or unreachable: the Cancel's booking stands,
        // or an outage booking over it would have the next Start take the cancelled job back.
        for (step, codec) in [
            ("stat", ""),
            ("stat", "then fails"),
            ("stat", "then unreachable"),
            ("probe", "hevc"),
            ("probe", "h264"),
        ] {
            let step_case = format!("{step} {codec}");
            let step_case = step_case.trim();
            let world = RemoteWorld::new("smaller");
            set_setting(
                &world.ctx.db,
                "post_convert_webhook_url",
                "http://receiver.invalid/hook",
            );
            let film = world.host_file("film.mkv", "the original, much larger", 0o644);
            world.queue_remote("j1", &film, &film);
            let base = world.root.parent().unwrap().to_path_buf();
            if step == "stat" {
                let ending = match codec {
                    "then fails" => "\nexit 1",
                    "then unreachable" => "\nexit 255",
                    _ => "",
                };
                crate::remote::testing::hook_before(
                    world.setup(),
                    "stat",
                    &format!("sleep 1{ending}"),
                );
            } else {
                // At the target (hevc) or not (h264), and slow to say so.
                std::fs::write(
                    base.join("scan.out"),
                    format!(
                        "JSON Title Set: {{\"TitleList\": [{{\"Geometry\": {{\"Height\": 720}}, \
                         \"VideoCodec\": \"{codec}\"}}]}}\n"
                    ),
                )
                .unwrap();
                std::fs::write(base.join("scan.out.slow"), "").unwrap();
                let preset: String =
                    read_setting_opt(&world.ctx.db.lock().unwrap(), "preset").unwrap();
                world.ctx.preset_cache.lock().unwrap().insert(
                    preset,
                    crate::handbrake::PresetMetadata {
                        codec: "h265".into(),
                        resolution: "1080p".into(),
                        quality: "22".into(),
                        preset: "data".into(),
                        device: String::new(),
                        container: "mkv".into(),
                    },
                );
                set_setting(&world.ctx.db, "skip_by_source_media", "true");
            }

            std::thread::scope(|s| {
                let queue = s.spawn(|| process_queue(&world.ctx));
                if step == "stat" {
                    world.wait_for_step("stat");
                } else {
                    // The second stat follows the pull; the slow probe starts right after it.
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
                    while !world.ran("stat", 2) {
                        assert!(std::time::Instant::now() < deadline, "the pull never ended");
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(300));
                }
                crate::control::cancel_conversion(&world.ctx).unwrap();
                queue.join().unwrap();
            });

            let (status, _, _, _, error) = world.row("j1");
            assert_eq!(
                (status.as_str(), error.as_deref()),
                ("error", Some("Cancelled by user")),
                "{step_case}"
            );
            assert!(
                world.webhook_events().is_empty(),
                "{step_case}: nothing booked after it"
            );
            assert!(!world.hb_inputs.exists(), "{step_case}: nothing encoded");
            assert!(!world.pushed(), "{step_case}");
            if step == "stat" {
                assert!(!world.ran("pull", 1), "nothing pulled for a cancelled job");
            }
            assert_eq!(
                read_setting_opt(&world.ctx.db.lock().unwrap(), UNREACHABLE_JOB_KEY),
                None::<String>,
                "{step_case}: a cancelled job is never remembered for re-queueing"
            );
            assert_eq!(world.ctx.converter.unreachable_stop(), None, "{step_case}");
            assert_eq!(
                std::fs::read_to_string(&film).unwrap(),
                "the original, much larger",
                "{step_case}"
            );
            assert!(world.staging_is_empty(), "{step_case}");
        }
    }
}
