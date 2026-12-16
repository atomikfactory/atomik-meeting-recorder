//! Speaker-embedding inference in an owned helper process.
//!
//! sherpa-onnx is C++. When it throws, the exception crosses the FFI boundary
//! into Rust, which cannot unwind it and aborts the whole process
//! (`__rust_foreign_exception`); `catch_unwind` cannot stop that. Voice
//! recognition used to run the embedding model inside the Tauri process, so a
//! single bad recording aborted the app on every launch while its speaker job
//! was retried. As with diarization (`diarization_engine.rs`), native
//! inference now runs only in a same-executable child: if it dies, the call
//! fails with an error and the app keeps running.
//!
//! Wire protocol (all integers little-endian):
//! - parent -> child, per request: `u32 n`, then `n` `f32` samples (16 kHz mono).
//! - child -> parent, once after loading the model and once per request:
//!   `u8 tag` (0 = ok, 1 = error), `u32 n`, then `n` `f32` (ok) or `n` UTF-8
//!   bytes (error). The ready frame is an ok frame with `n = 0`.
//!
//! The child exits when its stdin reaches EOF, so it never outlives the parent.

use crate::voice_profiles::{EmbeddingExtractor, SherpaEmbeddingExtractor};
use std::{
    io::{self, BufReader, BufWriter, Read, Write},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        mpsc::{self, Receiver, RecvTimeoutError},
        Mutex,
    },
    thread,
    time::Duration,
};

pub const WORKER_ARG: &str = "--embedding-worker";

const LOAD_TIMEOUT: Duration = Duration::from_secs(120);
const CALL_TIMEOUT: Duration = Duration::from_secs(120);
/// Upper bound on one request: 3 h of 16 kHz audio, matching the longest
/// recording the diarizer accepts. Guards the child against a corrupt length.
const MAX_REQUEST_SAMPLES: u32 = 3 * 60 * 60 * 16_000;
/// Upper bound on one response (an embedding vector or an error message).
const MAX_RESPONSE_LEN: u32 = 1 << 20;

const TAG_OK: u8 = 0;
const TAG_ERR: u8 = 1;

const WORKER_DIED: &str = "The voice recognition worker stopped unexpectedly.";

enum Response {
    Embedding(Vec<f32>),
    Error(String),
    Died,
}

struct Worker {
    child: Child,
    stdin: BufWriter<ChildStdin>,
    responses: Receiver<Response>,
}

impl Worker {
    fn kill(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Parent-side extractor: same trait as the in-process one, so every caller
/// is unchanged, but the native model lives in a child process.
pub struct WorkerEmbeddingExtractor {
    model_hash: String,
    worker: Mutex<Option<Worker>>,
}

impl WorkerEmbeddingExtractor {
    pub fn create(model_path: &Path, model_hash: &str) -> Result<Self, String> {
        let executable = std::env::current_exe()
            .map_err(|e| format!("Could not locate the voice recognition worker: {e}"))?;
        let mut command = Command::new(executable);
        command
            .arg(WORKER_ARG)
            .arg(model_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = command
            .spawn()
            .map_err(|e| format!("Could not start the voice recognition worker: {e}"))?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Could not connect to the voice recognition worker.".into());
        };
        let (tx, responses) = mpsc::channel();
        thread::Builder::new()
            .name("embedding-worker-reader".into())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                loop {
                    let response = match read_response(&mut reader) {
                        Ok(r) => r,
                        Err(_) => Response::Died,
                    };
                    let died = matches!(response, Response::Died);
                    if tx.send(response).is_err() || died {
                        break;
                    }
                }
            })
            .map_err(|e| format!("Could not start the voice recognition worker: {e}"))?;
        let worker = Worker {
            child,
            stdin: BufWriter::new(stdin),
            responses,
        };
        match worker.responses.recv_timeout(LOAD_TIMEOUT) {
            Ok(Response::Embedding(_)) => Ok(Self {
                model_hash: model_hash.to_string(),
                worker: Mutex::new(Some(worker)),
            }),
            Ok(Response::Error(message)) => {
                worker.kill();
                Err(message)
            }
            Ok(Response::Died) | Err(_) => {
                worker.kill();
                Err("Could not initialize the local voice embedding model.".into())
            }
        }
    }
}

impl EmbeddingExtractor for WorkerEmbeddingExtractor {
    fn model_hash(&self) -> String {
        self.model_hash.clone()
    }

    fn extract(&self, samples: &[f32]) -> Result<Vec<f32>, String> {
        if samples.len() > MAX_REQUEST_SAMPLES as usize {
            return Err("Too much audio for one voice embedding.".into());
        }
        let mut guard = self
            .worker
            .lock()
            .map_err(|_| "Voice recognition worker lock failed.".to_string())?;
        let Some(worker) = guard.as_mut() else {
            return Err(WORKER_DIED.into());
        };
        let sent = write_request(&mut worker.stdin, samples);
        let response = match sent {
            Ok(()) => match worker.responses.recv_timeout(CALL_TIMEOUT) {
                Ok(r) => r,
                Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => {
                    Response::Died
                }
            },
            Err(_) => Response::Died,
        };
        match response {
            Response::Embedding(v) => Ok(v),
            Response::Error(message) => Err(message),
            Response::Died => {
                if let Some(worker) = guard.take() {
                    worker.kill();
                }
                Err(WORKER_DIED.into())
            }
        }
    }
}

impl Drop for WorkerEmbeddingExtractor {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.worker.lock() {
            if let Some(worker) = guard.take() {
                // Closing stdin asks the child to exit; kill covers a hung one.
                let Worker {
                    mut child, stdin, ..
                } = worker;
                drop(stdin);
                for _ in 0..20 {
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

/// Child entry point (`meeting-recorder --embedding-worker <model>`).
/// Returns the process exit code.
pub fn run_worker(model_path: &Path) -> i32 {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut input = BufReader::new(stdin.lock());
    let mut output = BufWriter::new(stdout.lock());
    let extractor = match SherpaEmbeddingExtractor::create(model_path, "") {
        Ok(e) => e,
        Err(message) => {
            let _ = write_error(&mut output, &message);
            return 1;
        }
    };
    if write_embedding(&mut output, &[]).is_err() {
        return 1;
    }
    loop {
        let samples = match read_request(&mut input) {
            Ok(Some(samples)) => samples,
            Ok(None) => return 0, // parent closed stdin
            Err(_) => return 1,
        };
        let written = match extractor.extract(&samples) {
            Ok(embedding) => write_embedding(&mut output, &embedding),
            Err(message) => write_error(&mut output, &message),
        };
        if written.is_err() {
            return 1;
        }
    }
}

fn write_request(w: &mut impl Write, samples: &[f32]) -> io::Result<()> {
    w.write_all(&(samples.len() as u32).to_le_bytes())?;
    for s in samples {
        w.write_all(&s.to_le_bytes())?;
    }
    w.flush()
}

/// `Ok(None)` on a clean EOF before a new request starts.
fn read_request(r: &mut impl Read) -> io::Result<Option<Vec<f32>>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let n = u32::from_le_bytes(len);
    if n > MAX_REQUEST_SAMPLES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "request too large",
        ));
    }
    read_f32s(r, n as usize).map(Some)
}

fn write_embedding(w: &mut impl Write, embedding: &[f32]) -> io::Result<()> {
    w.write_all(&[TAG_OK])?;
    w.write_all(&(embedding.len() as u32).to_le_bytes())?;
    for v in embedding {
        w.write_all(&v.to_le_bytes())?;
    }
    w.flush()
}

fn write_error(w: &mut impl Write, message: &str) -> io::Result<()> {
    let bytes = message.as_bytes();
    let bytes = &bytes[..bytes.len().min(MAX_RESPONSE_LEN as usize)];
    w.write_all(&[TAG_ERR])?;
    w.write_all(&(bytes.len() as u32).to_le_bytes())?;
    w.write_all(bytes)?;
    w.flush()
}

fn read_response(r: &mut impl Read) -> io::Result<Response> {
    let mut header = [0u8; 5];
    r.read_exact(&mut header)?;
    let n = u32::from_le_bytes([header[1], header[2], header[3], header[4]]);
    if n > MAX_RESPONSE_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "response too large",
        ));
    }
    match header[0] {
        TAG_OK => Ok(Response::Embedding(read_f32s(r, n as usize)?)),
        TAG_ERR => {
            let mut bytes = vec![0u8; n as usize];
            r.read_exact(&mut bytes)?;
            Ok(Response::Error(
                String::from_utf8_lossy(&bytes).into_owned(),
            ))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unknown response tag",
        )),
    }
}

fn read_f32s(r: &mut impl Read, n: usize) -> io::Result<Vec<f32>> {
    let mut bytes = vec![0u8; n * 4];
    r.read_exact(&mut bytes)?;
    Ok(bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes(*c))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_round_trips_and_eof_is_clean() {
        let mut buf = Vec::new();
        write_request(&mut buf, &[0.5, -1.25, 3.0]).unwrap();
        let mut r = buf.as_slice();
        assert_eq!(read_request(&mut r).unwrap(), Some(vec![0.5, -1.25, 3.0]));
        assert_eq!(read_request(&mut r).unwrap(), None);
    }

    #[test]
    fn oversized_request_is_rejected() {
        let buf = (MAX_REQUEST_SAMPLES + 1).to_le_bytes();
        assert!(read_request(&mut buf.as_slice()).is_err());
    }

    #[test]
    fn responses_round_trip() {
        let mut buf = Vec::new();
        write_embedding(&mut buf, &[1.0, 2.0]).unwrap();
        write_error(&mut buf, "Not enough audio").unwrap();
        let mut r = buf.as_slice();
        assert!(
            matches!(read_response(&mut r).unwrap(), Response::Embedding(v) if v == vec![1.0, 2.0])
        );
        assert!(
            matches!(read_response(&mut r).unwrap(), Response::Error(m) if m == "Not enough audio")
        );
        // A truncated stream (child died mid-write) is an error, not a value.
        assert!(read_response(&mut r).is_err());
    }

    #[test]
    fn truncated_response_is_an_error() {
        let mut buf = Vec::new();
        write_embedding(&mut buf, &[1.0, 2.0, 3.0]).unwrap();
        buf.truncate(buf.len() - 2);
        assert!(read_response(&mut buf.as_slice()).is_err());
    }
}
