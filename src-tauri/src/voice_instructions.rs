//! Continuous dictation with spoken edits. One worker consumes segments in
//! capture order while the microphone keeps running; only the final result is
//! handed to the normal History / hook / clipboard pipeline.

mod capture;
mod worker;

pub(crate) use worker::VoiceOutput;

use self::capture::{Capture, Part};
use crate::cloud_stt::{codex_auth::CodexAuthManager, codex_edit};
use crate::managers::{audio::AudioRecordingManager, transcription::TranscriptionManager};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::Instant;
use tauri::{AppHandle, Manager};
use tokio::sync::mpsc::{self, UnboundedSender};

#[derive(Default)]
pub(crate) struct VoiceInstructions {
    session: Mutex<Option<Session>>,
}

struct Session {
    capture: Capture,
    sender: UnboundedSender<Part>,
    worker: Worker,
}

pub(crate) struct PendingVoiceOutput {
    pub samples: Vec<f32>,
    worker: Worker,
}

impl PendingVoiceOutput {
    pub async fn complete(self) -> Result<Option<VoiceOutput>, String> {
        self.worker.complete().await
    }
}

impl VoiceInstructions {
    pub fn start(&self, app: &AppHandle, model_id: String) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let tm = Arc::clone(&app.state::<Arc<TranscriptionManager>>());
        let rm = Arc::clone(&app.state::<Arc<AudioRecordingManager>>());
        let auth = Arc::clone(&app.state::<Arc<CodexAuthManager>>());
        let generation = rm.cancel_generation();
        let cancellation = Arc::new(AtomicBool::new(false));
        let provider = SessionProvider {
            tm,
            rm,
            auth,
            model_id,
            generation,
            cancellation: Arc::clone(&cancellation),
        };
        let result = tauri::async_runtime::spawn(worker::run(receiver, provider));
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = Some(Session {
            capture: Capture::default(),
            sender,
            worker: Worker {
                result,
                cancellation,
            },
        });
    }

    /// Returns true when the voice session consumed the frame. Whole-take live
    /// decoding must not also receive these frames, which include instructions.
    pub fn feed(&self, frame: &[f32], at: Instant) -> bool {
        let mut guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
        let Some(session) = guard.as_mut() else {
            return false;
        };
        session.capture.feed(frame, at);
        true
    }

    pub fn begin_instruction(&self, at: Instant) -> bool {
        let mut guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
        let Some(session) = guard.as_mut() else {
            return false;
        };
        if let Some(part) = session.capture.begin_instruction(at) {
            let _ = session.sender.send(part);
        }
        true
    }

    pub fn finish_instruction(&self, at: Instant) -> bool {
        let mut guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
        let Some(session) = guard.as_mut() else {
            return false;
        };
        if let Some(part) = session.capture.finish_instruction(at) {
            let _ = session.sender.send(part);
        }
        true
    }

    /// Called after microphone delivery has drained, so the final dictated
    /// frame is included. Closing the queue asks the worker to assemble once.
    pub fn finish(&self) -> Option<PendingVoiceOutput> {
        let session = self
            .session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()?;
        let (samples, last) = session.capture.finish();
        if let Some(part) = last {
            let _ = session.sender.send(part);
        }
        drop(session.sender);
        Some(PendingVoiceOutput {
            samples,
            worker: session.worker,
        })
    }

    /// Cancellation is also observed by the worker through the recording
    /// generation, including while a network operation is in flight.
    pub fn cancel(&self) {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }

    pub fn is_active(&self) -> bool {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }
}

/// Owning this handle keeps a session alive. Dropping it cancels queued/HTTP
/// work even when no explicit user cancellation bumped the microphone epoch.
/// Local native inference is allowed to drain through its provider contract.
struct Worker {
    result: tauri::async_runtime::JoinHandle<Result<Option<VoiceOutput>, String>>,
    cancellation: Arc<AtomicBool>,
}

impl Worker {
    async fn complete(mut self) -> Result<Option<VoiceOutput>, String> {
        (&mut self.result)
            .await
            .map_err(|error| format!("Voice instruction worker failed: {error}"))?
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.cancellation.store(true, Ordering::Release);
    }
}

struct SessionProvider {
    tm: Arc<TranscriptionManager>,
    rm: Arc<AudioRecordingManager>,
    auth: Arc<CodexAuthManager>,
    model_id: String,
    generation: u64,
    cancellation: Arc<AtomicBool>,
}

impl worker::Provider for SessionProvider {
    async fn transcribe(&self, samples: Vec<f32>) -> Result<Option<String>, String> {
        self.tm
            .transcribe_audio(
                worker::pad_short_segment(samples),
                &self.model_id,
                false,
                || self.is_cancelled(),
            )
            .await
    }

    async fn edit(&self, text: String, instruction: String) -> Result<String, String> {
        codex_edit::edit_text(&self.auth, &text, &instruction).await
    }

    fn is_cancelled(&self) -> bool {
        self.cancellation.load(Ordering::Acquire) || self.rm.was_cancelled_since(self.generation)
    }
}
