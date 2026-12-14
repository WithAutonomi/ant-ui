//! Custom updater channel selection.
//!
//! The bundled `tauri-plugin-updater` reads its endpoint from compile-time
//! `tauri.conf.json` config, which is a single stable feed. Internal testers
//! running RC builds would never get auto-updates between RCs.
//!
//! This module bypasses the plugin's static endpoint by building an
//! `UpdaterBuilder` ourselves at check time (see [`UpdaterExt::updater_builder`]
//! and [`UpdaterBuilder::endpoints`] for the API path), pointing it at one of
//! two feeds on `downloads.autonomi.com`, both in the Tauri updater format:
//!
//! - `stable.json`: the newest stable release. Used when
//!   `AppConfig.prerelease_channel == false`.
//! - `prerelease.json`: the newest release of any kind (rc / beta / stable).
//!   Used when the flag is on, with `stable.json` behind it as a fallback.
//!
//! The release pipeline writes the feeds: every release rewrites
//! `prerelease.json`, and a stable release rewrites `stable.json` too. The
//! download URLs inside a feed point at `downloads.autonomi.com` as well, so
//! an update check and the download that follows never leave that host.
//!
//! Both URLs are constants, so flipping the toggle takes effect on the next
//! check. The Settings UI still hints "restart to apply" because the automatic
//! check only runs at launch.

use crate::config::AppConfig;
use reqwest::Url;
use serde::Serialize;
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_updater::{Update, UpdaterExt};
use tokio::sync::{Notify, RwLock};

/// Newest stable release, in the Tauri updater format.
const STABLE_ENDPOINT: &str = "https://downloads.autonomi.com/autonomi-app/updater/stable.json";
/// Newest release of any kind (rc / beta / stable), in the same format.
const PRERELEASE_ENDPOINT: &str =
    "https://downloads.autonomi.com/autonomi-app/updater/prerelease.json";

pub struct UpdaterChannelState {
    /// Update fetched by [`check_for_update_custom`], awaiting install via
    /// [`install_pending_update`]. We hold it in app state because the JS-side
    /// `Update` instance from `@tauri-apps/plugin-updater` doesn't apply here
    /// (we built the `UpdaterBuilder` ourselves with custom endpoints).
    pending_update: RwLock<Option<Update>>,
    /// Set while a download is in flight. [`cancel_pending_install`] notifies
    /// waiters to break the `tokio::select!` in `install_pending_update`. Only
    /// honoured during download — once `install` starts, cancel becomes a
    /// no-op because aborting mid-install would leave the user's `.app` in a
    /// tempdir on macOS and brick their install.
    cancel_notify: RwLock<Option<Arc<Notify>>>,
}

impl UpdaterChannelState {
    pub fn new() -> Self {
        Self {
            pending_update: RwLock::new(None),
            cancel_notify: RwLock::new(None),
        }
    }
}

/// Frontend-facing summary of an available update.
#[derive(Serialize, Clone)]
pub struct UpdateMetadata {
    pub version: String,
    pub body: Option<String>,
    /// `true` when the offered version is a pre-release (see
    /// [`looks_like_prerelease`]). Lets the UpdateDialog show a "Pre-release"
    /// badge so testers can tell at a glance what they're being offered.
    pub is_prerelease: bool,
}

/// One-shot wire payload for download progress, mirrors the events the JS
/// plugin emits (`Started` / `Progress` / `Finished`) so the frontend store
/// can reuse its existing handler shape.
#[derive(Serialize, Clone)]
#[serde(tag = "event", content = "data")]
enum DownloadEvent {
    #[serde(rename_all = "camelCase")]
    Started {
        content_length: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    Progress {
        chunk_length: usize,
    },
    Finished,
}

#[derive(Serialize, Clone)]
struct RestartFailedEvent {
    version: String,
}

/// How long to wait after `app.restart()` before assuming the restart silently
/// failed. A successful restart terminates the process within ~1-2s, so 10s is
/// a comfortable buffer that won't false-positive on a slow main loop.
const RESTART_WATCHDOG_DELAY: Duration = Duration::from_secs(10);

/// Check for an available update on the channel selected in `AppConfig`.
/// Returns `None` if the running version is already current.
#[tauri::command]
pub async fn check_for_update_custom(app: AppHandle) -> Result<Option<UpdateMetadata>, String> {
    let cfg = AppConfig::load().map_err(|e| format!("Failed to load config: {e}"))?;
    let endpoints = updater_endpoints(cfg.prerelease_channel)?;
    let updater = app
        .updater_builder()
        .endpoints(endpoints)
        .map_err(|e| format!("Failed to set updater endpoint: {e}"))?
        .build()
        .map_err(|e| format!("Failed to build updater: {e}"))?;

    let update = updater
        .check()
        .await
        .map_err(|e| format!("Update check failed: {e}"))?;

    let state = app.state::<UpdaterChannelState>();
    if let Some(u) = update {
        let is_prerelease = looks_like_prerelease(&u.version);
        let meta = UpdateMetadata {
            version: u.version.clone(),
            body: u.body.clone(),
            is_prerelease,
        };
        *state.pending_update.write().await = Some(u);
        Ok(Some(meta))
    } else {
        *state.pending_update.write().await = None;
        Ok(None)
    }
}

/// Download and install the update fetched by the most recent
/// `check_for_update_custom` call. Emits `update-download-event` with
/// `Started` / `Progress` / `Finished` payloads matching the JS plugin's
/// event shape, then restarts the app so the new binary is picked up.
///
/// We deliberately split `download` from `install` (rather than calling the
/// combined `download_and_install`) so [`cancel_pending_install`] can drop
/// the in-flight download future via `tokio::select!`. Once `install` starts
/// we're past the cancel window — on macOS `install_inner` moves the running
/// `.app` to a temp backup before extracting the new bundle into place, and
/// aborting between those steps would leave the user with no app.
///
/// The plugin only triggers a process restart on Windows (its NSIS/MSI path
/// calls `process::exit(0)` directly). Linux (AppImage) and macOS write the
/// new binary to disk and return, so we call `app.restart()` ourselves.
///
/// `app.restart()` can silently fail on macOS: when invoked from a non-main
/// thread (Tauri commands run on the tokio runtime), it asks the main loop
/// to exit and sleeps forever. If the main loop doesn't honour the exit, the
/// task hangs and the frontend never hears back. The watchdog spawned just
/// before the restart catches that case and emits `update-restart-failed` so
/// the UI can prompt the user to quit and reopen manually.
#[tauri::command]
pub async fn install_pending_update(app: AppHandle) -> Result<(), String> {
    let state = app.state::<UpdaterChannelState>();
    let update = state
        .pending_update
        .write()
        .await
        .take()
        .ok_or("No pending update — call check_for_update_custom first")?;

    let cancel_notify = Arc::new(Notify::new());
    *state.cancel_notify.write().await = Some(cancel_notify.clone());

    let app_for_chunk = app.clone();
    let app_for_finish = app.clone();
    let mut emitted_started = false;
    let update_version = update.version.clone();

    let download_fut = update.download(
        move |chunk_length, content_length| {
            if !emitted_started {
                emitted_started = true;
                let _ = app_for_chunk.emit(
                    "update-download-event",
                    DownloadEvent::Started { content_length },
                );
            }
            let _ = app_for_chunk.emit(
                "update-download-event",
                DownloadEvent::Progress { chunk_length },
            );
        },
        move || {
            let _ = app_for_finish.emit("update-download-event", DownloadEvent::Finished);
        },
    );

    let download_outcome = tokio::select! {
        res = download_fut => {
            // Clear cancel handle as soon as download resolves — install is
            // past the cancel window.
            *state.cancel_notify.write().await = None;
            res.map(Some).map_err(|e| format!("Update download failed: {e}"))
        }
        _ = cancel_notify.notified() => {
            *state.cancel_notify.write().await = None;
            Ok(None)
        }
    };

    // Restore the Update on cancel or download error so the user can retry
    // from the same Update Available state without round-tripping through
    // check_for_update_custom (which would otherwise hit "No pending update"
    // because we take()'d it at the top of this function).
    let bytes = match download_outcome {
        Ok(Some(b)) => b,
        Ok(None) => {
            *state.pending_update.write().await = Some(update);
            return Err("CANCELLED".to_string());
        }
        Err(e) => {
            *state.pending_update.write().await = Some(update);
            return Err(e);
        }
    };

    update
        .install(bytes)
        .map_err(|e| format!("Update install failed: {e}"))?;

    // Watchdog: if `app.restart()` actually terminates the process, this
    // thread dies with it before the sleep ends. If we're still alive after
    // the delay, restart silently failed — surface to the UI.
    let app_for_watchdog = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(RESTART_WATCHDOG_DELAY);
        let _ = app_for_watchdog.emit(
            "update-restart-failed",
            RestartFailedEvent {
                version: update_version,
            },
        );
    });

    app.restart()
}

/// Cancel an in-flight download started by [`install_pending_update`]. No-op
/// if no download is in flight. Returns `Err` if the install has already
/// crossed into the uncancellable `install` step.
#[tauri::command]
pub async fn cancel_pending_install(app: AppHandle) -> Result<(), String> {
    let state = app.state::<UpdaterChannelState>();
    let notify = state
        .cancel_notify
        .read()
        .await
        .clone()
        .ok_or("No cancellable install in progress")?;
    notify.notify_waiters();
    Ok(())
}

/// The feeds to ask, in order, for the given channel.
///
/// The updater plugin takes the first endpoint that answers with a release
/// and moves on to the next one when an endpoint is unreachable or answers
/// with an error status. It does not compare versions across endpoints. So
/// the pre-release channel relies on `prerelease.json` naming the newest
/// release of any kind; `stable.json` sits behind it only so that a tester
/// still gets stable updates if the pre-release feed is missing.
fn updater_endpoints(prerelease_channel: bool) -> Result<Vec<Url>, String> {
    let urls: &[&str] = if prerelease_channel {
        &[PRERELEASE_ENDPOINT, STABLE_ENDPOINT]
    } else {
        &[STABLE_ENDPOINT]
    };
    urls.iter()
        .map(|u| Url::parse(u).map_err(|e| format!("Bad updater endpoint {u}: {e}")))
        .collect()
}

/// Heuristic: a version string with `-rc.` / `-beta.` / `-alpha.` is a
/// prerelease. Matches the release pipeline's pre-release detection so the
/// badge in the dialog stays accurate.
fn looks_like_prerelease(version: &str) -> bool {
    version.contains("-rc.") || version.contains("-beta.") || version.contains("-alpha.")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn as_strings(urls: Vec<Url>) -> Vec<String> {
        urls.into_iter().map(String::from).collect()
    }

    #[test]
    fn stable_channel_asks_only_the_stable_feed() {
        let urls = as_strings(updater_endpoints(false).unwrap());
        assert_eq!(urls, vec![STABLE_ENDPOINT.to_string()]);
    }

    #[test]
    fn prerelease_channel_asks_the_prerelease_feed_first() {
        let urls = as_strings(updater_endpoints(true).unwrap());
        assert_eq!(
            urls,
            vec![PRERELEASE_ENDPOINT.to_string(), STABLE_ENDPOINT.to_string()]
        );
    }

    /// The updater plugin refuses a non-HTTPS endpoint in release builds, and
    /// an installed app can only learn a new endpoint through an update served
    /// from the old one, so the host is not something to change by accident.
    #[test]
    fn every_endpoint_is_https_on_the_downloads_host() {
        for channel in [false, true] {
            for url in updater_endpoints(channel).unwrap() {
                assert_eq!(url.scheme(), "https");
                assert_eq!(url.host_str(), Some("downloads.autonomi.com"));
                assert!(url.path().starts_with("/autonomi-app/updater/"));
            }
        }
    }

    /// `tauri.conf.json` is not what the app reads at check time, but it must
    /// not drift back to a host we do not control.
    #[test]
    fn tauri_conf_endpoint_matches_the_stable_feed() {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let endpoints = conf["plugins"]["updater"]["endpoints"].as_array().unwrap();
        assert_eq!(endpoints.len(), 1);
        assert_eq!(endpoints[0].as_str(), Some(STABLE_ENDPOINT));
    }

    #[test]
    fn prerelease_versions_are_recognised() {
        assert!(looks_like_prerelease("0.9.10-rc.1"));
        assert!(looks_like_prerelease("1.0.0-beta.2"));
        assert!(!looks_like_prerelease("0.9.10"));
    }
}
