//! Local-only speaker diarization in an owned helper process.
//!
//! sherpa-onnx processes a complete waveform without a cancellation hook. The
//! application therefore runs native inference only in a same-executable child:
//! cancellation, timeout, or a parent crash cannot leave work attached to the
//! Tauri process.

use crate::{
    diarization_types::{DiarizationOutput, DiarizationRequest, SpeakerTurn},
    recording::Track,
    recording_paths::resolved_recording_directory,
    transcription_engine::{hash_model, load_wav_16k_mono, validated_recording_tracks},
};
use serde::Serialize;
use sherpa_onnx::{
    FastClusteringConfig, OfflineSpeakerDiarization, OfflineSpeakerDiarizationConfig,
    OfflineSpeakerSegmentationModelConfig, OfflineSpeakerSegmentationPyannoteModelConfig,
    SpeakerEmbeddingExtractorConfig,
};
use std::{
    collections::HashSet,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

// Real meetings regularly run past an hour; the old 30 minute cap made every
// long meeting fail. 3 h of 16 kHz f32 audio is ~690 MB in the worker process.
const MAX_SOURCE_SECONDS: u64 = 3 * 60 * 60;
const CHILD_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);
const MAX_RESULT_BYTES: u64 = 2 * 1024 * 1024;
const CHILD_EXIT_PARENT_GONE: i32 = 73;

pub trait DiarizationEngine: Send + Sync {
    fn diarize(
        &self,
        request: &DiarizationRequest,
        cancelled: &AtomicBool,
        progress: &mut dyn FnMut(u8),
    ) -> Result<DiarizationOutput, String>;
}

/// Stateless parent-side engine. Native inference runs only in the worker.
#[derive(Default)]
pub struct LocalDiarizationEngine;

impl LocalDiarizationEngine {
    pub fn new() -> Self {
        Self
    }
}

impl DiarizationEngine for LocalDiarizationEngine {
    fn diarize(
        &self,
        request: &DiarizationRequest,
        cancelled: &AtomicBool,
        progress: &mut dyn FnMut(u8),
    ) -> Result<DiarizationOutput, String> {
        check_cancelled(cancelled)?;
        validate_request(request)?;
        let recording_dir = recording_directory(request)?;
        let nonce = Uuid::new_v4();
        let request_path = recording_dir.join(format!(".diarization-{nonce}.request.json"));
        let result_path = recording_dir.join(format!(".diarization-{nonce}.result.json"));
        write_json(&request_path, request)?;

        let mut child = match spawn_worker(&request_path, &result_path) {
            Ok(child) => child,
            Err(error) => {
                cleanup(&request_path, &result_path);
                return Err(error);
            }
        };
        // Keep stdin open until this child exits. Its monitor exits it if this
        // parent crashes and the pipe reaches EOF.
        let _parent_liveness_stdin = child.stdin.take();
        progress(0);
        let started = Instant::now();
        let status = loop {
            if let Err(error) = check_cancelled(cancelled) {
                terminate_child(&mut child);
                cleanup(&request_path, &result_path);
                return Err(error);
            }
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Err(error) => {
                    terminate_child(&mut child);
                    cleanup(&request_path, &result_path);
                    return Err(format!("Could not poll diarization worker: {error}"));
                }
                Ok(None) if started.elapsed() >= CHILD_TIMEOUT => {
                    terminate_child(&mut child);
                    cleanup(&request_path, &result_path);
                    return Err("Diarization timed out; no result was applied.".into());
                }
                Ok(None) => thread::sleep(Duration::from_millis(100)),
            }
        };
        if !status.success() {
            cleanup(&request_path, &result_path);
            // The worker only ever prints its own fixed error text (never audio
            // or transcript content), so it is safe to show to the user.
            let mut reason = String::new();
            if let Some(mut stderr) = child.stderr.take() {
                let _ = stderr.by_ref().take(512).read_to_string(&mut reason);
            }
            let reason = reason.trim();
            return Err(if reason.is_empty() {
                "Local diarization worker failed; no result was applied.".into()
            } else {
                format!("Local diarization worker failed: {reason}")
            });
        }
        let output = read_output(&result_path, request);
        cleanup(&request_path, &result_path);
        let output = output?;
        progress(100);
        Ok(output)
    }
}

fn spawn_worker(request_path: &Path, result_path: &Path) -> Result<Child, String> {
    let executable = std::env::current_exe()
        .map_err(|error| format!("Could not locate diarization worker executable: {error}"))?;
    let mut command = Command::new(executable);
    command
        .arg("--diarization-worker")
        .arg(request_path)
        .arg(result_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    command
        .spawn()
        .map_err(|error| format!("Could not start local diarization worker: {error}"))
}

fn terminate_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn cleanup(request_path: &Path, result_path: &Path) {
    let _ = fs::remove_file(request_path);
    let _ = fs::remove_file(result_path);
}

fn check_cancelled(cancelled: &AtomicBool) -> Result<(), String> {
    if cancelled.load(Ordering::Acquire) {
        Err("Diarization cancelled; no result was applied.".into())
    } else {
        Ok(())
    }
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let bytes = serde_json::to_vec(value)
        .map_err(|error| format!("Could not prepare diarization request: {error}"))?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| format!("Could not create local diarization request: {error}"))?;
    file.write_all(&bytes)
        .and_then(|_| file.sync_all())
        .map_err(|error| format!("Could not write local diarization request: {error}"))
}

fn recording_directory(request: &DiarizationRequest) -> Result<PathBuf, String> {
    resolved_recording_directory(
        &request.recordings_root,
        &request.extra_library_roots,
        &request.recording,
    )
    .map_err(|_| "Recording directory is unavailable or invalid.".to_string())
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn validate_managed_model(
    root: &Path,
    path: &Path,
    expected_hash: &str,
) -> Result<PathBuf, String> {
    if !valid_sha256(expected_hash) {
        return Err("Diarization model identity is invalid.".into());
    }
    let model_root_path = root.join("models");
    if fs::symlink_metadata(&model_root_path)
        .map_err(|_| "Managed local model directory is unavailable.".to_string())?
        .file_type()
        .is_symlink()
    {
        return Err("Managed local model directory must not be a symbolic link.".into());
    }
    let model_root = fs::canonicalize(&model_root_path)
        .map_err(|_| "Managed local model directory is unavailable.".to_string())?;
    if model_root.parent() != Some(root) {
        return Err("Managed local model directory escaped the recording root.".into());
    }
    let expected_path = model_root.join(format!("{expected_hash}.onnx"));
    if fs::symlink_metadata(&expected_path)
        .map_err(|_| "Managed diarization model is unavailable.".to_string())?
        .file_type()
        .is_symlink()
        || fs::symlink_metadata(path)
            .map_err(|_| "Selected diarization model is unavailable.".to_string())?
            .file_type()
            .is_symlink()
    {
        return Err("Managed diarization model must not be a symbolic link.".into());
    }
    let expected = fs::canonicalize(&expected_path)
        .map_err(|_| "Managed diarization model is unavailable.".to_string())?;
    let actual = fs::canonicalize(path)
        .map_err(|_| "Selected diarization model is unavailable.".to_string())?;
    if actual != expected || !actual.is_file() || hash_model(&actual)? != expected_hash {
        return Err("Diarization model changed or is outside managed local storage.".into());
    }
    Ok(actual)
}

fn validate_request(request: &DiarizationRequest) -> Result<(PathBuf, PathBuf), String> {
    let root = fs::canonicalize(&request.recordings_root)
        .map_err(|_| "Recording root is unavailable.".to_string())?;
    let _ = validated_recording_tracks(&request.recording, &root, &request.extra_library_roots)?;
    let segmentation = validate_managed_model(
        &root,
        &request.segmentation_model,
        &request.segmentation_hash,
    )?;
    let embedding =
        validate_managed_model(&root, &request.embedding_model, &request.embedding_hash)?;
    Ok((segmentation, embedding))
}

fn read_output(path: &Path, request: &DiarizationRequest) -> Result<DiarizationOutput, String> {
    let metadata = fs::metadata(path)
        .map_err(|_| "Diarization worker did not return a result.".to_string())?;
    if metadata.len() > MAX_RESULT_BYTES {
        return Err("Diarization worker result exceeded its size limit.".into());
    }
    let bytes =
        fs::read(path).map_err(|_| "Could not read diarization worker result.".to_string())?;
    let output: DiarizationOutput = serde_json::from_slice(&bytes)
        .map_err(|_| "Diarization worker returned an invalid result.".to_string())?;
    validate_output(output, request)
}

fn validate_output(
    output: DiarizationOutput,
    request: &DiarizationRequest,
) -> Result<DiarizationOutput, String> {
    if output.recording_id != request.recording.recording_id || output.warnings.len() > 32 {
        return Err("Diarization worker result did not match its request.".into());
    }
    let source_ids: HashSet<&str> = request
        .recording
        .tracks
        .iter()
        .map(|track| track.source_id.as_str())
        .collect();
    for warning in &output.warnings {
        if warning.len() > 512 {
            return Err("Diarization worker returned an oversized warning.".into());
        }
    }
    for turn in &output.turns {
        if !source_ids.contains(turn.source_id.as_str())
            || turn.end_ms < turn.start_ms
            || turn.end_ms > MAX_SOURCE_SECONDS * 1000
            || turn
                .confidence
                .is_some_and(|value| !value.is_finite() || !(0.0..=1.0).contains(&value))
        {
            return Err("Diarization worker returned an invalid turn.".into());
        }
    }
    Ok(output)
}

/// Runs in the dedicated subprocess. No caller-visible audio or transcript is
/// written to stdout/stderr; results go only to the requested local JSON file.
pub fn run_worker(request_path: &Path, result_path: &Path) -> Result<(), String> {
    install_parent_liveness_monitor();
    if fs::symlink_metadata(request_path)
        .map_err(|_| "Could not read diarization worker request.".to_string())?
        .file_type()
        .is_symlink()
    {
        return Err("Diarization worker request must not be a symbolic link.".into());
    }
    let request_metadata = fs::metadata(request_path)
        .map_err(|_| "Could not read diarization worker request.".to_string())?;
    if request_metadata.len() > MAX_RESULT_BYTES {
        return Err("Diarization worker request exceeded its size limit.".into());
    }
    let request_bytes = fs::read(request_path)
        .map_err(|_| "Could not read diarization worker request.".to_string())?;
    let request: DiarizationRequest = serde_json::from_slice(&request_bytes)
        .map_err(|_| "Diarization worker request is invalid.".to_string())?;
    let (segmentation_model, embedding_model) = validate_request(&request)?;
    let directory = recording_directory(&request)?;
    let request_parent = request_path
        .parent()
        .and_then(|parent| fs::canonicalize(parent).ok());
    let result_parent = result_path
        .parent()
        .and_then(|parent| fs::canonicalize(parent).ok());
    if request_parent.as_deref() != Some(directory.as_path())
        || result_parent.as_deref() != Some(directory.as_path())
        || result_path.exists()
    {
        return Err("Diarization worker request or result path is invalid.".into());
    }
    let tracks = validated_recording_tracks(
        &request.recording,
        &request.recordings_root,
        &request.extra_library_roots,
    )?;
    let (output_tracks, mut warnings) = select_diarizable_tracks(tracks);
    let mut turns = Vec::new();
    for (track, path) in output_tracks {
        let samples = load_wav_16k_mono(&path, MAX_SOURCE_SECONDS)?;
        if samples.is_empty() {
            continue;
        }
        let diarizer = create_diarizer(&segmentation_model, &embedding_model)?;
        if diarizer.sample_rate() != 16_000 {
            return Err("Diarization model does not use the required 16 kHz sample rate.".into());
        }
        let result = diarizer
            .process(&samples)
            .ok_or_else(|| "Local diarization processing failed.".to_string())?;
        for segment in result.sort_by_start_time() {
            if !segment.start.is_finite()
                || !segment.end.is_finite()
                || segment.start < 0.0
                || segment.end < segment.start
                || segment.speaker < 0
            {
                return Err("Local diarization returned an invalid segment.".into());
            }
            let start_ms = (segment.start as f64 * 1000.0).round() as u64;
            let end_ms = (segment.end as f64 * 1000.0).round() as u64;
            if end_ms > MAX_SOURCE_SECONDS * 1000 {
                return Err("Local diarization returned a segment beyond the source limit.".into());
            }
            turns.push(SpeakerTurn {
                source_id: track.source_id.clone(),
                start_ms,
                end_ms,
                speaker: segment.speaker as u32,
                confidence: normalize_confidence(segment.confidence),
            });
        }
    }
    merge_minor_speakers(&mut turns);
    turns.sort_by_key(|turn| {
        (
            turn.start_ms,
            turn.end_ms,
            turn.source_id.clone(),
            turn.speaker,
        )
    });
    warnings.push(
        "Speaker numbers are local to each recorded source and are not person identities."
            .to_string(),
    );
    write_json(
        result_path,
        &DiarizationOutput {
            recording_id: request.recording.recording_id,
            turns,
            warnings,
        },
    )
}

/// Clustering still leaves a long tail of one-off micro "speakers" (a cough,
/// crosstalk, a short noisy stretch). A cluster with under
/// `MINOR_SPEAKER_MIN_SECONDS` of speech *and* under `MINOR_SPEAKER_MIN_SHARE`
/// of its source's total speech is not a participant: its turns are handed to
/// the nearest-in-time turn of a major speaker. Per source; if no cluster is
/// major (very short audio) nothing is changed.
const MINOR_SPEAKER_MIN_SECONDS: f64 = 15.0;
const MINOR_SPEAKER_MIN_SHARE: f64 = 0.08;

fn merge_minor_speakers(turns: &mut [SpeakerTurn]) {
    use std::collections::HashMap;
    let sources: HashSet<String> = turns.iter().map(|t| t.source_id.clone()).collect();
    for source in sources {
        let mut seconds: HashMap<u32, f64> = HashMap::new();
        for t in turns.iter().filter(|t| t.source_id == source) {
            *seconds.entry(t.speaker).or_default() += t.end_ms.saturating_sub(t.start_ms) as f64 / 1000.0;
        }
        let total: f64 = seconds.values().sum();
        let is_minor = |speaker: u32| {
            let s = seconds.get(&speaker).copied().unwrap_or(0.0);
            s < MINOR_SPEAKER_MIN_SECONDS && s < total * MINOR_SPEAKER_MIN_SHARE
        };
        let majors: Vec<(u64, u64, u32)> = turns
            .iter()
            .filter(|t| t.source_id == source && !is_minor(t.speaker))
            .map(|t| (t.start_ms, t.end_ms, t.speaker))
            .collect();
        if majors.is_empty() {
            continue;
        }
        for t in turns.iter_mut().filter(|t| t.source_id == source && is_minor(t.speaker)) {
            let gap = |m: &(u64, u64, u32)| {
                if m.1 <= t.start_ms {
                    t.start_ms - m.1
                } else if m.0 >= t.end_ms {
                    m.0 - t.end_ms
                } else {
                    0
                }
            };
            if let Some(best) = majors.iter().min_by_key(|m| gap(m)) {
                t.speaker = best.2;
            }
        }
    }
}

/// sherpa-onnx returns a sentinel (observed on real audio: -2.0) rather than a
/// real score when a confidence cannot be computed -- e.g. only one
/// cluster/speaker was found in the whole track, so there is no
/// second-nearest cluster to compare against. Treating that as "no
/// confidence" (rather than passing the sentinel through) matters twice
/// over: `validate_output` rejects anything outside 0.0..=1.0 as a malformed
/// result (which would otherwise fail every single-speaker recording), and
/// `align_speakers` already treats an absent confidence as "uncertain",
/// which is exactly right for a turn whose confidence could not be computed.
fn normalize_confidence(value: f32) -> Option<f32> {
    value
        .is_finite()
        .then_some(value)
        .filter(|c| (0.0..=1.0).contains(c))
}

/// Only output (loopback) tracks are diarized: remote participants. The input
/// (microphone) track is the local user, and after AEC should contain only
/// them, so running the clustering model on it would waste time and risks
/// splitting one person into spurious "speakers" (see `DiarizationService`'s
/// module doc and docs/diarization.md). Pure and separately tested because
/// the rest of `run_worker` requires real native models to exercise.
fn select_diarizable_tracks(tracks: Vec<(Track, PathBuf)>) -> (Vec<(Track, PathBuf)>, Vec<String>) {
    let mut warnings = Vec::new();
    let output_tracks: Vec<_> = tracks
        .into_iter()
        .filter(|(track, _)| track.direction == "output")
        .collect();
    if output_tracks.is_empty() {
        warnings.push(
            "No output (loopback) track was available for speaker identification.".to_string(),
        );
    }
    (output_tracks, warnings)
}

/// `pub(crate)` (rather than private) solely so the ignored, env-gated real-model
/// verification test in `diarization_real_tests.rs` can exercise the exact
/// native configuration `run_worker` uses, without needing a full recording
/// database and managed-model directory layout.
pub(crate) fn create_diarizer(
    segmentation_model: &Path,
    embedding_model: &Path,
) -> Result<OfflineSpeakerDiarization, String> {
    let config = OfflineSpeakerDiarizationConfig {
        segmentation: OfflineSpeakerSegmentationModelConfig {
            pyannote: OfflineSpeakerSegmentationPyannoteModelConfig {
                model: Some(segmentation_model.to_string_lossy().into_owned()),
                window_shift_ratio: 0.1,
            },
            num_threads: 2,
            debug: false,
            provider: Some("cpu".into()),
        },
        embedding: SpeakerEmbeddingExtractorConfig {
            model: Some(embedding_model.to_string_lossy().into_owned()),
            num_threads: 2,
            debug: false,
            provider: Some("cpu".into()),
        },
        clustering: FastClusteringConfig {
            num_clusters: -1,
            // 0.5 over-split real meetings (a two-person call produced 60+
            // clusters); a looser distance threshold merges one voice's
            // natural variation back together.
            threshold: 0.75,
            compute_confidence: true,
        },
        ..Default::default()
    };
    OfflineSpeakerDiarization::create(&config)
        .ok_or_else(|| "Could not initialize local diarization models.".into())
}

fn install_parent_liveness_monitor() {
    thread::spawn(|| {
        let mut stdin = std::io::stdin();
        let mut byte = [0u8; 1];
        let _ = stdin.read(&mut byte);
        std::process::exit(CHILD_EXIT_PARENT_GONE);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recording() -> crate::recording::Recording {
        crate::recording::Recording {
            recording_id: Uuid::new_v4().to_string(),
            started_at: 0,
            ended_at: Some(0),
            duration_ms: 0,
            status: "complete".into(),
            tracks: vec![crate::recording::Track {
                source_id: "track-a".into(),
                name: "Track A".into(),
                direction: "input".into(),
                sample_rate: 16_000,
                channels: 1,
                file_path: "unused.wav".into(),
                frames_written: 0,
                dropped_samples: 0,
                error: None,
            }],
            error: None,
            meeting_title: None,
            storage_path: None,
            library_root: None,
            auto_transcribe: false,
            transcription_status: "idle".into(),
            appflowy_status: "idle".into(),
        }
    }

    #[test]
    fn minor_clusters_are_merged_into_the_nearest_major_speaker() {
        let turn = |start_ms, end_ms, speaker| SpeakerTurn {
            source_id: "a".into(),
            start_ms,
            end_ms,
            speaker,
            confidence: None,
        };
        let mut turns = vec![
            turn(0, 100_000, 1),
            turn(100_000, 102_000, 7),
            turn(102_000, 200_000, 2),
            turn(250_000, 252_000, 9),
        ];
        merge_minor_speakers(&mut turns);
        let speakers: Vec<u32> = turns.iter().map(|t| t.speaker).collect();
        assert_eq!(speakers, vec![1, 1, 2, 2]);
    }

    #[test]
    fn accepts_only_lowercase_sha256_identities() {
        assert!(valid_sha256(&"a".repeat(64)));
        assert!(!valid_sha256(&"A".repeat(64)));
        assert!(!valid_sha256("bad"));
    }

    #[test]
    fn worker_output_cannot_introduce_an_unknown_source() {
        let recording = recording();
        let request = DiarizationRequest {
            recording: recording.clone(),
            recordings_root: PathBuf::from("unused"),
            extra_library_roots: Vec::new(),
            segmentation_model: PathBuf::from("segment.onnx"),
            embedding_model: PathBuf::from("embed.onnx"),
            segmentation_hash: "a".repeat(64),
            embedding_hash: "b".repeat(64),
        };
        let output = DiarizationOutput {
            recording_id: recording.recording_id,
            turns: vec![SpeakerTurn {
                source_id: "forged".into(),
                start_ms: 0,
                end_ms: 10,
                speaker: 0,
                confidence: Some(0.5),
            }],
            warnings: vec![],
        };
        assert!(validate_output(output, &request).is_err());
    }

    #[test]
    fn worker_output_rejects_non_finite_confidence() {
        let recording = recording();
        let request = DiarizationRequest {
            recording: recording.clone(),
            recordings_root: PathBuf::from("unused"),
            extra_library_roots: Vec::new(),
            segmentation_model: PathBuf::from("segment.onnx"),
            embedding_model: PathBuf::from("embed.onnx"),
            segmentation_hash: "a".repeat(64),
            embedding_hash: "b".repeat(64),
        };
        let output = DiarizationOutput {
            recording_id: recording.recording_id,
            turns: vec![SpeakerTurn {
                source_id: "track-a".into(),
                start_ms: 0,
                end_ms: 10,
                speaker: 0,
                confidence: Some(f32::NAN),
            }],
            warnings: vec![],
        };
        assert!(validate_output(output, &request).is_err());
    }

    #[test]
    fn worker_output_rejects_out_of_range_confidence() {
        let recording = recording();
        let request = DiarizationRequest {
            recording: recording.clone(),
            recordings_root: PathBuf::from("unused"),
            extra_library_roots: Vec::new(),
            segmentation_model: PathBuf::from("segment.onnx"),
            embedding_model: PathBuf::from("embed.onnx"),
            segmentation_hash: "a".repeat(64),
            embedding_hash: "b".repeat(64),
        };
        let output = DiarizationOutput {
            recording_id: recording.recording_id,
            turns: vec![SpeakerTurn {
                source_id: "track-a".into(),
                start_ms: 0,
                end_ms: 10,
                speaker: 0,
                confidence: Some(1.1),
            }],
            warnings: vec![],
        };
        assert!(validate_output(output, &request).is_err());
    }

    #[test]
    fn normalize_confidence_rejects_the_observed_sentinel_and_nan() {
        assert_eq!(normalize_confidence(-2.0), None);
        assert_eq!(normalize_confidence(f32::NAN), None);
        assert_eq!(normalize_confidence(1.5), None);
        assert_eq!(normalize_confidence(0.0), Some(0.0));
        assert_eq!(normalize_confidence(0.83), Some(0.83));
        assert_eq!(normalize_confidence(1.0), Some(1.0));
    }
    fn track(source_id: &str, direction: &str) -> Track {
        Track {
            source_id: source_id.into(),
            name: source_id.into(),
            direction: direction.into(),
            sample_rate: 16_000,
            channels: 1,
            file_path: "unused.wav".into(),
            frames_written: 0,
            dropped_samples: 0,
            error: None,
        }
    }
    #[test]
    fn only_output_tracks_are_selected_for_diarization() {
        let tracks = vec![
            (track("mic", "input"), PathBuf::from("mic.wav")),
            (track("loopback", "output"), PathBuf::from("loopback.wav")),
        ];
        let (selected, warnings) = select_diarizable_tracks(tracks);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].0.source_id, "loopback");
        assert!(warnings.is_empty());
    }
    #[test]
    fn missing_output_track_warns_and_selects_nothing() {
        let tracks = vec![(track("mic", "input"), PathBuf::from("mic.wav"))];
        let (selected, warnings) = select_diarizable_tracks(tracks);
        assert!(selected.is_empty());
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("No output"));
    }
}
