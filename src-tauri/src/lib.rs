mod appflowy;
mod appflowy_blocks;
mod appflowy_client;
mod appflowy_credentials;
#[cfg(test)]
mod appflowy_fake_server;
mod appflowy_store;
mod atomik_kb;
mod atomik_kb_client;
mod atomik_kb_credentials;
#[cfg(test)]
mod atomik_kb_fake_server;
mod atomik_kb_markdown;
mod atomik_kb_store;
mod audio_compress;
mod audio_compress_store;
mod audio_devices;
mod audio_file;
mod browser_bridge;
mod browser_bridge_ipc;
mod browser_registration;
mod capture_meter;
mod detection;
mod diarization;
mod diarization_engine;
#[cfg(test)]
mod diarization_real_tests;
mod diarization_store;
mod diarization_types;
mod echo_cancel;
mod echo_dedup;
mod embedding_worker;
#[cfg(test)]
mod flac_transcription_parity_tests;
mod hotkey;
mod library_move;
#[cfg(target_os = "linux")]
mod linux_pulse;
#[cfg(test)]
mod meeting_management_tests;
mod meeting_signals;
mod meeting_title;
mod ollama_client;
mod recording;
mod recording_delete;
mod recording_paths;
mod recording_store;
mod recording_wav;
mod residual_echo_gate;
#[cfg(test)]
mod residual_echo_gate_real_tests;
mod search;
mod search_store;
#[cfg(test)]
mod search_tests;
mod speaker_alignment;
mod speaker_names;
#[cfg(test)]
mod speakers_end_to_end_tests;
mod store;
mod summary;
mod summary_engine;
#[cfg(test)]
mod summary_real_ollama_tests;
mod summary_store;
mod summary_types;
mod system_output;
mod transcription;
mod transcription_engine;
mod transcription_store;
mod transcription_types;
mod voice_profiles;
#[cfg(test)]
mod voice_profiles_real_tests;

use appflowy::{AppFlowyService, AppFlowySettings, AppFlowyState};
use appflowy_client::Workspace as AppFlowyWorkspace;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
use appflowy_credentials::OsCredentialStore;
use appflowy_credentials::SharedCredentialStore;
use appflowy_store::AppFlowyStore;
use atomik_kb::{AtomikKbService, AtomikKbSettings, AtomikKbState};
use atomik_kb_store::AtomikKbStore;
use audio_compress::{CompressionService, CompressionSettings};
use audio_compress_store::CompressionStore;
use audio_devices::{
    AudioDeviceDirection, AudioDeviceInventory, AudioInventorySnapshot, CpalAudioDeviceInventory,
};
use detection::{
    DetectionService, DetectionSettings, MeetingDetector, RecordingBoundary, SignalSnapshot,
};
use diarization::DiarizationService;
use diarization_store::DiarizationStore;
use hotkey::HotkeyStatus;
use meeting_signals::{MeetingDetector as NativeDetectorTrait, NativeMeetingDetector};
use recording::{RecordingService, RecordingState};
use recording_paths::{library_directory, resolved_recording_directory};
use recording_store::RecordingStore;
use search::{SearchResults, SearchService};
use serde::Serialize;
use std::{
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use store::{AudioSourceDirection, AudioSourceSelection, Settings, SettingsStorage};
use summary::{SummaryService, SummarySettings};
use summary_engine::SummaryEngine;
use summary_store::SummaryStore;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder};
use tauri::{Emitter, Manager, State};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_global_shortcut::GlobalShortcutExt;
use tauri_plugin_single_instance::init as single_instance;
use transcription::{try_processing_guard, TranscriptionService, TranscriptionSettings};
use transcription_store::TranscriptionStore;

pub fn run_diarization_worker(
    request: &std::path::Path,
    result: &std::path::Path,
) -> Result<(), String> {
    diarization_engine::run_worker(request, result)
}

/// See `main.rs`: invoked as `meeting-recorder --embedding-worker <model>`.
pub fn run_embedding_worker(model: &std::path::Path) -> i32 {
    embedding_worker::run_worker(model)
}

/// See `main.rs`: invoked as `meeting-recorder --native-messaging-host`.
pub fn run_native_messaging_host() -> i32 {
    browser_bridge::run_native_messaging_host()
}

#[derive(Default, Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Lifecycle {
    #[default]
    Idle,
    Detecting,
    Recording,
    Processing,
    Failed,
}
#[derive(Default)]
struct TrayStatus(Mutex<TrayAvailability>);
/// 0 permits a new shutdown attempt, 1 is finalizing recordings, and 2 lets
/// Tauri's final ExitRequested event through.
#[derive(Clone)]
struct ExitGate(Arc<AtomicU8>);
const EXIT_NORMAL: u8 = 0;
const EXIT_SHUTTING_DOWN: u8 = 1;
const EXIT_ALLOWED: u8 = 2;
#[derive(Clone)]
struct TrayControls {
    tray: tauri::tray::TrayIcon,
    start: MenuItem<tauri::Wry>,
    stop: MenuItem<tauri::Wry>,
}
#[derive(Clone)]
struct AudioScanGate(Arc<Mutex<()>>);
#[derive(Default)]
struct ModelImportGate(Mutex<()>);
impl Default for AudioScanGate {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(())))
    }
}
#[derive(Default, Clone)]
struct TrayAvailability {
    available: bool,
    error: Option<String>,
}
#[derive(Serialize)]
struct AppState {
    status: Lifecycle,
    recording_supported: bool,
    detection_supported: bool,
    appflowy_connected: bool,
    recordings_folder: String,
    tray_available: bool,
    tray_error: Option<String>,
}
#[derive(Serialize)]
struct ImportOutcome {
    #[serde(flatten)]
    info: transcription_types::ModelInfo,
    /// Set when the saved Whisper model setting was auto-switched to the size just
    /// imported, because the previously selected size was not available.
    switched_to: Option<String>,
}
fn whisper_model_key(model: &store::WhisperModel) -> &'static str {
    match model {
        store::WhisperModel::Tiny => "tiny",
        store::WhisperModel::Base => "base",
        store::WhisperModel::Small => "small",
        store::WhisperModel::Medium => "medium",
        store::WhisperModel::Large => "large",
        store::WhisperModel::Turbo => "turbo",
    }
}
fn whisper_model_from_key(key: &str) -> Option<store::WhisperModel> {
    Some(match key {
        "tiny" => store::WhisperModel::Tiny,
        "base" => store::WhisperModel::Base,
        "small" => store::WhisperModel::Small,
        "medium" => store::WhisperModel::Medium,
        "large" => store::WhisperModel::Large,
        "turbo" => store::WhisperModel::Turbo,
        _ => return None,
    })
}
/// A user who imports a model just wants it to work: if their currently selected
/// size isn't imported, switch the saved setting to the size just imported. Never
/// overrides a selection that is already satisfied.
fn switch_to_imported_model_if_unavailable(
    settings: &Mutex<SettingsStorage>,
    transcription: &TranscriptionService,
    imported_key: &str,
) -> Result<Option<String>, String> {
    let Some(new_model) = whisper_model_from_key(imported_key) else {
        return Ok(None);
    };
    let mut storage = settings.lock().map_err(app_error)?;
    let mut current = storage.load().map_err(app_error)?;
    if transcription.has_model(whisper_model_key(&current.whisper_model))? {
        return Ok(None);
    }
    current.whisper_model = new_model;
    storage.save(current).map_err(app_error)?;
    Ok(Some(imported_key.to_string()))
}

fn app_error(error: impl std::fmt::Display) -> String {
    error.to_string()
}
/// Where SQLite databases and imported models live. Never affected by the
/// user's configured recordings folder -- see `docs/recording.md`'s storage
/// section for why these stay in the app data directory.
fn recordings_dir(app: &tauri::AppHandle) -> Result<std::path::PathBuf, String> {
    let path = app
        .path()
        .app_data_dir()
        .map_err(app_error)?
        .join("recordings");
    Ok(path)
}
fn app_settings(app: &tauri::AppHandle) -> Result<Settings, String> {
    app.state::<Mutex<SettingsStorage>>()
        .lock()
        .map_err(app_error)?
        .load()
        .map_err(app_error)
}
/// Writes and immediately removes a small probe file, the only reliable way
/// to confirm a directory is actually writable by this process (permissions
/// can look fine and still refuse writes, e.g. a read-only network share).
fn probe_writable(dir: &std::path::Path) -> Result<(), String> {
    let probe = dir.join(format!(
        ".meeting-recorder-write-check-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::write(&probe, b"ok").map_err(|e| format!("not writable: {e}"))?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}
/// Where a brand-new recording's meeting folder should be created right now:
/// the user's configured recordings folder if one is set, otherwise the
/// default location. Deliberately fails loudly (rather than silently
/// falling back to the default) when a configured folder is set but
/// currently unreachable -- e.g. its drive is unplugged -- so a recording
/// never starts somewhere the user did not intend.
fn current_library_root(app: &tauri::AppHandle) -> Result<std::path::PathBuf, String> {
    match app_settings(app)?.recordings_folder {
        None => recordings_dir(app),
        Some(folder) => {
            let path = std::path::PathBuf::from(&folder);
            if !path.is_dir() {
                return Err(format!(
                    "The configured recordings folder is unavailable: {folder}. Check that the drive or network share is connected, or reset to the default location in Settings."
                ));
            }
            probe_writable(&path).map_err(|e| {
                format!("The configured recordings folder is not writable ({e}): {folder}")
            })?;
            Ok(path)
        }
    }
}
/// Extra known library roots for resolving recordings that already exist on
/// disk: the currently configured folder (even if it happens to be
/// unreachable right now -- resolution will simply fail clearly for
/// recordings under it, rather than treating the value as unknown/untrusted)
/// plus every folder it has previously replaced. The default location
/// (`recordings_dir`) is always implicitly included by
/// `recording_paths::resolved_recording_directory` and does not need to be
/// listed here.
fn extra_library_roots(app: &tauri::AppHandle) -> Vec<std::path::PathBuf> {
    let Ok(settings) = app_settings(app) else {
        return Vec::new();
    };
    let mut roots: Vec<std::path::PathBuf> = settings
        .recordings_folder
        .into_iter()
        .map(std::path::PathBuf::from)
        .collect();
    roots.extend(
        settings
            .legacy_library_roots
            .into_iter()
            .map(std::path::PathBuf::from),
    );
    roots
}
/// The library ("meetings") folder used for display and "Open recordings
/// folder", resolved against whichever root is effective right now.
fn recordings_library(app: &tauri::AppHandle) -> Result<std::path::PathBuf, String> {
    library_directory(&current_library_root(app)?)
}
/// Deep validation for a folder the user is about to choose as the
/// recordings folder: an absolute, real (or creatable) directory, actually
/// writable, not a symlink/junction, and not somewhere that would be
/// surprising to store user data -- the application's own install
/// directory, or the root of a drive/filesystem.
fn validate_new_recordings_folder(
    _app: &tauri::AppHandle,
    raw: &str,
) -> Result<std::path::PathBuf, String> {
    validate_new_recordings_folder_path(raw)
}
/// The path-only half of `validate_new_recordings_folder`, kept separate so
/// it can be unit tested without a running Tauri app.
fn validate_new_recordings_folder_path(raw: &str) -> Result<std::path::PathBuf, String> {
    let path = std::path::Path::new(raw);
    if !path.is_absolute() {
        return Err("Choose an absolute folder path.".into());
    }
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err("The chosen folder must not be a symbolic link or junction.".into());
        }
        Ok(metadata) if !metadata.is_dir() => {
            return Err("Choose a folder, not a file.".into());
        }
        Ok(_) => {}
        Err(_) => {
            std::fs::create_dir_all(path)
                .map_err(|e| format!("Could not create the chosen folder: {e}"))?;
        }
    }
    probe_writable(path).map_err(|e| format!("The chosen folder is not writable ({e})."))?;
    let canonical =
        std::fs::canonicalize(path).map_err(|e| format!("canonicalize chosen folder: {e}"))?;
    if canonical.parent().is_none() {
        return Err("Choose a folder, not a drive or filesystem root.".into());
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(install_dir) = exe.parent().and_then(|p| std::fs::canonicalize(p).ok()) {
            if canonical.starts_with(&install_dir) {
                return Err("Choose a folder outside the application's install directory.".into());
            }
        }
    }
    Ok(canonical)
}
/// Remembers `previous` as a legacy library root (most recent first, capped
/// and de-duplicated) so recordings under it remain resolvable even if the
/// user never runs "Move existing recordings".
fn record_previous_library_root(settings: &mut Settings, previous: String) {
    settings.legacy_library_roots.retain(|r| r != &previous);
    settings.legacy_library_roots.insert(0, previous);
    settings
        .legacy_library_roots
        .truncate(store::MAX_LEGACY_LIBRARY_ROOTS);
}
/// Merges the Windows-only native heuristic with the optional browser
/// extension's signal (`browser_bridge`), which works on every platform. A
/// fresh in-call observation from the extension is treated as high
/// confidence and takes priority over the native heuristic; once it goes
/// stale or reports "ended", native detection (if any) resumes deciding.
/// Where native detection is unsupported (macOS/Linux today -- see
/// docs/detection-platforms.md) but the extension has connected at least
/// once, this reports `supported: true` on its own, extending meeting
/// detection to those platforms for the browsers the extension covers.
struct NativeDetectorAdapter(NativeMeetingDetector, browser_bridge::BrowserBridgeState);
impl MeetingDetector for NativeDetectorAdapter {
    fn sample(&mut self) -> SignalSnapshot {
        if let Some(observation) = self.1.current_in_call(std::time::Instant::now()) {
            let detail = match &observation.title {
                Some(title) => format!(
                    "The browser extension reports an active {} call: \"{title}\".",
                    observation
                        .platform
                        .provider_key()
                        .trim_start_matches("browser_")
                ),
                None => format!(
                    "The browser extension reports an active {} call.",
                    observation
                        .platform
                        .provider_key()
                        .trim_start_matches("browser_")
                ),
            };
            return SignalSnapshot {
                supported: true,
                meeting: Some(observation.platform.provider_key().to_string()),
                detail,
                error: None,
                sustaining: Vec::new(),
            };
        }
        let s = NativeDetectorTrait::sample(&mut self.0);
        if s.supported {
            return SignalSnapshot {
                supported: s.supported,
                meeting: s.meeting,
                detail: s.detail,
                error: s.error,
                sustaining: s.sustaining,
            };
        }
        if self.1.has_ever_connected() {
            return SignalSnapshot {
                supported: true,
                meeting: None,
                detail: "No supported meeting hint from the browser extension.".into(),
                error: None,
                sustaining: Vec::new(),
            };
        }
        SignalSnapshot {
            supported: s.supported,
            meeting: s.meeting,
            detail: s.detail,
            error: s.error,
            sustaining: s.sustaining,
        }
    }
}
fn detection_settings(app: &tauri::AppHandle) -> Result<DetectionSettings, String> {
    let settings = app
        .state::<Mutex<SettingsStorage>>()
        .lock()
        .map_err(app_error)?
        .load()
        .map_err(app_error)?;
    Ok(DetectionSettings::new(
        settings.auto_record,
        settings.start_debounce_seconds,
        settings.end_grace_seconds,
    ))
}
/// (Re-)registers the global recording-toggle shortcut against the OS from
/// the current settings, replacing whatever was previously registered.
/// Never fails the caller: a bad accelerator or a registration conflict
/// (another application already owns it) is recorded in `HotkeyStatus`
/// (see `get_hotkey_status`) instead, so the rest of a settings save is
/// unaffected. Called once at startup and again every time settings are
/// saved, so enabling/disabling or changing the shortcut takes effect
/// without a restart.
fn apply_hotkey_settings(app: &tauri::AppHandle, settings: &Settings) {
    let manager = app.global_shortcut();
    let _ = manager.unregister_all();
    let mut status = HotkeyStatus {
        enabled: settings.hotkey_enabled,
        hotkey: settings.hotkey.clone(),
        registered: false,
        error: None,
    };
    if settings.hotkey_enabled {
        match hotkey::validate_accelerator(&settings.hotkey) {
            Ok(canonical) => match manager.register(canonical.as_str()) {
                Ok(()) => status.registered = true,
                Err(error) => {
                    status.error = Some(format!(
                        "Could not register {canonical}: {error}. Another application may already be using this shortcut."
                    ));
                }
            },
            Err(error) => status.error = Some(error),
        }
    }
    if let Ok(mut current) = app.state::<Mutex<HotkeyStatus>>().lock() {
        *current = status;
    }
}
#[tauri::command]
fn get_hotkey_status(status: State<'_, Mutex<HotkeyStatus>>) -> Result<HotkeyStatus, String> {
    status.lock().map_err(app_error).map(|s| s.clone())
}
struct AppRecordingBoundary(tauri::AppHandle);
impl AppRecordingBoundary {
    /// Windows can re-register a device under a new endpoint ID (another USB
    /// port, a driver reinstall), leaving the saved ID dangling. Rebind such
    /// sources to the live device of the same name and persist the new IDs so
    /// Settings shows them too. Best effort: on any failure the saved sources
    /// are used unchanged and capture reports the missing device as before.
    fn rebind_missing_sources(
        &self,
        sources: Vec<AudioSourceSelection>,
    ) -> Vec<AudioSourceSelection> {
        let inventory = {
            let gate = self.0.state::<AudioScanGate>();
            let _guard = gate
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            CpalAudioDeviceInventory.snapshot()
        };
        let Some(rebound) = rebind_by_name(&inventory, &sources) else {
            return sources;
        };
        if let Ok(mut storage) = self.0.state::<Mutex<SettingsStorage>>().lock() {
            if let Ok(current) = storage.load() {
                // Only persist over the exact selection we rebound, never a newer save.
                if current.audio_sources == sources {
                    let _ = storage.save(Settings {
                        audio_sources: rebound.clone(),
                        ..current
                    });
                }
            }
        }
        rebound
    }
}
impl RecordingBoundary for AppRecordingBoundary {
    fn active_id(&self) -> Option<String> {
        self.0
            .state::<RecordingService>()
            .state()
            .active
            .map(|recording| recording.recording_id)
    }
    fn start(&self) -> Result<String, String> {
        let sources = self
            .0
            .state::<Mutex<SettingsStorage>>()
            .lock()
            .map_err(app_error)?
            .load()
            .map_err(app_error)?
            .audio_sources;
        let sources = self.rebind_missing_sources(sources);
        self.0.state::<RecordingService>().start(sources)?;
        self.active_id().ok_or_else(|| {
            "Recording stopped before startup could be confirmed; check recent recordings.".into()
        })
    }
    fn stop(&self, expected_id: &str) -> Result<(), String> {
        match self.active_id() {
            Some(active) if active == expected_id => self.0.state::<RecordingService>().stop(),
            Some(_) => Err("The recording changed; refusing to stop another session.".into()),
            None => Ok(()),
        }
    }
}

#[tauri::command]
fn get_settings(store: State<'_, Mutex<SettingsStorage>>) -> Result<Settings, String> {
    store.lock().map_err(app_error)?.load().map_err(app_error)
}
#[tauri::command]
fn save_settings(
    settings: Settings,
    app: tauri::AppHandle,
    store: State<'_, Mutex<SettingsStorage>>,
    summary: State<'_, SummaryService>,
) -> Result<Settings, String> {
    // General preferences must not be an escape hatch around validated source
    // selection or the recordings folder. Keep those fields until their own
    // dedicated commands run.
    let mut storage = store.lock().map_err(app_error)?;
    let existing = storage.load().map_err(app_error)?;
    let saved = storage
        .save(
            Settings {
                audio_sources: existing.audio_sources,
                recordings_folder: existing.recordings_folder,
                legacy_library_roots: existing.legacy_library_roots,
                ..settings
            }
            .normalize(),
        )
        .map_err(app_error)?;
    // A user who just enabled summaries, or fixed the URL/model, expects a
    // waiting job to resume immediately rather than sit out its backoff.
    let _ = summary.wake_waiting();
    // Re-register (or unregister) the global hotkey immediately, without a
    // restart. A registration failure is surfaced via `get_hotkey_status`
    // rather than failing this save -- every other preference above is
    // already durably saved by this point.
    apply_hotkey_settings(&app, &saved);
    Ok(saved)
}
#[tauri::command]
async fn get_audio_devices(
    gate: State<'_, AudioScanGate>,
) -> Result<AudioInventorySnapshot, String> {
    let gate = gate.0.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = gate.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        CpalAudioDeviceInventory.snapshot()
    })
    .await
    .map_err(app_error)
}
#[tauri::command]
async fn save_audio_selection(
    source_ids: Vec<String>,
    store: State<'_, Mutex<SettingsStorage>>,
    gate: State<'_, AudioScanGate>,
) -> Result<Settings, String> {
    let gate = gate.0.clone();
    let inventory = tauri::async_runtime::spawn_blocking(move || {
        let _guard = gate.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        CpalAudioDeviceInventory.snapshot()
    })
    .await
    .map_err(app_error)?;
    let mut storage = store.lock().map_err(app_error)?;
    let current = storage.load().map_err(app_error)?;
    let sources = normalize_selection(&inventory, &current.audio_sources, source_ids)?;
    storage
        .save(Settings {
            audio_sources: sources,
            ..current
        })
        .map_err(app_error)
}
fn normalize_selection(
    inventory: &AudioInventorySnapshot,
    previous: &[AudioSourceSelection],
    source_ids: Vec<String>,
) -> Result<Vec<AudioSourceSelection>, String> {
    let mut seen = std::collections::HashSet::new();
    let mut sources = Vec::with_capacity(source_ids.len());
    for id in source_ids {
        if !seen.insert(id.clone()) {
            return Err("Each audio source can only be selected once.".into());
        }
        if let Some(device) = inventory
            .devices
            .iter()
            .find(|device| device.id.as_deref() == Some(id.as_str()) && device.selectable)
        {
            sources.push(AudioSourceSelection {
                id,
                name: device.name.clone(),
                direction: match device.direction {
                    AudioDeviceDirection::Input => AudioSourceDirection::Input,
                    AudioDeviceDirection::Output => AudioSourceDirection::Output,
                },
            });
        } else if let Some(previous) = previous.iter().find(|source| source.id == id) {
            sources.push(previous.clone());
        } else {
            return Err("An audio source is no longer available. Refresh the device list and choose a listed source.".into());
        }
    }
    Ok(sources)
}
/// Strips Windows' instance prefix ("Speakers (2- Focusrite USB Audio)" ->
/// "Speakers (Focusrite USB Audio)"), which it adds at the start of the name
/// or of the parenthesized driver name when a device is registered again.
fn device_name_key(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut rest = name;
    let mut at_boundary = true;
    while !rest.is_empty() {
        if at_boundary {
            let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
            if digits > 0 && rest[digits..].starts_with("- ") {
                rest = &rest[digits + 2..];
            }
        }
        let Some(c) = rest.chars().next() else { break };
        out.push(c);
        at_boundary = c == '(';
        rest = &rest[c.len_utf8()..];
    }
    out
}
/// Returns the selection with each missing source replaced by the single live,
/// selectable device of the same direction and name key, or `None` when
/// nothing changed. Ambiguous matches and devices already selected are skipped.
fn rebind_by_name(
    inventory: &AudioInventorySnapshot,
    sources: &[AudioSourceSelection],
) -> Option<Vec<AudioSourceSelection>> {
    let live = |id: &str| {
        inventory
            .devices
            .iter()
            .any(|device| device.id.as_deref() == Some(id))
    };
    let mut rebound = sources.to_vec();
    let mut changed = false;
    for index in 0..rebound.len() {
        if live(&rebound[index].id) {
            continue;
        }
        let key = device_name_key(&rebound[index].name);
        let direction = match rebound[index].direction {
            AudioSourceDirection::Input => AudioDeviceDirection::Input,
            AudioSourceDirection::Output => AudioDeviceDirection::Output,
        };
        let mut candidates = inventory.devices.iter().filter(|device| {
            device.selectable
                && device.direction == direction
                && device_name_key(&device.name) == key
                && device
                    .id
                    .as_deref()
                    .is_some_and(|id| !rebound.iter().any(|source| source.id == id))
        });
        let (Some(device), None) = (candidates.next(), candidates.next()) else {
            continue;
        };
        rebound[index] = AudioSourceSelection {
            id: device.id.clone()?,
            name: device.name.clone(),
            direction: rebound[index].direction.clone(),
        };
        changed = true;
    }
    changed.then_some(rebound)
}
#[tauri::command]
async fn get_app_state(
    app: tauri::AppHandle,
    recording: State<'_, RecordingService>,
    tray: State<'_, TrayStatus>,
) -> Result<AppState, String> {
    let tray = tray.0.lock().map_err(app_error)?.clone();
    let detector = app.state::<DetectionService>().inner().clone();
    let detection = tauri::async_runtime::spawn_blocking(move || detector.state())
        .await
        .map_err(app_error)?;
    Ok(AppState {
        status: match recording.state().status.as_str() {
            "recording" => Lifecycle::Recording,
            "processing" => Lifecycle::Processing,
            "failed" => Lifecycle::Failed,
            _ if detection.enabled && detection.supported => Lifecycle::Detecting,
            _ => Lifecycle::Idle,
        },
        recording_supported: true,
        detection_supported: detection.supported,
        appflowy_connected: false,
        recordings_folder: recordings_library(&app)?.display().to_string(),
        tray_available: tray.available,
        tray_error: tray.error,
    })
}
#[tauri::command]
async fn get_detection_state(
    detection: State<'_, DetectionService>,
) -> Result<detection::DetectionState, String> {
    let service = detection.inner().clone();
    tauri::async_runtime::spawn_blocking(move || service.state())
        .await
        .map_err(app_error)
}
#[tauri::command]
async fn confirm_detected_recording(
    approval_id: String,
    detection: State<'_, DetectionService>,
) -> Result<(), String> {
    let service = detection.inner().clone();
    tauri::async_runtime::spawn_blocking(move || service.approve_pending(&approval_id))
        .await
        .map_err(app_error)?
}
#[tauri::command]
async fn dismiss_detected_recording(
    approval_id: String,
    detection: State<'_, DetectionService>,
) -> Result<(), String> {
    let service = detection.inner().clone();
    tauri::async_runtime::spawn_blocking(move || service.dismiss_pending(&approval_id))
        .await
        .map_err(app_error)?
}
#[tauri::command]
async fn get_recording_state(
    recording: State<'_, RecordingService>,
) -> Result<RecordingState, String> {
    Ok(recording.state())
}
#[tauri::command]
async fn get_transcription_state(
    app: tauri::AppHandle,
) -> Result<transcription::TranscriptionState, String> {
    tauri::async_runtime::spawn_blocking(move || app.state::<TranscriptionService>().state())
        .await
        .map_err(app_error)
}
#[tauri::command]
async fn import_whisper_model(app: tauri::AppHandle) -> Result<Option<ImportOutcome>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let gate = app.state::<ModelImportGate>();
        let _guard = gate
            .0
            .try_lock()
            .map_err(|_| "A model import is already open.".to_string())?;
        if app.state::<ExitGate>().0.load(Ordering::Acquire) != EXIT_NORMAL {
            return Err("The application is shutting down.".into());
        }
        let selected = app
            .dialog()
            .file()
            .set_title("Import a local Whisper GGML model")
            .add_filter("Whisper GGML model", &["bin"])
            .blocking_pick_file();
        let Some(selected) = selected else {
            return Ok(None);
        };
        let source = selected.into_path().map_err(app_error)?;
        let transcription = app.state::<TranscriptionService>();
        let info = transcription.import_model(source)?;
        let switched_to = switch_to_imported_model_if_unavailable(
            app.state::<Mutex<SettingsStorage>>().inner(),
            transcription.inner(),
            &info.key,
        )?;
        if switched_to.is_some() {
            transcription.repin_to_current_model()?;
        }
        Ok(Some(ImportOutcome { info, switched_to }))
    })
    .await
    .map_err(app_error)?
}
#[tauri::command]
async fn retry_transcription(recording_id: String, app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = try_processing_guard()?;
        app.state::<TranscriptionService>().retry(&recording_id)
    })
    .await
    .map_err(app_error)?
}
#[tauri::command]
async fn transcribe_recording(recording_id: String, app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = try_processing_guard()?;
        app.state::<TranscriptionService>()
            .transcribe_recording(&recording_id)
    })
    .await
    .map_err(app_error)?
}
#[tauri::command]
async fn restart_transcription(recording_id: String, app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = try_processing_guard()?;
        let root = recordings_dir(&app)?;
        let speakers = DiarizationStore::open(&root.join("diarization.sqlite3"))?;
        if speakers
            .get(&recording_id)?
            .is_some_and(|job| job.status == "diarizing")
        {
            return Err("Speaker identification is in progress; wait for it to finish before restarting transcription.".into());
        }
        let summaries = SummaryStore::open(&root.join("summary.sqlite3"))?;
        if summaries
            .get(&recording_id)?
            .is_some_and(|job| job.status == "summarizing")
        {
            return Err("Summarizing is in progress; wait for it to finish before restarting transcription.".into());
        }
        app.state::<TranscriptionService>()
            .restart_transcription(&recording_id)?;
        speakers.remove_if_idle(&recording_id)?;
        summaries.remove_if_idle(&recording_id)
    })
    .await
    .map_err(app_error)?
}
#[tauri::command]
async fn rename_recording(
    recording_id: String,
    title: String,
    app: tauri::AppHandle,
    recording: State<'_, RecordingService>,
) -> Result<recording::Recording, String> {
    let service = recording.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = try_processing_guard()?;
        if matches!(service.state().status.as_str(), "recording" | "processing") {
            return Err("Stop the active recording before renaming it.".into());
        }
        let updated = RecordingStore::open(&recordings_dir(&app)?)?.rename(&recording_id, title)?;
        service.refresh_history()?;
        app.state::<SearchService>().reindex(&recording_id);
        Ok(updated)
    })
    .await
    .map_err(app_error)?
}
#[tauri::command]
async fn delete_recording(
    recording_id: String,
    app: tauri::AppHandle,
    recording: State<'_, RecordingService>,
) -> Result<(), String> {
    let service = recording.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = try_processing_guard()?;
        if matches!(service.state().status.as_str(), "recording" | "processing") {
            return Err("Stop the active recording before deleting it.".into());
        }
        let root = recordings_dir(&app)?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        // Tombstone first: a crash after this point may leave artifacts behind, but
        // no worker will expose or process this recording again.
        RecordingStore::open(&root)?.tombstone(&recording_id, now)?;
        TranscriptionStore::open(&root.join("transcription.sqlite3"))?
            .remove_if_idle(&recording_id)?;
        DiarizationStore::open(&root.join("diarization.sqlite3"))?.remove_if_idle(&recording_id)?;
        SummaryStore::open(&root.join("summary.sqlite3"))?.remove_if_idle(&recording_id)?;
        app.state::<SearchService>().remove(&recording_id);
        service.refresh_history()
    })
    .await
    .map_err(app_error)?
}
/// Permanently removes each recording's whole meeting folder from disk
/// (moved to the OS Recycle Bin/Trash by default, or permanently deleted for
/// `mode == "permanent"`) and its rows from every local store. Distinct from
/// `delete_recording` above, which only hides a recording from the list;
/// audio stays on disk there. Never calls AppFlowy and never touches the
/// `appflowy_pages` journal -- an already-exported page stays exactly where
/// it is in AppFlowy.
#[tauri::command]
async fn delete_recordings_from_disk(
    recording_ids: Vec<String>,
    mode: String,
    app: tauri::AppHandle,
    recording: State<'_, RecordingService>,
) -> Result<recording_delete::DeleteSummary, String> {
    let service = recording.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = try_processing_guard()?;
        let mode = recording_delete::DeleteMode::parse(&mode)?;
        let root = recordings_dir(&app)?;
        let extra = extra_library_roots(&app);
        let recordings_store = RecordingStore::open(&root)?;
        let transcription = TranscriptionStore::open(&root.join("transcription.sqlite3"))?;
        let diarization = DiarizationStore::open(&root.join("diarization.sqlite3"))?;
        let summary = SummaryStore::open(&root.join("summary.sqlite3"))?;
        let compression = CompressionStore::open(&root.join("compression.sqlite3"))?;
        let appflowy = AppFlowyStore::open(&root.join("appflowy.sqlite3"))?;
        let atomik_kb = AtomikKbStore::open(&root.join("atomik_kb.sqlite3"))?;
        let speaker_names =
            speaker_names::SpeakerNameStore::open(speaker_names::store_path(&root))?;
        let active_recording_id = service.state().active.map(|r| r.recording_id);
        let stores = recording_delete::DeleteStores {
            recordings: &recordings_store,
            transcription: &transcription,
            diarization: &diarization,
            summary: &summary,
            compression: &compression,
            appflowy: &appflowy,
            atomik_kb: &atomik_kb,
            speaker_names: &speaker_names,
        };
        let summary = recording_delete::delete_recordings_from_disk(
            &recording_ids,
            mode,
            &root,
            &extra,
            &stores,
            active_recording_id.as_deref(),
            &recording_delete::OsTrash,
        );
        for result in &summary.results {
            if result.deleted {
                app.state::<SearchService>().remove(&result.recording_id);
            }
        }
        service.refresh_history()?;
        Ok(summary)
    })
    .await
    .map_err(app_error)?
}
#[tauri::command]
async fn search_transcripts(
    query: String,
    limit: Option<usize>,
    app: tauri::AppHandle,
) -> Result<SearchResults, String> {
    tauri::async_runtime::spawn_blocking(move || app.state::<SearchService>().search(&query, limit))
        .await
        .map_err(app_error)?
}
#[tauri::command]
async fn get_diarization_state(
    app: tauri::AppHandle,
) -> Result<diarization::DiarizationState, String> {
    tauri::async_runtime::spawn_blocking(move || app.state::<DiarizationService>().state())
        .await
        .map_err(app_error)
}
#[tauri::command]
async fn import_diarization_model(
    kind: String,
    app: tauri::AppHandle,
) -> Result<Option<transcription_types::ModelInfo>, String> {
    diarization::validate_kind(&kind)?;
    tauri::async_runtime::spawn_blocking(move || {
        let gate = app.state::<ModelImportGate>();
        let _guard = gate
            .0
            .try_lock()
            .map_err(|_| "A model import is already open.")?;
        if app.state::<ExitGate>().0.load(Ordering::Acquire) != EXIT_NORMAL {
            return Err("The application is shutting down.".into());
        }
        let selected = app
            .dialog()
            .file()
            .set_title(format!("Import a local {kind} ONNX model"))
            .add_filter("Speaker ONNX model", &["onnx"])
            .blocking_pick_file();
        let Some(selected) = selected else {
            return Ok(None);
        };
        app.state::<DiarizationService>()
            .import_model(&kind, selected.into_path().map_err(app_error)?)
            .map(Some)
    })
    .await
    .map_err(app_error)?
}
#[tauri::command]
async fn retry_diarization(recording_id: String, app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<DiarizationService>().retry(&recording_id)
    })
    .await
    .map_err(app_error)?
}
#[tauri::command]
async fn open_transcript(recording_id: String, app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let path = match app
            .state::<DiarizationService>()
            .preferred_transcript_path(&recording_id)?
        {
            Some(path) => path,
            None => app
                .state::<TranscriptionService>()
                .transcript_path(&recording_id)?,
        };
        open_file(&path)
    })
    .await
    .map_err(app_error)?
}
fn open_file(path: &std::path::Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    let mut command = std::process::Command::new("explorer");
    #[cfg(target_os = "macos")]
    let mut command = std::process::Command::new("open");
    #[cfg(target_os = "linux")]
    let mut command = std::process::Command::new("xdg-open");
    command.arg(path).spawn().map_err(app_error)?;
    Ok(())
}

// --- Named speakers and voice profiles -------------------------------------

#[derive(Serialize)]
struct SpeakerLabelInfo {
    label: String,
    name: Option<String>,
    auto_identified: bool,
}

/// Every speaker label this recording currently has (from the local
/// user's own track, and from completed speaker identification), each
/// overlaid with its saved display name if one was set. A recording whose
/// speaker identification has not completed yet only ever has "You"
/// (and/or "Remote" once an output track exists), matching what
/// `transcription::presentation_label` would render right now.
#[tauri::command]
async fn list_speaker_labels(
    recording_id: String,
    app: tauri::AppHandle,
) -> Result<Vec<SpeakerLabelInfo>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let root = recordings_dir(&app)?;
        let recordings = RecordingStore::open(&root)?;
        let recording = recordings
            .get_by_id(&recording_id)?
            .ok_or("Recording metadata is unavailable.")?;
        let mut labels: Vec<String> = Vec::new();
        if recording.tracks.iter().any(|t| t.direction == "input") {
            labels.push("You".into());
        }
        let has_output = recording.tracks.iter().any(|t| t.direction == "output");
        let diarization = DiarizationStore::open(&root.join("diarization.sqlite3"))?;
        let speaker_count = diarization
            .get(&recording_id)?
            .filter(|job| job.status == "completed")
            .and_then(|job| job.speaker_count)
            .unwrap_or(0);
        for n in 1..=speaker_count {
            labels.push(format!("Speaker {n}"));
        }
        if has_output {
            labels.push(transcription::DEFAULT_REMOTE_LABEL.to_string());
        }
        let names = speaker_names::SpeakerNameStore::open(speaker_names::store_path(&root))?;
        let saved = names.list(&recording_id)?;
        for saved in &saved {
            if !labels.contains(&saved.label) {
                labels.push(saved.label.clone());
            }
        }
        Ok(labels
            .into_iter()
            .map(|label| {
                let found = saved.iter().find(|n| n.label == label);
                SpeakerLabelInfo {
                    label,
                    name: found.map(|n| n.name.clone()),
                    auto_identified: found.is_some_and(|n| n.auto_identified),
                }
            })
            .collect())
    })
    .await
    .map_err(app_error)?
}

/// Sets (or renames) the display name for one speaker label in one
/// recording, then regenerates that recording's presentation Markdown and
/// search index rows to use it. When `remember` is set and `label` is a
/// remote ("Speaker N") label with a completed local speaker-identification
/// checkpoint, also computes that speaker's voice embedding centroid from
/// this meeting's audio and creates or updates a saved voice profile with
/// that name (see docs/diarization.md "Named speakers and voice profiles").
#[tauri::command]
async fn set_speaker_name(
    recording_id: String,
    label: String,
    name: String,
    remember: bool,
    app: tauri::AppHandle,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let root = recordings_dir(&app)?;
        let extra = extra_library_roots(&app);
        let names = speaker_names::SpeakerNameStore::open(speaker_names::store_path(&root))?;
        names.set(&recording_id, &label, &name, false)?;
        if remember {
            remember_voice(&root, &extra, &recording_id, &label, &name)?;
        }
        let _ = speaker_names::regenerate_presentation(&root, &extra, &recording_id);
        app.state::<SearchService>().reindex(&recording_id);
        Ok(())
    })
    .await
    .map_err(app_error)?
}

/// Builds/updates a voice profile for one remote speaker label in one
/// recording from that speaker's diarized turns. A profile is matched by
/// exact (trimmed, case-insensitive) name: naming the same person again
/// updates their existing profile with a running weighted mean rather than
/// creating a duplicate.
fn remember_voice(
    root: &std::path::Path,
    extra: &[std::path::PathBuf],
    recording_id: &str,
    label: &str,
    name: &str,
) -> Result<(), String> {
    let speaker: u32 = label
        .strip_prefix("Speaker ")
        .and_then(|n| n.parse().ok())
        .ok_or("Only a detected remote speaker's voice can be remembered.")?;
    let (recording, registry, checkpoint) = load_speaker_checkpoint(root, extra, recording_id)?;
    let (model_path, model_hash) = diarization::registered_model(root, &registry, "embedding")?
        .ok_or("Choose a local speaker embedding model in Settings first.")?;
    let extractor = embedding_worker::WorkerEmbeddingExtractor::create(
        std::path::Path::new(&model_path),
        &model_hash,
    )?;
    let model_hash = voice_profiles::EmbeddingExtractor::model_hash(&extractor);
    let turn_samples =
        voice_profiles::load_speaker_samples(&recording, root, extra, &checkpoint.output.turns)?;
    let (embedding, seconds) =
        voice_profiles::speaker_centroid(&extractor, &turn_samples, speaker)?;
    let profiles = voice_profiles::VoiceProfileStore::open(voice_profiles::store_path(root))?;
    let existing = profiles
        .list()?
        .into_iter()
        .find(|p| p.name.eq_ignore_ascii_case(name.trim()));
    let profile_id = match existing {
        Some(profile) => {
            profiles
                .update_running_mean(&profile.id, &embedding, &model_hash, seconds)?
                .id
        }
        None => profiles.create(name, &embedding, &model_hash, seconds)?.id,
    };
    // Keep a short audible sample too; a failure here must not undo the
    // profile that was just saved.
    let _ = voice_profiles::store_speaker_clip(
        &profiles,
        &profile_id,
        &turn_samples,
        speaker,
        recording.meeting_title.as_deref(),
    );
    Ok(())
}

/// Explains *why* there is no speaker checkpoint yet, from the job's real
/// state, instead of a generic message that gives no way forward.
fn speaker_pending_message(root: &std::path::Path, recording_id: &str) -> String {
    let job = diarization_store::DiarizationStore::open(&root.join("diarization.sqlite3"))
        .ok()
        .and_then(|store| store.get(recording_id).ok().flatten());
    match job.as_ref().map(|j| j.status.as_str()) {
        Some("queued") => "Speaker identification is queued and will start automatically. It waits while a meeting is being recorded or another background job (such as a summary) is running.".into(),
        Some("diarizing") => "Speaker identification is still running for this recording. Try again when it finishes.".into(),
        Some("waiting_models") => "Speaker identification is waiting for the local speaker models. Choose them in Settings.".into(),
        Some("failed") => format!(
            "Speaker identification failed: {}. Use \"Retry speaker identification\".",
            job.and_then(|j| j.error).unwrap_or_else(|| "unknown error".into())
        ),
        _ => "Speaker identification has not completed for this recording yet.".into(),
    }
}

/// Loads a recording plus its completed speaker-identification checkpoint
/// (after verifying the transcript checkpoint checksum).
fn load_speaker_checkpoint(
    root: &std::path::Path,
    extra: &[std::path::PathBuf],
    recording_id: &str,
) -> Result<
    (
        recording::Recording,
        TranscriptionStore,
        diarization::SpeakerCheckpoint,
    ),
    String,
> {
    let recordings = RecordingStore::open(root)?;
    let recording = recordings
        .get_by_id(recording_id)?
        .ok_or("Recording metadata is unavailable.")?;
    let registry = TranscriptionStore::open(&root.join("transcription.sqlite3"))?;
    let transcript_job = registry
        .get(recording_id)?
        .filter(|j| j.status == "completed")
        .ok_or("This recording has no completed transcript yet.")?;
    let json = transcription::output_path(
        &transcription::recording_directory(root, extra, recording_id)?,
        "transcript.json",
    )?;
    let bytes = transcription::read_checkpoint(&json)?;
    if Some(transcription::checksum(&bytes)) != transcript_job.checksum {
        return Err("Transcript checkpoint checksum mismatch; files preserved.".into());
    }
    let transcript: transcription_types::Transcript =
        serde_json::from_slice(&bytes).map_err(app_error)?;
    let checkpoint = diarization::read_completed_checkpoint(root, extra, &recording, &transcript)
        .ok_or_else(|| speaker_pending_message(root, recording_id))?;
    Ok((recording, registry, checkpoint))
}

/// Up to ~8 seconds of the best turn(s) for one "Speaker N" label in one
/// recording, as base64 WAV, so the UI can play "who is Speaker 2".
#[tauri::command]
async fn get_speaker_clip(
    recording_id: String,
    label: String,
    app: tauri::AppHandle,
) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let root = recordings_dir(&app)?;
        let extra = extra_library_roots(&app);
        let speaker: u32 = label
            .strip_prefix("Speaker ")
            .and_then(|n| n.parse().ok())
            .ok_or("Only a detected remote speaker has a playable clip.")?;
        let (recording, _registry, checkpoint) =
            load_speaker_checkpoint(&root, &extra, &recording_id)?;
        let turn_samples = voice_profiles::load_speaker_samples(
            &recording,
            &root,
            &extra,
            &checkpoint.output.turns,
        )
        .map_err(|e| format!("The meeting audio is no longer available ({e})."))?;
        let (clip, _) =
            voice_profiles::pick_clip(&turn_samples, speaker, voice_profiles::PREVIEW_CLIP_SECONDS)
                .ok_or("No clear speech from this speaker to play.")?;
        Ok(voice_profiles::base64_encode(
            &voice_profiles::encode_wav_16k_mono(&clip),
        ))
    })
    .await
    .map_err(app_error)?
}

/// Removes a per-recording name, reverting that label to its default
/// presentation, and regenerates the recording's presentation Markdown and
/// search index rows to match. Never deletes any voice profile.
#[tauri::command]
async fn delete_speaker_name(
    recording_id: String,
    label: String,
    app: tauri::AppHandle,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let root = recordings_dir(&app)?;
        let extra = extra_library_roots(&app);
        let names = speaker_names::SpeakerNameStore::open(speaker_names::store_path(&root))?;
        names.delete(&recording_id, &label)?;
        let _ = speaker_names::regenerate_presentation(&root, &extra, &recording_id);
        app.state::<SearchService>().reindex(&recording_id);
        Ok(())
    })
    .await
    .map_err(app_error)?
}

/// `true` if this recording has a generated summary that predates its most
/// recent speaker-name change -- drives the "Speaker names changed --
/// Regenerate summary to use them" hint. `false` (never an error) whenever
/// there is no summary yet or nothing has been named, since there is then
/// nothing to hint about. Uses `summary.json`'s own last-modified time as
/// "when the summary was generated" -- it is only ever replaced atomically
/// (a fresh temp file renamed over it) by a real summarize/regenerate run,
/// so its mtime is exactly that event, without needing a new timestamp
/// column purely for this cosmetic hint.
#[tauri::command]
async fn speaker_names_changed_since_summary(
    recording_id: String,
    app: tauri::AppHandle,
) -> Result<bool, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let root = recordings_dir(&app)?;
        let extra = extra_library_roots(&app);
        if summary::read_completed_summary(&root, &extra, &recording_id).is_none() {
            return Ok(false);
        }
        let Ok(directory) = transcription::recording_directory(&root, &extra, &recording_id) else {
            return Ok(false);
        };
        let Ok(summary_json) = transcription::output_path(&directory, "summary.json") else {
            return Ok(false);
        };
        let Ok(generated_at) = std::fs::metadata(&summary_json).and_then(|m| m.modified()) else {
            return Ok(false);
        };
        let generated_at_unix = generated_at
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        Ok(speaker_names::names_changed_since(
            &root,
            &recording_id,
            generated_at_unix,
        ))
    })
    .await
    .map_err(app_error)?
}

#[derive(Serialize)]
struct VoiceProfileInfo {
    id: String,
    name: String,
    sample_seconds: f64,
    updated_at: i64,
    sample_count: u32,
}
impl VoiceProfileInfo {
    fn new(p: voice_profiles::VoiceProfile, sample_count: u32) -> Self {
        Self {
            id: p.id,
            name: p.name,
            sample_seconds: p.sample_seconds,
            updated_at: p.updated_at,
            sample_count,
        }
    }
}
#[derive(Serialize)]
struct VoiceSampleInfo {
    id: String,
    seconds: f64,
    created_at: i64,
    source_title: Option<String>,
}
#[tauri::command]
async fn list_voice_profiles(app: tauri::AppHandle) -> Result<Vec<VoiceProfileInfo>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let root = recordings_dir(&app)?;
        let store = voice_profiles::VoiceProfileStore::open(voice_profiles::store_path(&root))?;
        let counts = store.sample_counts()?;
        Ok(store
            .list()?
            .into_iter()
            .map(|p| {
                let n = counts.get(&p.id).copied().unwrap_or(0);
                VoiceProfileInfo::new(p, n)
            })
            .collect())
    })
    .await
    .map_err(app_error)?
}
#[tauri::command]
async fn list_voice_profile_samples(
    profile_id: String,
    app: tauri::AppHandle,
) -> Result<Vec<VoiceSampleInfo>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let root = recordings_dir(&app)?;
        let store = voice_profiles::VoiceProfileStore::open(voice_profiles::store_path(&root))?;
        Ok(store
            .list_samples(&profile_id)?
            .into_iter()
            .map(|s| VoiceSampleInfo {
                id: s.id,
                seconds: s.seconds,
                created_at: s.created_at,
                source_title: s.source_title,
            })
            .collect())
    })
    .await
    .map_err(app_error)?
}
/// Base64 of one stored sample's 16 kHz mono PCM16 WAV bytes.
#[tauri::command]
async fn get_voice_sample_audio(
    sample_id: String,
    app: tauri::AppHandle,
) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let root = recordings_dir(&app)?;
        let store = voice_profiles::VoiceProfileStore::open(voice_profiles::store_path(&root))?;
        Ok(voice_profiles::base64_encode(
            &store.sample_wav(&sample_id)?,
        ))
    })
    .await
    .map_err(app_error)?
}
#[tauri::command]
async fn delete_voice_profile_sample(
    sample_id: String,
    app: tauri::AppHandle,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let root = recordings_dir(&app)?;
        voice_profiles::VoiceProfileStore::open(voice_profiles::store_path(&root))?
            .delete_sample(&sample_id)
    })
    .await
    .map_err(app_error)?
}
/// Folds `source_id` into `target_id` (keeps the target's name).
#[tauri::command]
async fn merge_voice_profiles(
    source_id: String,
    target_id: String,
    app: tauri::AppHandle,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let root = recordings_dir(&app)?;
        voice_profiles::VoiceProfileStore::open(voice_profiles::store_path(&root))?
            .merge(&source_id, &target_id)
            .map(|_| ())
    })
    .await
    .map_err(app_error)?
}
#[tauri::command]
async fn rename_voice_profile(
    id: String,
    name: String,
    app: tauri::AppHandle,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let root = recordings_dir(&app)?;
        voice_profiles::VoiceProfileStore::open(voice_profiles::store_path(&root))?
            .rename(&id, &name)
    })
    .await
    .map_err(app_error)?
}
/// Deletes only the local voice fingerprint; the meetings it was built from
/// (and any name already saved on them) are untouched.
#[tauri::command]
async fn delete_voice_profile(id: String, app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let root = recordings_dir(&app)?;
        voice_profiles::VoiceProfileStore::open(voice_profiles::store_path(&root))?.delete(&id)
    })
    .await
    .map_err(app_error)?
}
#[tauri::command]
async fn forget_all_voice_profiles(app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let root = recordings_dir(&app)?;
        voice_profiles::VoiceProfileStore::open(voice_profiles::store_path(&root))?.delete_all()
    })
    .await
    .map_err(app_error)?
}

#[derive(Serialize)]
struct ReidentifyOutcome {
    speaker: u32,
    name: String,
    score: f32,
}
/// Recognition pass: matches this recording's detected speaker clusters
/// against saved voice profiles and auto-assigns a name to any cluster that
/// scores a confident, unambiguous match (see
/// `voice_profiles::match_clusters`). Never overwrites a name the user
/// already typed for that label -- only labels with no name, or with a
/// previous *auto*-assigned name, are touched. Gated on the "Recognize
/// known voices" setting, same as the automatic pass would be.
#[tauri::command]
async fn reidentify_speakers(
    recording_id: String,
    app: tauri::AppHandle,
) -> Result<Vec<ReidentifyOutcome>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        if !app_settings(&app)?.recognize_known_voices {
            return Err("Recognizing known voices is turned off in Settings.".into());
        }
        let root = recordings_dir(&app)?;
        let extra = extra_library_roots(&app);
        let recordings = RecordingStore::open(&root)?;
        let recording = recordings
            .get_by_id(&recording_id)?
            .ok_or("Recording metadata is unavailable.")?;
        let registry = TranscriptionStore::open(&root.join("transcription.sqlite3"))?;
        let transcript_job = registry
            .get(&recording_id)?
            .filter(|j| j.status == "completed")
            .ok_or("This recording has no completed transcript yet.")?;
        let json = transcription::output_path(
            &transcription::recording_directory(&root, &extra, &recording_id)?,
            "transcript.json",
        )?;
        let bytes = transcription::read_checkpoint(&json)?;
        if Some(transcription::checksum(&bytes)) != transcript_job.checksum {
            return Err("Transcript checkpoint checksum mismatch; files preserved.".into());
        }
        let transcript: transcription_types::Transcript =
            serde_json::from_slice(&bytes).map_err(app_error)?;
        let checkpoint =
            diarization::read_completed_checkpoint(&root, &extra, &recording, &transcript)
                .ok_or_else(|| speaker_pending_message(&root, &recording_id))?;
        let (model_path, model_hash) =
            diarization::registered_model(&root, &registry, "embedding")?
                .ok_or("Choose a local speaker embedding model in Settings first.")?;
        let extractor = embedding_worker::WorkerEmbeddingExtractor::create(
            std::path::Path::new(&model_path),
            &model_hash,
        )?;
        let applied = voice_profiles::recognize_speakers(
            &root,
            &extra,
            &recording,
            &checkpoint.output.turns,
            &extractor,
        )?;
        let _ = speaker_names::regenerate_presentation(&root, &extra, &recording_id);
        app.state::<SearchService>().reindex(&recording_id);
        Ok(applied
            .into_iter()
            .map(|(speaker, name, score)| ReidentifyOutcome {
                speaker,
                name,
                score,
            })
            .collect())
    })
    .await
    .map_err(app_error)?
}

#[tauri::command]
async fn get_summary_state(app: tauri::AppHandle) -> Result<summary::SummaryState, String> {
    tauri::async_runtime::spawn_blocking(move || app.state::<SummaryService>().state())
        .await
        .map_err(app_error)
}
#[tauri::command]
async fn list_summary_models(ollama_url: String) -> Result<Vec<String>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        summary_engine::OllamaSummaryEngine::new().list_models(&ollama_url)
    })
    .await
    .map_err(app_error)?
}
#[tauri::command]
async fn test_ollama_connection(ollama_url: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        summary_engine::OllamaSummaryEngine::new().test_connection(&ollama_url)
    })
    .await
    .map_err(app_error)?
}
#[tauri::command]
async fn retry_summary(recording_id: String, app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || app.state::<SummaryService>().retry(&recording_id))
        .await
        .map_err(app_error)?
}
#[tauri::command]
async fn regenerate_summary(recording_id: String, app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<SummaryService>().regenerate(&recording_id)
    })
    .await
    .map_err(app_error)?
}
/// Manually enqueues a first summary job for a recording that has a
/// completed transcript but no summary job yet at all (distinct from
/// `retry_summary`/`regenerate_summary`, which both require an existing
/// job row). Used by the library's bulk "Queue summary" action for
/// meetings the automatic pipeline never queued.
#[tauri::command]
async fn queue_summary(recording_id: String, app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || app.state::<SummaryService>().queue(&recording_id))
        .await
        .map_err(app_error)?
}
#[tauri::command]
async fn open_summary(recording_id: String, app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let path = app.state::<SummaryService>().summary_path(&recording_id)?;
        open_file(&path)
    })
    .await
    .map_err(app_error)?
}
#[tauri::command]
async fn get_appflowy_state(app: tauri::AppHandle) -> Result<AppFlowyState, String> {
    tauri::async_runtime::spawn_blocking(move || app.state::<AppFlowyService>().state())
        .await
        .map_err(app_error)
}
#[tauri::command]
async fn appflowy_request_otp(email: String, app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || app.state::<AppFlowyService>().request_otp(&email))
        .await
        .map_err(app_error)?
}
#[tauri::command]
async fn appflowy_verify_otp(
    email: String,
    code: String,
    app: tauri::AppHandle,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<AppFlowyService>().verify_otp(&email, &code)
    })
    .await
    .map_err(app_error)?
}
#[tauri::command]
async fn appflowy_sign_out(app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || app.state::<AppFlowyService>().sign_out())
        .await
        .map_err(app_error)?
}
#[tauri::command]
async fn appflowy_list_workspaces(app: tauri::AppHandle) -> Result<Vec<AppFlowyWorkspace>, String> {
    tauri::async_runtime::spawn_blocking(move || app.state::<AppFlowyService>().list_workspaces())
        .await
        .map_err(app_error)?
}
#[tauri::command]
async fn appflowy_export_now(recording_id: String, app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<AppFlowyService>().export_now(&recording_id)
    })
    .await
    .map_err(app_error)?
}
#[tauri::command]
async fn appflowy_export_again(
    recording_id: String,
    confirm: bool,
    app: tauri::AppHandle,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<AppFlowyService>()
            .export_again(&recording_id, confirm)
    })
    .await
    .map_err(app_error)?
}
#[tauri::command]
async fn appflowy_retry(recording_id: String, app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<AppFlowyService>().retry(&recording_id)
    })
    .await
    .map_err(app_error)?
}
#[tauri::command]
async fn appflowy_list_destinations(
    app: tauri::AppHandle,
) -> Result<Vec<appflowy::Destination>, String> {
    tauri::async_runtime::spawn_blocking(move || app.state::<AppFlowyService>().list_destinations())
        .await
        .map_err(app_error)?
}
#[tauri::command]
async fn appflowy_list_pages(app: tauri::AppHandle) -> Result<Vec<appflowy::PageInfo>, String> {
    tauri::async_runtime::spawn_blocking(move || app.state::<AppFlowyService>().list_pages())
        .await
        .map_err(app_error)?
}
#[tauri::command]
async fn get_atomik_kb_state(app: tauri::AppHandle) -> Result<AtomikKbState, String> {
    tauri::async_runtime::spawn_blocking(move || app.state::<AtomikKbService>().state())
        .await
        .map_err(app_error)
}
/// The token goes straight from the settings field into the OS credential
/// store (shape-checked first); it is never put in the settings file, a log,
/// or any state sent back to the UI.
#[tauri::command]
async fn atomik_kb_save_token(token: String, app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || app.state::<AtomikKbService>().save_token(&token))
        .await
        .map_err(app_error)?
}
#[tauri::command]
async fn atomik_kb_clear_token(app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || app.state::<AtomikKbService>().clear_token())
        .await
        .map_err(app_error)?
}
#[tauri::command]
async fn atomik_kb_test_connection(
    port: Option<u16>,
    space_name: Option<String>,
    app: tauri::AppHandle,
) -> Result<atomik_kb::ConnectionTest, String> {
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<AtomikKbService>()
            .test_connection(port, space_name)
    })
    .await
    .map_err(app_error)?
}
#[tauri::command]
async fn atomik_kb_export_now(recording_id: String, app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<AtomikKbService>().export_now(&recording_id)
    })
    .await
    .map_err(app_error)?
}
#[tauri::command]
async fn atomik_kb_export_again(
    recording_id: String,
    confirm: bool,
    app: tauri::AppHandle,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<AtomikKbService>()
            .export_again(&recording_id, confirm)
    })
    .await
    .map_err(app_error)?
}
#[tauri::command]
async fn atomik_kb_retry(recording_id: String, app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<AtomikKbService>().retry(&recording_id)
    })
    .await
    .map_err(app_error)?
}
#[tauri::command]
async fn atomik_kb_list_pages(app: tauri::AppHandle) -> Result<Vec<atomik_kb::PageInfo>, String> {
    tauri::async_runtime::spawn_blocking(move || app.state::<AtomikKbService>().list_pages())
        .await
        .map_err(app_error)?
}
/// Opens a URL this backend itself constructed (an AppFlowy Web page link,
/// see `appflowy_client::web_page_url`) in the system browser -- never a URL
/// supplied by, or influenced by, arbitrary caller/page-content input.
/// Restricted to `https://` and to the AppFlowy Web public domain or the
/// user's own configured (self-hosted) AppFlowy server host, the same
/// defense-in-depth spirit as the API client's create-only allowlist: a bug
/// elsewhere in this codebase cannot smuggle an arbitrary URL out to the
/// system browser through this command.
#[tauri::command]
async fn open_appflowy_url(url: String, app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let settings = app.state::<Mutex<SettingsStorage>>().lock().map_err(app_error)?.load().map_err(app_error)?;
        let allowed = [
            Some(appflowy_client::APPFLOWY_WEB_PUBLIC_BASE.to_string()),
            appflowy_client::scheme_and_host(&settings.appflowy_base_url),
        ];
        let host = appflowy_client::scheme_and_host(&url).ok_or("Refused to open a non-https URL.")?;
        if !allowed.iter().any(|a| a.as_deref() == Some(host.as_str())) {
            return Err(format!("Refused to open {host}: not the AppFlowy Web domain or the configured AppFlowy server."));
        }
        open_url(&url)
    })
    .await
    .map_err(app_error)?
}
fn open_url(url: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    let mut command = std::process::Command::new("explorer");
    #[cfg(target_os = "macos")]
    let mut command = std::process::Command::new("open");
    #[cfg(target_os = "linux")]
    let mut command = std::process::Command::new("xdg-open");
    command.arg(url).spawn().map_err(app_error)?;
    Ok(())
}
#[tauri::command]
async fn get_compression_state(
    app: tauri::AppHandle,
) -> Result<audio_compress::CompressionState, String> {
    tauri::async_runtime::spawn_blocking(move || app.state::<CompressionService>().state())
        .await
        .map_err(app_error)
}
#[tauri::command]
async fn retry_compression(recording_id: String, app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<CompressionService>().retry(&recording_id)
    })
    .await
    .map_err(app_error)?
}
#[derive(Serialize)]
struct RecordingAudioStorage {
    recording_id: String,
    bytes: u64,
    original_bytes: u64,
    format: &'static str,
}
#[derive(Serialize)]
struct AudioStorageSummary {
    total_bytes: u64,
    total_original_bytes: u64,
    recordings: Vec<RecordingAudioStorage>,
}
/// A best-effort size/format snapshot for the UI (see the library card and
/// dashboard total). Reads only file sizes and durable track metadata --
/// never audio content -- so it is cheap enough to poll alongside the other
/// state commands.
#[tauri::command]
async fn audio_storage_summary(app: tauri::AppHandle) -> Result<AudioStorageSummary, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let root = recordings_dir(&app).map_err(app_error)?;
        let recordings = RecordingStore::open(&root)?;
        let mut recordings_summary = Vec::new();
        let mut total_bytes = 0u64;
        let mut total_original_bytes = 0u64;
        for recording in recordings.finalized_eligible()? {
            let mut bytes = 0u64;
            let mut original_bytes = 0u64;
            let mut any_flac = false;
            let mut any_wav = false;
            for track in &recording.tracks {
                original_bytes = original_bytes.saturating_add(
                    track
                        .frames_written
                        .saturating_mul(u64::from(track.channels))
                        .saturating_mul(2),
                );
                if let Ok(metadata) = std::fs::metadata(&track.file_path) {
                    bytes = bytes.saturating_add(metadata.len());
                }
                if audio_file::is_flac_path(std::path::Path::new(&track.file_path)) {
                    any_flac = true;
                } else {
                    any_wav = true;
                }
            }
            total_bytes = total_bytes.saturating_add(bytes);
            total_original_bytes = total_original_bytes.saturating_add(original_bytes);
            recordings_summary.push(RecordingAudioStorage {
                recording_id: recording.recording_id,
                bytes,
                original_bytes,
                format: match (any_flac, any_wav) {
                    (true, false) => "flac",
                    (false, true) => "wav",
                    (true, true) => "mixed",
                    (false, false) => "none",
                },
            });
        }
        Ok(AudioStorageSummary {
            total_bytes,
            total_original_bytes,
            recordings: recordings_summary,
        })
    })
    .await
    .map_err(app_error)?
}
#[tauri::command]
async fn start_recording(
    app: tauri::AppHandle,
    recording: State<'_, RecordingService>,
    detection: State<'_, DetectionService>,
) -> Result<RecordingState, String> {
    show(&app);
    let service = detection.inner().clone();
    tauri::async_runtime::spawn_blocking(move || service.manual_start())
        .await
        .map_err(app_error)??;
    Ok(recording.state())
}
#[tauri::command]
async fn quit_application(
    app: tauri::AppHandle,
    recording: State<'_, RecordingService>,
    exit_gate: State<'_, ExitGate>,
) -> Result<(), String> {
    request_exit(&app, recording.inner().clone(), exit_gate.inner());
    Ok(())
}
#[tauri::command]
async fn stop_recording(
    recording: State<'_, RecordingService>,
    detection: State<'_, DetectionService>,
) -> Result<RecordingState, String> {
    let service = detection.inner().clone();
    tauri::async_runtime::spawn_blocking(move || service.manual_stop())
        .await
        .map_err(app_error)??;
    Ok(recording.state())
}
fn open_folder(path: &std::path::Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    std::process::Command::new("explorer")
        .arg(path)
        .spawn()
        .map_err(app_error)?;
    #[cfg(target_os = "macos")]
    std::process::Command::new("open")
        .arg(path)
        .spawn()
        .map_err(app_error)?;
    #[cfg(target_os = "linux")]
    std::process::Command::new("xdg-open")
        .arg(path)
        .spawn()
        .map_err(app_error)?;
    Ok(())
}
#[tauri::command]
fn open_recordings_folder(app: tauri::AppHandle) -> Result<(), String> {
    open_folder(&recordings_library(&app)?)
}
#[derive(Serialize, Clone)]
struct BrowserExtensionStatus {
    connected: bool,
    last_message_seconds_ago: Option<u64>,
    registered: bool,
    browsers: Vec<String>,
}
fn browser_extension_status(
    app: &tauri::AppHandle,
    bridge: &browser_bridge::BrowserBridgeState,
) -> Result<BrowserExtensionStatus, String> {
    let home = app.path().home_dir().map_err(app_error)?;
    let fs = browser_registration::real::RealFileWriter;
    let browsers = browser_registration::installed_browsers(&fs, &home);
    Ok(BrowserExtensionStatus {
        connected: bridge.has_ever_connected(),
        last_message_seconds_ago: bridge.last_message_at().map(|at| at.elapsed().as_secs()),
        registered: !browsers.is_empty(),
        browsers: browsers
            .into_iter()
            .map(|b| b.label().to_string())
            .collect(),
    })
}
#[tauri::command]
fn get_browser_extension_status(
    app: tauri::AppHandle,
    bridge: State<browser_bridge::BrowserBridgeState>,
) -> Result<BrowserExtensionStatus, String> {
    browser_extension_status(&app, &bridge)
}
#[tauri::command]
fn connect_browser_extension(
    app: tauri::AppHandle,
    bridge: State<browser_bridge::BrowserBridgeState>,
) -> Result<BrowserExtensionStatus, String> {
    let home = app.path().home_dir().map_err(app_error)?;
    let exe = std::env::current_exe().map_err(app_error)?;
    let mut fs = browser_registration::real::RealFileWriter;
    let mut registry = browser_registration::real::RealRegistryWriter;
    browser_registration::install(&mut fs, &mut registry, &exe, &home)?;
    browser_extension_status(&app, &bridge)
}
#[tauri::command]
fn disconnect_browser_extension(
    app: tauri::AppHandle,
    bridge: State<browser_bridge::BrowserBridgeState>,
) -> Result<BrowserExtensionStatus, String> {
    let home = app.path().home_dir().map_err(app_error)?;
    let mut fs = browser_registration::real::RealFileWriter;
    let mut registry = browser_registration::real::RealRegistryWriter;
    browser_registration::uninstall(&mut fs, &mut registry, &home)?;
    browser_extension_status(&app, &bridge)
}
/// Where the unpacked `browser-extension/` folder can be found for this run.
/// In order: the installed/portable bundle's resources (see the `resources`
/// map in `tauri.conf.json`), a copy placed beside the executable (the
/// portable .zip package -- see `scripts/package-portable.ps1`), then --
/// `cfg(debug_assertions)` only -- the checkout `npm run tauri -- dev` runs
/// from. `CARGO_MANIFEST_DIR` is a *build-machine* path baked in at compile
/// time, so it must never be used in a release build.
fn browser_extension_folder(app: &tauri::AppHandle) -> Result<std::path::PathBuf, String> {
    if let Ok(dir) = app.path().resource_dir() {
        let dir = dir.join("browser-extension");
        if dir.exists() {
            return Ok(dir);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent().map(|p| p.join("browser-extension")) {
            if dir.exists() {
                return Ok(dir);
            }
        }
    }
    #[cfg(debug_assertions)]
    {
        let dev = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("browser-extension");
        if dev.exists() {
            return Ok(dev);
        }
    }
    Err("Could not find the browser-extension folder next to this build.".into())
}
#[tauri::command]
fn open_browser_extension_folder(app: tauri::AppHandle) -> Result<(), String> {
    open_folder(&browser_extension_folder(&app)?)
}
fn set_recordings_folder_inner(app: &tauri::AppHandle, raw: String) -> Result<Settings, String> {
    let canonical = validate_new_recordings_folder(app, &raw)?;
    let state = app.state::<Mutex<SettingsStorage>>();
    let mut storage = state.lock().map_err(app_error)?;
    let mut current = storage.load().map_err(app_error)?;
    let new_value = canonical.display().to_string();
    if current.recordings_folder.as_deref() == Some(new_value.as_str()) {
        return Ok(current);
    }
    let previous = current
        .recordings_folder
        .clone()
        .map(Ok)
        .unwrap_or_else(|| recordings_dir(app).map(|p| p.display().to_string()))?;
    record_previous_library_root(&mut current, previous);
    current.recordings_folder = Some(new_value);
    storage.save(current).map_err(app_error)
}
/// Opens the OS folder picker and, if the user chooses a folder, validates
/// and saves it as the recordings folder. `None` means the user cancelled.
#[tauri::command]
async fn choose_recordings_folder(app: tauri::AppHandle) -> Result<Option<Settings>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let selected = app
            .dialog()
            .file()
            .set_title("Choose a recordings folder")
            .blocking_pick_folder();
        let Some(selected) = selected else {
            return Ok(None);
        };
        let path = selected
            .as_path()
            .ok_or("Choose a local folder.")?
            .to_path_buf();
        set_recordings_folder_inner(&app, path.display().to_string()).map(Some)
    })
    .await
    .map_err(app_error)?
}
/// Same validation as `choose_recordings_folder`, for a path supplied
/// directly (used by tests and any future manual-entry UI).
#[tauri::command]
async fn set_recordings_folder(path: String, app: tauri::AppHandle) -> Result<Settings, String> {
    tauri::async_runtime::spawn_blocking(move || set_recordings_folder_inner(&app, path))
        .await
        .map_err(app_error)?
}
/// Reverts to the default (app data directory) location. New recordings go
/// there immediately; existing ones already under the just-abandoned folder
/// remain resolvable because it is kept as a legacy root.
#[tauri::command]
async fn reset_recordings_folder(app: tauri::AppHandle) -> Result<Settings, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<Mutex<SettingsStorage>>();
        let mut storage = state.lock().map_err(app_error)?;
        let mut current = storage.load().map_err(app_error)?;
        if let Some(folder) = current.recordings_folder.take() {
            record_previous_library_root(&mut current, folder);
        }
        storage.save(current).map_err(app_error)
    })
    .await
    .map_err(app_error)?
}
/// Explicitly moves every finalized recording (plus anything left mid-move
/// by a prior crash) from wherever it currently lives to the configured
/// recordings folder. Never automatic, and never touches a recording that is
/// still recording/processing -- see `library_move.rs` for the crash-safe
/// copy-verify-commit-delete sequence used per recording.
#[tauri::command]
async fn move_recordings_to_configured_folder(
    app: tauri::AppHandle,
    recording: State<'_, RecordingService>,
) -> Result<library_move::MoveSummary, String> {
    let service = recording.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = try_processing_guard()?;
        if matches!(service.state().status.as_str(), "recording" | "processing") {
            return Err("Stop the active recording before moving recordings.".into());
        }
        let state_root = recordings_dir(&app)?;
        let destination = current_library_root(&app)?;
        let extra_roots = extra_library_roots(&app);
        let store = RecordingStore::open(&state_root)?;
        let destination_canonical = std::fs::canonicalize(&destination).ok();
        let mut ids = library_move::pending_recording_ids(&state_root);
        for recording in store.finalized_eligible()? {
            if !ids.contains(&recording.recording_id) {
                ids.push(recording.recording_id);
            }
        }
        let mut results = Vec::with_capacity(ids.len());
        for recording_id in ids {
            let Some(recording) = store.get_by_id(&recording_id)? else {
                continue;
            };
            let already_there = recording
                .library_root
                .as_deref()
                .and_then(|saved| std::fs::canonicalize(saved).ok())
                == destination_canonical;
            if already_there {
                continue;
            }
            let outcome = library_move::move_one(
                &state_root,
                &state_root,
                &extra_roots,
                &destination,
                &store,
                &recording,
            );
            results.push(library_move::MoveResult {
                recording_id,
                moved: outcome.is_ok(),
                error: outcome.err(),
            });
        }
        service.refresh_history()?;
        Ok(library_move::MoveSummary { results })
    })
    .await
    .map_err(app_error)?
}
#[tauri::command]
async fn open_recording_folder(recording_id: String, app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let id = uuid::Uuid::parse_str(&recording_id).map_err(|_| "Invalid recording identity.")?;
        if id.to_string() != recording_id {
            return Err("Recording identity must be a canonical UUID.".into());
        }
        let root = recordings_dir(&app)?;
        let recording = RecordingStore::open(&root)?
            .get_by_id(&recording_id)?
            .ok_or("Recording metadata is unavailable.")?;
        let directory =
            resolved_recording_directory(&root, &extra_library_roots(&app), &recording)?;
        open_folder(&directory)
    })
    .await
    .map_err(app_error)?
}
fn show(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

fn request_exit(app: &tauri::AppHandle, service: RecordingService, gate: &ExitGate) {
    if !try_begin_exit(&gate.0) {
        return;
    }
    let app = app.clone();
    let gate = gate.clone();
    // The state outlives the application event loop. Keep all blocking writer
    // finalization off Tauri's event/UI thread.
    thread::spawn(move || {
        if let Some(detection) = app.try_state::<DetectionService>() {
            detection.shutdown();
        }
        let result = service
            .shutdown()
            .and_then(|()| app.state::<TranscriptionService>().shutdown())
            .and_then(|()| app.state::<DiarizationService>().shutdown())
            .and_then(|()| app.state::<SummaryService>().shutdown())
            .and_then(|()| app.state::<AppFlowyService>().shutdown())
            .and_then(|()| app.state::<AtomikKbService>().shutdown())
            .and_then(|()| app.state::<CompressionService>().shutdown());
        app.state::<SearchService>().shutdown();
        match result {
            Ok(()) => {
                gate.0.store(EXIT_ALLOWED, Ordering::Release);
                app.exit(0);
            }
            Err(error) => {
                gate.0.store(EXIT_NORMAL, Ordering::Release);
                show(&app);
                let _ = app.emit(
                    "recording-failed",
                    format!("Could not finish recording before exit: {error}"),
                );
            }
        }
    });
}
fn try_begin_exit(gate: &AtomicU8) -> bool {
    gate.compare_exchange(
        EXIT_NORMAL,
        EXIT_SHUTTING_DOWN,
        Ordering::AcqRel,
        Ordering::Acquire,
    )
    .is_ok()
}

fn start_tray_status_updater(app: tauri::AppHandle) {
    thread::spawn(move || {
        let idle_icon = tauri::image::Image::from_bytes(include_bytes!("../icons/icon.png")).ok();
        let active_icon = idle_icon.as_ref().map(|icon| {
            let mut pixels = icon.rgba().to_vec();
            // Recolor the teal background; keep the original crisp microphone silhouette.
            for pixel in pixels.as_chunks_mut::<4>().0 {
                if pixel[1] > pixel[0].saturating_add(25) && pixel[0] < 100 {
                    pixel[0] = 190;
                    pixel[1] = 48;
                    pixel[2] = 55;
                }
            }
            tauri::image::Image::new_owned(pixels, icon.width(), icon.height())
        });
        let mut previous = String::new();
        loop {
            let state = app.state::<RecordingService>().state();
            let active = state.active.is_some();
            let key = format!("{}:{active}", state.status);
            if key != previous {
                previous = key;
                if let Some(controls) = app.try_state::<TrayControls>() {
                    let recording = active || state.status == "recording";
                    let processing = state.status == "processing";
                    let _ = controls.start.set_enabled(!recording && !processing);
                    let _ = controls.stop.set_enabled(recording);
                    let tooltip = if recording {
                        "Atomik Meeting Recorder — Recording"
                    } else if processing {
                        "Atomik Meeting Recorder — Saving recording"
                    } else {
                        "Atomik Meeting Recorder — Ready"
                    };
                    let _ = controls.tray.set_tooltip(Some(tooltip));
                    let _ = controls.tray.set_icon(if recording {
                        active_icon.clone()
                    } else {
                        idle_icon.clone()
                    });
                }
            }
            thread::sleep(Duration::from_millis(300));
        }
    });
}

fn install_tray(app: &tauri::App) -> Result<TrayControls, tauri::Error> {
    let open = MenuItem::with_id(app, "open", "Open application", true, None::<&str>)?;
    let start = MenuItem::with_id(app, "start", "Start recording", true, None::<&str>)?;
    let stop = MenuItem::with_id(app, "stop", "Stop recording", false, None::<&str>)?;
    let settings = MenuItem::with_id(app, "settings", "Settings", true, None::<&str>)?;
    let folder = MenuItem::with_id(app, "folder", "Open recordings folder", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &start, &stop, &settings, &folder, &quit])?;
    let icon = tauri::image::Image::from_bytes(include_bytes!("../icons/icon.png"))?;
    let tray = TrayIconBuilder::with_id("main-tray")
        .icon(icon)
        .menu(&menu)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "open" => show(app),
            "settings" => {
                show(app);
                let _ = app.emit("navigate-settings", ());
            }
            "start" => {
                show(app);
                let app = app.clone();
                std::mem::drop(tauri::async_runtime::spawn_blocking(move || {
                    match app.state::<DetectionService>().manual_start() {
                        Ok(()) => {
                            let _ = app.emit("recording-started", ());
                        }
                        Err(error) => {
                            let _ = app.emit("recording-failed", error);
                        }
                    }
                }));
            }
            "stop" => {
                let app = app.clone();
                std::mem::drop(tauri::async_runtime::spawn_blocking(move || {
                    if let Err(error) = app.state::<DetectionService>().manual_stop() {
                        let _ = app.emit("recording-failed", error);
                    }
                }));
            }
            "folder" => {
                let app = app.clone();
                std::mem::drop(tauri::async_runtime::spawn_blocking(move || {
                    if let Err(error) = open_recordings_folder(app.clone()) {
                        let _ = app.emit("recording-failed", error);
                    }
                }));
            }
            "quit" => {
                let service = app.state::<RecordingService>().inner().clone();
                let gate = app.state::<ExitGate>();
                request_exit(app, service, gate.inner());
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let tauri::tray::TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(TrayControls { tray, start, stop })
}

/// Runs on every OS-level key-down of the registered shortcut (not a
/// release, and not while another press is still debounced -- see
/// `hotkey::Debounce`). Decides idle/recording/awaiting-approval purely via
/// `hotkey::decide_toggle_action` and then drives the exact same
/// `DetectionService` methods the Start/Stop buttons and tray menu use, so
/// behavior (including the "already in progress"/"no recording" guards) is
/// identical regardless of trigger.
fn handle_hotkey_event(app: &tauri::AppHandle, event: tauri_plugin_global_shortcut::ShortcutEvent) {
    if event.state() != tauri_plugin_global_shortcut::ShortcutState::Pressed {
        return;
    }
    if !app
        .state::<hotkey::Debounce>()
        .try_fire(std::time::Instant::now(), Duration::from_secs(1))
    {
        return;
    }
    let app = app.clone();
    std::mem::drop(tauri::async_runtime::spawn_blocking(move || {
        let detection = app.state::<DetectionService>();
        let current = detection.state();
        match hotkey::decide_toggle_action(&current.phase, current.approval_id.as_deref()) {
            hotkey::ToggleAction::Start => {
                show(&app);
                match detection.manual_start() {
                    Ok(()) => {
                        let _ = app.emit("recording-started", ());
                    }
                    Err(error) => {
                        let _ = app.emit("recording-failed", error);
                    }
                }
            }
            hotkey::ToggleAction::Stop => {
                if let Err(error) = detection.manual_stop() {
                    let _ = app.emit("recording-failed", error);
                }
            }
            hotkey::ToggleAction::Approve(id) => {
                if let Err(error) = detection.approve_pending(&id) {
                    let _ = app.emit("recording-failed", error);
                }
            }
        }
    }));
}

pub fn run() {
    let app = tauri::Builder::default().plugin(single_instance(|app, _, _| show(app))).plugin(tauri_plugin_dialog::init()).plugin(
        tauri_plugin_global_shortcut::Builder::new()
            .with_handler(|app, _shortcut, event| handle_hotkey_event(app, event))
            .build(),
    ).setup(|app| {
    let database = app.path().app_config_dir()?.join("settings.sqlite3");
    let recording_dir = recordings_dir(app.handle()).map_err(std::io::Error::other)?;
    app.manage(Mutex::new(SettingsStorage::new(database)));
    // Shared with detection (as a high-confidence signal source) and
    // recording (as a preferred meeting-title source); see browser_bridge.rs.
    let browser_bridge_state = browser_bridge::BrowserBridgeState::new();
    browser_bridge::spawn_server(browser_bridge_state.clone());
    app.manage(browser_bridge_state.clone());
    let recording_service_app = app.handle().clone();
    let recording_library_app = app.handle().clone();
    let recording_title_bridge = browser_bridge_state.clone();
    app.manage(RecordingService::with_library_roots(
        recording_dir.clone(),
        Arc::new(move || current_library_root(&recording_service_app)),
        Arc::new(move || extra_library_roots(&recording_library_app)),
        Arc::new(move || {
            recording_title_bridge
                .current_title()
                .or_else(meeting_title::best_effort_title)
        }),
    ));
    app.manage(TrayStatus::default()); app.manage(AudioScanGate::default()); app.manage(ExitGate(Arc::new(AtomicU8::new(EXIT_NORMAL))));
    let detection_app = app.handle().clone();
    let prompt_app = app.handle().clone();
    let detection = DetectionService::new(recording_dir.join("detection.sqlite3"), NativeDetectorAdapter(NativeMeetingDetector::new(), browser_bridge_state.clone()), Arc::new(move || detection_settings(&detection_app)), Arc::new(AppRecordingBoundary(app.handle().clone())), Arc::new(move |snapshot| {
        show(&prompt_app);
        let _ = prompt_app.emit("detection-state", snapshot);
    }));
    app.manage(detection);
    app.manage(ModelImportGate::default());
    app.manage(Mutex::new(HotkeyStatus::default()));
    app.manage(hotkey::Debounce::new());
    let initial_settings = app_settings(app.handle()).map_err(std::io::Error::other)?;
    apply_hotkey_settings(app.handle(), &initial_settings);
    let transcription_app = app.handle().clone();
    app.manage(TranscriptionService::new(recording_dir.clone(), Arc::new(move || {
        let settings = transcription_app.state::<Mutex<SettingsStorage>>().lock().map_err(app_error)?.load().map_err(app_error)?;
        Ok(TranscriptionSettings {
            model_key: whisper_model_key(&settings.whisper_model).into(),
            language: settings.transcription_language.clone(),
            echo_cancellation: settings.echo_cancellation,
            dedupe_echo_segments: settings.dedupe_echo_segments,
            local_speaker_name: settings.local_speaker_name,
            extra_library_roots: extra_library_roots(&transcription_app),
        })
    }), Arc::new(transcription_engine::LocalWhisperEngine::new())));
    let speaker_app = app.handle().clone();
    app.manage(DiarizationService::new(recording_dir.clone(), Arc::new(move || {
        let settings = speaker_app.state::<Mutex<SettingsStorage>>().lock().map_err(app_error)?.load().map_err(app_error)?;
        Ok(diarization::DiarizationSettings { enabled: settings.diarization_enabled, recognize_known_voices: settings.recognize_known_voices, extra_library_roots: extra_library_roots(&speaker_app) })
    }), Arc::new(diarization_engine::LocalDiarizationEngine::new())));
    let summary_app = app.handle().clone();
    app.manage(SummaryService::new(recording_dir.clone(), Arc::new(move || {
        let settings = summary_app.state::<Mutex<SettingsStorage>>().lock().map_err(app_error)?.load().map_err(app_error)?;
        Ok(SummarySettings { enabled: settings.summary_enabled, ollama_url: settings.ollama_url, model: settings.summary_model, extra_library_roots: extra_library_roots(&summary_app) })
    }), Arc::new(summary_engine::OllamaSummaryEngine::new())));
    let appflowy_app = app.handle().clone();
    let appflowy_credentials: SharedCredentialStore = Arc::new(OsCredentialStore);
    app.manage(AppFlowyService::new(recording_dir.clone(), Arc::new(move || {
        let settings = appflowy_app.state::<Mutex<SettingsStorage>>().lock().map_err(app_error)?.load().map_err(app_error)?;
        Ok(AppFlowySettings {
            enabled: settings.appflowy_enabled,
            auto_export: settings.appflowy_auto_export,
            base_url: settings.appflowy_base_url,
            use_native_block: settings.appflowy_use_native_block,
            workspace_id: settings.appflowy_workspace_id,
            parent_view_id: settings.appflowy_parent_view_id,
            diarization_enabled: settings.diarization_enabled,
            summary_enabled: settings.summary_enabled,
            local_speaker_name: settings.local_speaker_name,
            extra_library_roots: extra_library_roots(&appflowy_app),
        })
    }), appflowy_credentials));
    let atomik_kb_app = app.handle().clone();
    let atomik_kb_credentials: SharedCredentialStore = Arc::new(atomik_kb_credentials::OsCredentialStore);
    app.manage(AtomikKbService::new(recording_dir.clone(), Arc::new(move || {
        let settings = atomik_kb_app.state::<Mutex<SettingsStorage>>().lock().map_err(app_error)?.load().map_err(app_error)?;
        Ok(AtomikKbSettings {
            enabled: settings.atomik_kb_enabled,
            auto_export: settings.atomik_kb_auto_export,
            port: settings.atomik_kb_port,
            space_name: settings.atomik_kb_space_name,
            diarization_enabled: settings.diarization_enabled,
            summary_enabled: settings.summary_enabled,
            local_speaker_name: settings.local_speaker_name,
            extra_library_roots: extra_library_roots(&atomik_kb_app),
        })
    }), atomik_kb_credentials));
    let compress_app = app.handle().clone();
    app.manage(CompressionService::new(recording_dir.clone(), Arc::new(move || {
        let settings = compress_app.state::<Mutex<SettingsStorage>>().lock().map_err(app_error)?.load().map_err(app_error)?;
        Ok(CompressionSettings { enabled: settings.compress_audio, extra_library_roots: extra_library_roots(&compress_app) })
    })));
    let search_app = app.handle().clone();
    app.manage(SearchService::with_library_roots(recording_dir.clone(), Arc::new(move || extra_library_roots(&search_app))));
    let availability = match install_tray(app) {
        Ok(controls) => {
            app.manage(controls);
            start_tray_status_updater(app.handle().clone());
            TrayAvailability { available: true, error: None }
        },
        Err(error) => TrayAvailability { available: false, error: Some(format!("System tray is unavailable. Closing this window will exit the app. ({error})")) },
    };
    *app.state::<TrayStatus>().0.lock().map_err(|_| std::io::Error::other("Tray status lock poisoned"))? = availability;
    Ok(())
}).on_window_event(|window, event| {
    if let tauri::WindowEvent::CloseRequested { api, .. } = event {
        #[cfg(not(target_os = "linux"))]
        if window.state::<TrayStatus>().0.lock().map(|status| status.available).unwrap_or(false) {
            api.prevent_close();
            let _ = window.hide();
            return;
        }
        // Keep the window alive until background finalization has succeeded;
        // a failed shutdown returns the user to a visible, retryable app.
        api.prevent_close();
        let app = window.app_handle().clone();
        let service = app.state::<RecordingService>().inner().clone();
        let gate = app.state::<ExitGate>();
        request_exit(&app, service, gate.inner());
    }
}).invoke_handler(tauri::generate_handler![get_settings, save_settings, get_audio_devices, save_audio_selection, get_app_state, get_recording_state, get_detection_state, get_transcription_state, import_whisper_model, retry_transcription, transcribe_recording, restart_transcription, rename_recording, delete_recording, delete_recordings_from_disk, get_diarization_state, import_diarization_model, retry_diarization, open_transcript, get_summary_state, list_summary_models, test_ollama_connection, retry_summary, regenerate_summary, queue_summary, open_summary, get_appflowy_state, appflowy_request_otp, appflowy_verify_otp, appflowy_sign_out, appflowy_list_workspaces, appflowy_export_now, appflowy_export_again, appflowy_retry, appflowy_list_destinations, appflowy_list_pages, open_appflowy_url, get_atomik_kb_state, atomik_kb_save_token, atomik_kb_clear_token, atomik_kb_test_connection, atomik_kb_export_now, atomik_kb_export_again, atomik_kb_retry, atomik_kb_list_pages, get_compression_state, retry_compression, audio_storage_summary, confirm_detected_recording, dismiss_detected_recording, start_recording, stop_recording, open_recordings_folder, open_recording_folder, choose_recordings_folder, set_recordings_folder, reset_recordings_folder, move_recordings_to_configured_folder, quit_application, search_transcripts, get_browser_extension_status, connect_browser_extension, disconnect_browser_extension, open_browser_extension_folder, get_hotkey_status, list_speaker_labels, set_speaker_name, delete_speaker_name, speaker_names_changed_since_summary, list_voice_profiles, list_voice_profile_samples, get_voice_sample_audio, delete_voice_profile_sample, merge_voice_profiles, get_speaker_clip, rename_voice_profile, delete_voice_profile, forget_all_voice_profiles, reidentify_speakers]).build(tauri::generate_context!()).expect("failed to build Atomik Meeting Recorder");
    app.run(|handle, event| {
        if let tauri::RunEvent::ExitRequested { api, .. } = event {
            let gate = handle.state::<ExitGate>();
            if gate.0.load(Ordering::Acquire) != EXIT_ALLOWED {
                api.prevent_exit();
                request_exit(
                    handle,
                    handle.state::<RecordingService>().inner().clone(),
                    gate.inner(),
                );
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selection_normalization_rejects_duplicates_and_retains_missing_in_order() {
        let inventory = audio_devices::fixture_snapshot();
        let previous = vec![AudioSourceSelection {
            id: "gone".into(),
            name: "Unplugged mic".into(),
            direction: AudioSourceDirection::Input,
        }];
        assert!(normalize_selection(
            &inventory,
            &previous,
            vec!["input-a".into(), "input-a".into()]
        )
        .is_err());
        assert!(normalize_selection(&inventory, &previous, vec!["unknown".into()]).is_err());
        let selected =
            normalize_selection(&inventory, &previous, vec!["gone".into(), "input-a".into()])
                .unwrap();
        assert_eq!(selected[0].id, "gone");
        assert_eq!(selected[1].name, "Desk microphone");
    }
    fn device(id: &str, name: &str, direction: AudioDeviceDirection) -> audio_devices::AudioDevice {
        audio_devices::AudioDevice {
            id: Some(id.into()),
            name: name.into(),
            direction,
            is_default: false,
            default_format: None,
            selectable: true,
            unavailable_reason: None,
        }
    }
    fn source(id: &str, name: &str, direction: AudioSourceDirection) -> AudioSourceSelection {
        AudioSourceSelection {
            id: id.into(),
            name: name.into(),
            direction,
        }
    }
    #[test]
    fn device_name_key_strips_windows_instance_prefix() {
        assert_eq!(
            device_name_key("Speakers (2- Focusrite USB Audio)"),
            "Speakers (Focusrite USB Audio)"
        );
        assert_eq!(device_name_key("12- Headset"), "Headset");
        assert_eq!(
            device_name_key("Analogue 1 + 2 (Focusrite)"),
            "Analogue 1 + 2 (Focusrite)"
        );
        assert_eq!(device_name_key("Mic (2-channel)"), "Mic (2-channel)");
    }
    #[test]
    fn missing_source_rebinds_to_renamed_live_device_of_same_direction() {
        let inventory = AudioInventorySnapshot {
            backend: "test".into(),
            devices: vec![
                device(
                    "new-in:input",
                    "Analogue 1 + 2 (Focusrite USB Audio)",
                    AudioDeviceDirection::Input,
                ),
                device(
                    "new-out:output",
                    "Speakers (Focusrite USB Audio)",
                    AudioDeviceDirection::Output,
                ),
            ],
            errors: vec![],
        };
        let saved = vec![
            source(
                "old-out:output",
                "Speakers (2- Focusrite USB Audio)",
                AudioSourceDirection::Output,
            ),
            source(
                "new-in:input",
                "Analogue 1 + 2 (Focusrite USB Audio)",
                AudioSourceDirection::Input,
            ),
        ];
        let rebound = rebind_by_name(&inventory, &saved).unwrap();
        assert_eq!(rebound[0].id, "new-out:output");
        assert_eq!(rebound[0].name, "Speakers (Focusrite USB Audio)");
        assert_eq!(rebound[1], saved[1]);
        assert!(rebind_by_name(&inventory, &rebound).is_none());
    }
    #[test]
    fn missing_source_is_left_alone_when_match_is_ambiguous_wrong_direction_or_taken() {
        let two = AudioInventorySnapshot {
            backend: "test".into(),
            devices: vec![
                device(
                    "a:output",
                    "Speakers (Focusrite)",
                    AudioDeviceDirection::Output,
                ),
                device(
                    "b:output",
                    "Speakers (3- Focusrite)",
                    AudioDeviceDirection::Output,
                ),
            ],
            errors: vec![],
        };
        let gone = vec![source(
            "gone:output",
            "Speakers (2- Focusrite)",
            AudioSourceDirection::Output,
        )];
        assert!(rebind_by_name(&two, &gone).is_none());
        let input_only = AudioInventorySnapshot {
            backend: "test".into(),
            devices: vec![device(
                "a:input",
                "Speakers (Focusrite)",
                AudioDeviceDirection::Input,
            )],
            errors: vec![],
        };
        assert!(rebind_by_name(&input_only, &gone).is_none());
        let one = AudioInventorySnapshot {
            backend: "test".into(),
            devices: vec![device(
                "a:output",
                "Speakers (Focusrite)",
                AudioDeviceDirection::Output,
            )],
            errors: vec![],
        };
        let taken = vec![
            source(
                "a:output",
                "Speakers (Focusrite)",
                AudioSourceDirection::Output,
            ),
            source(
                "gone:output",
                "Speakers (2- Focusrite)",
                AudioSourceDirection::Output,
            ),
        ];
        assert!(rebind_by_name(&one, &taken).is_none());
    }
    #[test]
    fn exit_gate_allows_one_finalization_attempt_and_can_retry_after_error() {
        let gate = AtomicU8::new(EXIT_NORMAL);
        assert!(try_begin_exit(&gate));
        assert!(!try_begin_exit(&gate));
        gate.store(EXIT_NORMAL, Ordering::Release);
        assert!(try_begin_exit(&gate));
        gate.store(EXIT_ALLOWED, Ordering::Release);
        assert!(!try_begin_exit(&gate));
    }
    fn lib_test_root() -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("meeting-lib-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }
    fn synthetic_base_model(root: &std::path::Path) -> std::path::PathBuf {
        let mut header = [0u8; 48];
        header[..4].copy_from_slice(&0x67676d6cu32.to_le_bytes());
        header[20..24].copy_from_slice(&6i32.to_le_bytes());
        header[28..32].copy_from_slice(&512i32.to_le_bytes());
        header[36..40].copy_from_slice(&6i32.to_le_bytes());
        let path = root.join("synthetic-base-header.bin");
        std::fs::write(&path, header).unwrap();
        path
    }
    #[test]
    fn importing_a_model_switches_an_unavailable_selected_setting() {
        let root = lib_test_root();
        let settings = Mutex::new(SettingsStorage::new(root.join("settings.sqlite3")));
        {
            let mut storage = settings.lock().unwrap();
            let mut current = storage.load().unwrap();
            current.whisper_model = store::WhisperModel::Small;
            storage.save(current).unwrap();
        }
        let service = TranscriptionService::with_inhibition(
            root.clone(),
            Arc::new(|| Ok(TranscriptionSettings::for_model("small"))),
            Arc::new(transcription_engine::LocalWhisperEngine::new()),
            true,
        );
        // "small" has not been imported: switching to the just-imported "base" fixes it.
        let switched =
            switch_to_imported_model_if_unavailable(&settings, &service, "base").unwrap();
        assert_eq!(switched, Some("base".into()));
        assert_eq!(
            settings.lock().unwrap().load().unwrap().whisper_model,
            store::WhisperModel::Base
        );
        service.shutdown().unwrap();
    }
    #[test]
    fn switch_is_a_no_op_when_the_selected_model_is_already_available() {
        let root = lib_test_root();
        let settings = Mutex::new(SettingsStorage::new(root.join("settings.sqlite3")));
        let service = TranscriptionService::with_inhibition(
            root.clone(),
            Arc::new(|| Ok(TranscriptionSettings::for_model("base"))),
            Arc::new(transcription_engine::LocalWhisperEngine::new()),
            true,
        );
        service.import_model(synthetic_base_model(&root)).unwrap();
        let switched =
            switch_to_imported_model_if_unavailable(&settings, &service, "base").unwrap();
        assert_eq!(switched, None);
        assert_eq!(
            settings.lock().unwrap().load().unwrap().whisper_model,
            store::WhisperModel::Base
        );
        service.shutdown().unwrap();
    }

    fn scratch_dir(name: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "meeting-lib-folder-test-{name}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn relative_path_is_rejected() {
        assert!(validate_new_recordings_folder_path("relative/folder").is_err());
    }

    #[test]
    fn a_file_is_rejected() {
        let dir = scratch_dir("file");
        let file = dir.join("not-a-folder.txt");
        std::fs::write(&file, b"x").unwrap();
        let error = validate_new_recordings_folder_path(&file.display().to_string()).unwrap_err();
        assert!(error.contains("not a file"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_is_rejected() {
        let dir = scratch_dir("symlink-base");
        let target = dir.join("real");
        std::fs::create_dir(&target).unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let error = validate_new_recordings_folder_path(&link.display().to_string()).unwrap_err();
        assert!(error.contains("symbolic link"), "{error}");
    }

    #[test]
    fn a_drive_or_filesystem_root_is_rejected() {
        let root = if cfg!(windows) {
            std::path::Path::new(&scratch_dir("root-probe"))
                .components()
                .next()
                .map(|c| {
                    let mut prefix = c.as_os_str().to_os_string();
                    prefix.push("\\");
                    std::path::PathBuf::from(prefix)
                })
                .unwrap()
        } else {
            std::path::PathBuf::from("/")
        };
        let error = validate_new_recordings_folder_path(&root.display().to_string()).unwrap_err();
        // Either this process cannot write directly to a drive root (the
        // common case, caught first), or it can and the root-path check
        // below catches it instead -- both are the correct rejection.
        assert!(
            error.contains("root") || error.contains("not writable"),
            "{error}"
        );
    }

    #[test]
    fn the_applications_own_install_directory_is_rejected() {
        let exe = std::env::current_exe().unwrap();
        let install_dir = exe.parent().unwrap();
        let error =
            validate_new_recordings_folder_path(&install_dir.display().to_string()).unwrap_err();
        assert!(error.contains("install directory"), "{error}");
    }

    #[test]
    fn a_fresh_writable_nested_folder_is_accepted_and_created() {
        let dir = scratch_dir("valid").join("nested").join("recordings");
        assert!(!dir.exists());
        let accepted = validate_new_recordings_folder_path(&dir.display().to_string()).unwrap();
        assert!(accepted.is_dir());
    }

    #[test]
    fn record_previous_library_root_dedupes_and_caps() {
        let mut settings = Settings::default();
        for i in 0..(store::MAX_LEGACY_LIBRARY_ROOTS + 3) {
            record_previous_library_root(&mut settings, format!("root-{i}"));
        }
        assert_eq!(
            settings.legacy_library_roots.len(),
            store::MAX_LEGACY_LIBRARY_ROOTS
        );
        // Most recent first.
        assert_eq!(
            settings.legacy_library_roots[0],
            format!("root-{}", store::MAX_LEGACY_LIBRARY_ROOTS + 2)
        );
        // Re-recording an existing root moves it to the front instead of duplicating it.
        record_previous_library_root(&mut settings, "root-5".into());
        assert_eq!(settings.legacy_library_roots[0], "root-5");
        assert_eq!(
            settings
                .legacy_library_roots
                .iter()
                .filter(|r| *r == "root-5")
                .count(),
            1
        );
    }

    // --- Browser-signal merging (NativeDetectorAdapter) ---------------

    struct StubNativeDetector(SignalSnapshot);
    impl NativeDetectorTrait for StubNativeDetector {
        fn sample(&mut self) -> meeting_signals::SignalSnapshot {
            meeting_signals::SignalSnapshot {
                supported: self.0.supported,
                meeting: self.0.meeting.clone(),
                detail: self.0.detail.clone(),
                error: self.0.error.clone(),
                sustaining: self.0.sustaining.clone(),
            }
        }
    }
    fn unsupported_native() -> StubNativeDetector {
        StubNativeDetector(SignalSnapshot {
            supported: false,
            meeting: None,
            detail: "Native meeting detection is currently supported only on Windows.".into(),
            error: None,
            sustaining: Vec::new(),
        })
    }

    #[test]
    fn adapter_prefers_a_fresh_browser_in_call_signal_and_carries_the_title() {
        let bridge = browser_bridge::BrowserBridgeState::new();
        bridge.record(browser_bridge::Observation {
            platform: browser_bridge::Platform::Meet,
            state: browser_bridge::CallState::InCall,
            title: Some("Weekly sync".into()),
        });
        let mut adapter = NativeDetectorAdapter(NativeMeetingDetector::new(), bridge);
        let snapshot = adapter.sample();
        assert!(snapshot.supported);
        assert_eq!(snapshot.meeting.as_deref(), Some("browser_meet"));
        assert!(snapshot.detail.contains("Weekly sync"));
        assert!(snapshot.error.is_none());
    }

    #[test]
    fn adapter_falls_back_once_the_browser_reports_ended() {
        let bridge = browser_bridge::BrowserBridgeState::new();
        bridge.record(browser_bridge::Observation {
            platform: browser_bridge::Platform::Meet,
            state: browser_bridge::CallState::Ended,
            title: None,
        });
        struct Adapter(StubNativeDetector, browser_bridge::BrowserBridgeState);
        impl MeetingDetector for Adapter {
            fn sample(&mut self) -> SignalSnapshot {
                if let Some(o) = self.1.current_in_call(std::time::Instant::now()) {
                    return SignalSnapshot {
                        supported: true,
                        meeting: Some(o.platform.provider_key().into()),
                        detail: "unused".into(),
                        error: None,
                        sustaining: Vec::new(),
                    };
                }
                let s = NativeDetectorTrait::sample(&mut self.0);
                if s.supported {
                    return SignalSnapshot {
                        supported: s.supported,
                        meeting: s.meeting,
                        detail: s.detail,
                        error: s.error,
                        sustaining: s.sustaining,
                    };
                }
                if self.1.has_ever_connected() {
                    return SignalSnapshot {
                        supported: true,
                        meeting: None,
                        detail: "No supported meeting hint from the browser extension.".into(),
                        error: None,
                        sustaining: Vec::new(),
                    };
                }
                SignalSnapshot {
                    supported: s.supported,
                    meeting: s.meeting,
                    detail: s.detail,
                    error: s.error,
                    sustaining: s.sustaining,
                }
            }
        }
        let mut adapter = Adapter(unsupported_native(), bridge);
        let snapshot = adapter.sample();
        // Native is unsupported on this test's platform stub, but the
        // extension has connected at least once, so detection still
        // reports supported -- with no active meeting.
        assert!(snapshot.supported);
        assert_eq!(snapshot.meeting, None);
    }

    #[test]
    fn adapter_expires_a_stale_browser_signal_and_falls_back_to_native() {
        let bridge = browser_bridge::BrowserBridgeState::new();
        bridge.record(browser_bridge::Observation {
            platform: browser_bridge::Platform::Meet,
            state: browser_bridge::CallState::InCall,
            title: None,
        });
        // Simulate the heartbeat going stale by checking well past STALE_AFTER
        // directly against the shared state (the same check the adapter runs).
        let far_future =
            std::time::Instant::now() + browser_bridge::STALE_AFTER + Duration::from_secs(5);
        assert!(bridge.current_in_call(far_future).is_none());
    }

    #[test]
    fn adapter_with_no_browser_signal_and_unsupported_native_reports_unsupported() {
        let bridge = browser_bridge::BrowserBridgeState::new(); // never connected
        let mut adapter = NativeDetectorAdapter(NativeMeetingDetector::new(), bridge);
        if !cfg!(target_os = "windows") {
            let snapshot = adapter.sample();
            assert!(!snapshot.supported);
        }
    }
}
