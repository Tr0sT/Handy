//! Ordered segment processing, independent of devices and the application UI.

use super::capture::Part;
use crate::transcription_pipeline::complete_unless_cancelled;
use log::warn;
use std::future::Future;
use tokio::sync::mpsc::UnboundedReceiver;

/// Match the recorder's existing short-take padding for each independent STT
/// request. Keep this out of Capture so History preserves the original PCM.
pub(super) fn pad_short_segment(mut samples: Vec<f32>) -> Vec<f32> {
    let sample_rate = crate::audio_toolkit::constants::WHISPER_SAMPLE_RATE as usize;
    if !samples.is_empty() && samples.len() < sample_rate {
        samples.resize(sample_rate * 5 / 4, 0.0);
    }
    samples
}

pub(super) trait Provider: Send + Sync {
    /// Local inference must drain its engine before returning cancellation.
    fn transcribe(
        &self,
        samples: Vec<f32>,
    ) -> impl Future<Output = Result<Option<String>, String>> + Send;

    fn edit(
        &self,
        text: String,
        instruction: String,
    ) -> impl Future<Output = Result<String, String>> + Send;

    fn is_cancelled(&self) -> bool;
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct VoiceOutput {
    pub raw_text: String,
    pub text: String,
    pub edited: bool,
    pub edit_failed: bool,
}

impl VoiceOutput {
    pub fn plain(text: String) -> Self {
        Self {
            raw_text: text.clone(),
            text,
            edited: false,
            edit_failed: false,
        }
    }
}

#[derive(Default)]
struct Transcript {
    fragments: Vec<VoiceOutput>,
    edit_failed: bool,
}

impl Transcript {
    fn previous(&mut self) -> Option<&mut VoiceOutput> {
        // A second hold after silence still edits the last spoken fragment.
        self.fragments
            .iter_mut()
            .rev()
            .find(|f| !f.raw_text.trim().is_empty())
    }

    fn finish(self) -> VoiceOutput {
        let join = |edited: bool| {
            let mut result = String::new();
            let mut previous_multiline = false;
            for fragment in &self.fragments {
                let text = if edited {
                    &fragment.text
                } else {
                    &fragment.raw_text
                };
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let multiline = text.contains('\n');
                if !result.is_empty() {
                    result.push_str(if previous_multiline || multiline {
                        "\n\n"
                    } else {
                        " "
                    });
                }
                result.push_str(trimmed);
                previous_multiline = multiline;
            }
            result
        };
        VoiceOutput {
            raw_text: join(false),
            text: join(true),
            edited: self.fragments.iter().any(|f| f.edited),
            edit_failed: self.edit_failed,
        }
    }
}

pub(super) async fn run<P: Provider>(
    mut receiver: UnboundedReceiver<Part>,
    provider: P,
) -> Result<Option<VoiceOutput>, String> {
    let cancelled = || provider.is_cancelled();
    let mut transcript = Transcript::default();
    let mut transcription_error = None;
    loop {
        let Some(part) = complete_unless_cancelled(receiver.recv(), cancelled).await else {
            return Ok(None);
        };
        let Some(part) = part else { break };
        // A lost dictated fragment makes the whole result unsafe to paste.
        // Drain the capture queue, but do not spend more requests or apply its
        // following instruction to an unrelated earlier fragment.
        if transcription_error.is_some() {
            continue;
        }
        let (instruction, samples) = match part {
            Part::Dictation(samples) => (false, samples),
            Part::Instruction(samples) => (true, samples),
        };
        // Do not upload empty/digitally silent segments or ask the model to
        // invent speech for them. Real silence/no speech may also yield "".
        if samples.is_empty() || samples.iter().all(|sample| *sample == 0.0) {
            continue;
        }
        if instruction && transcript.previous().is_none() {
            continue;
        }
        // Do not wrap local inference in a dropping timeout: the provider owns
        // draining its engine. Cloud providers may drop in-flight HTTP on cancel.
        let text = provider.transcribe(samples).await;
        if cancelled() {
            return Ok(None);
        }
        let text = match text {
            Ok(Some(text)) => text,
            Ok(None) => return Ok(None),
            Err(error) if instruction => {
                warn!("Could not transcribe voice instruction: {error}");
                transcript.edit_failed = true;
                continue;
            }
            Err(error) => {
                transcription_error = Some(error);
                continue;
            }
        };
        if !instruction {
            transcript.fragments.push(VoiceOutput::plain(text));
            continue;
        }
        if text.trim().is_empty() {
            continue;
        }
        let Some(previous) = transcript.previous() else {
            continue;
        };
        match complete_unless_cancelled(provider.edit(previous.text.clone(), text), cancelled).await
        {
            Some(Ok(edited)) => {
                previous.text = edited;
                previous.edited = true;
            }
            Some(Err(error)) => {
                warn!("Could not apply voice instruction: {error}");
                transcript.edit_failed = true;
            }
            None => return Ok(None),
        }
    }
    if cancelled() {
        return Ok(None);
    }
    if let Some(error) = transcription_error {
        return Err(error);
    }
    Ok(Some(transcript.finish()))
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
