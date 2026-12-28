use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;

use crate::config::AuthMode;

use super::{blocking_response, ServerState};

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub struct AppInfo {
    pub version: String,
    pub head: String,
    pub can_pause_process: bool,
    /// True on Linux, where the kernel confines scheduling priority to an autogroup or
    /// cgroup, so `encode_priority` largely cannot yield CPU to the rest of the host. Runtime
    /// data rather than a build-time frontend flag: the bundle is built per head, not per OS.
    pub priority_is_group_scoped: bool,
    pub auth_required: bool,
    /// Lets the file-browser modal start (and confine breadcrumb up-navigation) at a
    /// configured root instead of always guessing "/" — which 403s on any deployment that
    /// restricts `CONVERTBAR_BROWSE_ROOTS` (see `routes::fs`).
    ///
    /// Canonicalized, because `/api/fs/list` answers in canonical paths and the client compares
    /// the two: it checks which root contains the directory it is in, and slices that root off
    /// to build the breadcrumb. A root advertised as the raw config string is a prefix of
    /// nothing the client will ever be shown the moment the path involves a symlink.
    pub browse_roots: Vec<String>,
    /// `CONVERTBAR_REMOTE_ROOTS` as configured, never resolved: remote listings answer in paths
    /// as named (see `routes::fs`), so the two compare.
    pub remote_roots: Vec<convertbar_core::remote::RemoteRoot>,
    /// The largest RAM disk for remote jobs, in GB; 0 where none can be made or no remote root
    /// is configured. A larger `remote_ram_disk_gb` counts as this.
    pub remote_ram_disk_max_gb: f64,
}

pub async fn get_app_info(State(state): State<ServerState>) -> Response {
    // `blocking_response`, not a plain async fn: canonicalizing touches the filesystem once per
    // root, and this route is hit on every page load. A root on an unresponsive network mount
    // would otherwise stall an executor thread rather than just its own request.
    blocking_response(move || {
        Json(AppInfo {
            version: env!("CARGO_PKG_VERSION").to_string(),
            head: "server".to_string(),
            can_pause_process: cfg!(unix),
            priority_is_group_scoped: cfg!(target_os = "linux"),
            auth_required: !matches!(state.config.auth, AuthMode::Open),
            browse_roots: state
                .config
                .browse_roots
                .iter()
                .map(|p| {
                    // A root that does not resolve is advertised as configured rather than
                    // dropped: it can legitimately not exist yet (a NAS mount that attaches
                    // after startup — see `routes::fs`), and a picker offered no roots at all
                    // is worse than one offered a root that is not browsable yet.
                    std::fs::canonicalize(p)
                        .unwrap_or_else(|_| p.clone())
                        .to_string_lossy()
                        .into_owned()
                })
                .collect(),
            remote_roots: state.config.remote_roots.clone(),
            remote_ram_disk_max_gb: state
                .ctx
                .remote
                .get()
                .and_then(|setup| setup.ram.as_ref())
                .map_or(0.0, |ram| ram.max_gb()),
        })
        .into_response()
    })
    .await
}
