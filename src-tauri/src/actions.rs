#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use crate::apple_intelligence;
use crate::audio_feedback::{play_feedback_sound, play_feedback_sound_blocking, SoundType};
use crate::audio_toolkit::VadPolicy;
use crate::managers::audio::{recording_notice_code, AudioRecordingManager};
use crate::managers::history::HistoryManager;
use crate::managers::model::{ModelManager, CODEX_LOCAL_MODEL_ID};
use crate::managers::transcription::policy::{live_decode, LiveDecode, ModelTraits};
use crate::managers::transcription::StreamWorkKind;
use crate::managers::transcription::TranscriptionManager;
use crate::notices::{self, Notice, NoticeCode, NoticeSource};
use crate::settings::{
    get_settings, AppSettings, OverlayStyle, ShortcutActivation, APPLE_INTELLIGENCE_PROVIDER_ID,
};
use crate::shortcut;
use crate::transcription_pipeline::{complete_unless_cancelled, persist_then_transcribe};
use crate::tray::{set_tray_state, TrayIconState};
use crate::utils::{
    self, show_processing_overlay, show_recording_overlay, show_transcribing_overlay,
};
use crate::voice_instructions::VoiceOutput;
use crate::TranscriptionCoordinator;
use log::{debug, error, warn};
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use specta::Type;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};
use tauri_specta::Event;

/// How a dictation ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "lowercase")]
pub enum TranscriptionOutcome {
    /// The text was typed.
    Typed,
    /// Nothing was heard, so nothing was typed.
    Empty,
    /// The microphone sent only digital silence (e.g. muted).
    Silent,
    /// Transcribing or pasting failed.
    Failed,
}

/// Emitted when a dictation finishes (not on cancel); onboarding uses it to measure speed.
#[derive(Clone, Debug, Serialize, Deserialize, Type, tauri_specta::Event)]
pub struct TranscriptionCompleteEvent {
    pub outcome: TranscriptionOutcome,
    pub audio_seconds: f64,
    pub wait_seconds: f64,
}

fn emit_transcription_complete(
    app: &AppHandle,
    outcome: TranscriptionOutcome,
    sample_count: usize,
    stop_time: Instant,
) {
    let event = TranscriptionCompleteEvent {
        outcome,
        audio_seconds: sample_count as f64
            / crate::audio_toolkit::constants::WHISPER_SAMPLE_RATE as f64,
        wait_seconds: stop_time.elapsed().as_secs_f64(),
    };
    if let Err(e) = event.emit(app) {
        warn!("Failed to emit transcription complete: {e}");
    }
}

/// Nothing to type: `Silent` if the microphone sent only zeros, else `Empty`.
fn empty_outcome(input_silent: bool) -> TranscriptionOutcome {
    if input_silent {
        TranscriptionOutcome::Silent
    } else {
        TranscriptionOutcome::Empty
    }
}

/// Ends a dictation that has nothing to type. A microphone that sent only
/// digital silence (muted, or the wrong default device) gets a notice, so it
/// doesn't look like the model missed the speech (#1899).
fn finish_without_text(
    app: &AppHandle,
    input_silent: bool,
    sample_count: usize,
    stop_time: Instant,
) {
    if input_silent {
        warn!("The microphone sent only digital silence; nothing was transcribed");
        notices::raise(
            app,
            Notice::new(NoticeCode::MicrophoneSilent, NoticeSource::Dictation),
        );
    } else {
        utils::hide_recording_overlay(app);
    }
    set_tray_state(app, TrayIconState::Idle);
    emit_transcription_complete(app, empty_outcome(input_silent), sample_count, stop_time);
}

/// Deadline for the whole post-processing step, retries included. The HTTP
/// client only bounds connecting, so an endpoint that accepts the request and
/// never answers would otherwise hold the dictation until a proxy gives up.
const POST_PROCESS_TIMEOUT: Duration = Duration::from_secs(60);

/// Bumped per recording session, so a late paste from an earlier session
/// doesn't reset the tray or hide the overlay of a newer one.
static RECORDING_SESSION: AtomicU64 = AtomicU64::new(0);

/// Drop guard that finishes the transcription pipeline, including immediate
/// model unloading on early exits.
struct FinishGuard {
    app: AppHandle,
    transcription: Arc<TranscriptionManager>,
    preserve_overlay: bool,
}
impl Drop for FinishGuard {
    fn drop(&mut self) {
        // Also dispose of a segmented take if capture/persistence failed before
        // it could be handed to the normal completion pipeline.
        self.app
            .state::<Arc<AudioRecordingManager>>()
            .voice_instructions()
            .cancel();
        self.transcription
            .maybe_unload_immediately("transcription session");
        shortcut::unregister_cancel_shortcut(&self.app);
        if !self.preserve_overlay {
            utils::hide_recording_overlay(&self.app);
        }
        set_tray_state(&self.app, TrayIconState::Idle);
        if let Some(c) = self.app.try_state::<TranscriptionCoordinator>() {
            c.notify_processing_finished();
        }
        // The pipeline just freed its large transient buffers (captured PCM,
        // WAV copy, engine scratch); hand the cached pages back to the OS so
        // they don't sit in malloc arenas until they get swapped out (#1792).
        crate::memory::trim_freed_memory();
    }
}

// Shortcut Action Trait
pub trait ShortcutAction: Send + Sync {
    fn start(&self, app: &AppHandle, binding_id: &str, shortcut_str: &str);
    fn stop(&self, app: &AppHandle, binding_id: &str, shortcut_str: &str);
}

// Transcribe Action
struct TranscribeAction {
    post_process: bool,
}

/// A provisional second press is the audio boundary even before it has been
/// classified as a hold. A short stop tap discards the tentative command audio.
pub(crate) fn begin_voice_instruction(app: &AppHandle, at: Instant) {
    if app
        .state::<Arc<AudioRecordingManager>>()
        .voice_instructions()
        .set_instruction(at, true)
    {
        let _ = app.emit("voice-instruction-state", true);
    }
}

/// The original key-up timestamp excludes speech captured during release grace
/// from the command and keeps it as the beginning of the next dictated fragment.
pub(crate) fn finish_voice_instruction(app: &AppHandle, at: Instant) {
    if app
        .state::<Arc<AudioRecordingManager>>()
        .voice_instructions()
        .set_instruction(at, false)
    {
        let _ = app.emit("voice-instruction-state", false);
    }
}

/// Field name for structured output JSON schema
const TRANSCRIPTION_FIELD: &str = "transcription";

/// Strip invisible Unicode characters that some LLMs may insert
fn strip_invisible_chars(s: &str) -> String {
    s.replace(['\u{200B}', '\u{200C}', '\u{200D}', '\u{FEFF}'], "")
}

/// Strip a leading `<think>...</think>` block. Some endpoints can't disable
/// reasoning, and some local servers put the reasoning text into `content`
/// instead of a separate field — without this the user would get the model's
/// chain of thought pasted along with the cleaned transcription.
fn strip_think_block(s: &str) -> &str {
    if let Some(rest) = s.trim_start().strip_prefix("<think>") {
        if let Some(end) = rest.find("</think>") {
            return rest[end + "</think>".len()..].trim_start();
        }
    }
    s
}

/// Build a system prompt from the user's prompt template.
/// Removes `${output}` placeholder since the transcription is sent as the user message.
fn build_system_prompt(prompt_template: &str) -> String {
    prompt_template.replace("${output}", "").trim().to_string()
}

/// Returns `true` when a transcription has no meaningful content to
/// post-process (empty or whitespace-only). Used to skip the post-processing
/// LLM call when nothing was actually transcribed, which would otherwise make
/// the model reply with an error message such as "you need to provide the
/// transcription".
fn is_blank_transcription(transcription: &str) -> bool {
    transcription.trim().is_empty()
}

fn non_blank_post_processed_text(text: String) -> Option<String> {
    if is_blank_transcription(&text) {
        warn!(
            "Post-processing returned an empty response. Falling back to original transcription."
        );
        None
    } else {
        Some(text)
    }
}

fn should_use_streaming_overlay(style: OverlayStyle, is_streaming: bool) -> bool {
    style == OverlayStyle::Live && is_streaming
}

/// Virtual providers do not have a downloadable file, even while their
/// background selection is completing. Local models still use the upstream
/// missing-file guard before the microphone is opened.
fn needs_local_recording_model(is_loaded: bool, is_cloud: bool) -> bool {
    !is_loaded && !is_cloud
}

/// What became of a transcription's post-processing.
#[derive(Debug, PartialEq, Eq)]
enum PostProcessOutcome {
    Skipped,
    Done(String),
    Failed,
}

async fn post_process_transcription(
    settings: &AppSettings,
    transcription: &str,
) -> PostProcessOutcome {
    if is_blank_transcription(transcription) {
        debug!("Post-processing skipped because the transcription is empty");
        return PostProcessOutcome::Skipped;
    }

    let provider = match settings.active_post_process_provider().cloned() {
        Some(provider) => provider,
        None => {
            debug!("Post-processing enabled but no provider is selected");
            return PostProcessOutcome::Failed;
        }
    };

    let model = settings
        .post_process_models
        .get(&provider.id)
        .cloned()
        .unwrap_or_default();

    if model.trim().is_empty() {
        debug!(
            "Post-processing skipped because provider '{}' has no model configured",
            provider.id
        );
        return PostProcessOutcome::Failed;
    }

    let selected_prompt_id = match &settings.post_process_selected_prompt_id {
        Some(id) => id.clone(),
        None => {
            debug!("Post-processing skipped because no prompt is selected");
            return PostProcessOutcome::Failed;
        }
    };

    let prompt = match settings
        .post_process_prompts
        .iter()
        .find(|prompt| prompt.id == selected_prompt_id)
    {
        Some(prompt) => prompt.prompt.clone(),
        None => {
            debug!(
                "Post-processing skipped because prompt '{}' was not found",
                selected_prompt_id
            );
            return PostProcessOutcome::Failed;
        }
    };

    if prompt.trim().is_empty() {
        debug!("Post-processing skipped because the selected prompt is empty");
        return PostProcessOutcome::Failed;
    }

    debug!(
        "Starting LLM post-processing with provider '{}' (model: {})",
        provider.id, model
    );

    let api_key = settings
        .post_process_api_keys
        .get(&provider.id)
        .cloned()
        .unwrap_or_default();

    // Ask these providers to skip reasoning/thinking — post-processing rarely
    // benefits from it and it adds seconds of latency. llm_client picks the
    // field the endpoint understands and retries without it if rejected.
    let disable_reasoning = matches!(provider.id.as_str(), "custom" | "openrouter");

    if provider.supports_structured_output {
        debug!("Using structured outputs for provider '{}'", provider.id);

        let system_prompt = build_system_prompt(&prompt);
        let user_content = transcription.to_string();

        // Handle Apple Intelligence separately since it uses native Swift APIs
        if provider.id == APPLE_INTELLIGENCE_PROVIDER_ID {
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            {
                if !apple_intelligence::check_apple_intelligence_availability() {
                    debug!(
                        "Apple Intelligence selected but not currently available on this device"
                    );
                    return PostProcessOutcome::Failed;
                }

                let token_limit = model.trim().parse::<i32>().unwrap_or(0);
                return match apple_intelligence::process_text_with_system_prompt(
                    &system_prompt,
                    &user_content,
                    token_limit,
                ) {
                    Ok(result) => {
                        if result.trim().is_empty() {
                            debug!("Apple Intelligence returned an empty response");
                            PostProcessOutcome::Failed
                        } else {
                            let result = strip_invisible_chars(&result);
                            debug!(
                                "Apple Intelligence post-processing succeeded. Output length: {} chars",
                                result.len()
                            );
                            PostProcessOutcome::Done(result)
                        }
                    }
                    Err(err) => {
                        error!("Apple Intelligence post-processing failed: {}", err);
                        PostProcessOutcome::Failed
                    }
                };
            }

            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            {
                debug!("Apple Intelligence provider selected on unsupported platform");
                return PostProcessOutcome::Failed;
            }
        }

        // Define JSON schema for transcription output
        let json_schema = serde_json::json!({
            "type": "object",
            "properties": {
                (TRANSCRIPTION_FIELD): {
                    "type": "string",
                    "description": "The cleaned and processed transcription text"
                }
            },
            "required": [TRANSCRIPTION_FIELD],
            "additionalProperties": false
        });

        match crate::llm_client::send_chat_completion_with_schema(
            &provider,
            api_key.clone(),
            &model,
            user_content,
            Some(system_prompt),
            Some(json_schema),
            disable_reasoning,
        )
        .await
        {
            Ok(Some(content)) => {
                // Parse the JSON response to extract the transcription field
                let content = strip_think_block(&content);
                match serde_json::from_str::<serde_json::Value>(content) {
                    Ok(json) => {
                        if let Some(transcription_value) =
                            json.get(TRANSCRIPTION_FIELD).and_then(|t| t.as_str())
                        {
                            let result = strip_invisible_chars(transcription_value);
                            debug!(
                                "Structured output post-processing succeeded for provider '{}'. Output length: {} chars",
                                provider.id,
                                result.len()
                            );
                            return PostProcessOutcome::Done(result);
                        } else {
                            error!("Structured output response missing 'transcription' field");
                            return PostProcessOutcome::Done(strip_invisible_chars(content));
                        }
                    }
                    Err(e) => {
                        error!(
                            "Failed to parse structured output JSON: {}. Returning raw content.",
                            e
                        );
                        return PostProcessOutcome::Done(strip_invisible_chars(content));
                    }
                }
            }
            Ok(None) => {
                error!("LLM API response has no content");
                return PostProcessOutcome::Failed;
            }
            Err(e) => {
                warn!(
                    "Structured output failed for provider '{}': {}. Falling back to legacy mode.",
                    provider.id, e
                );
                // Fall through to legacy mode below
            }
        }
    }

    // Legacy mode: Replace ${output} variable in the prompt with the actual text
    let processed_prompt = prompt.replace("${output}", transcription);
    debug!("Processed prompt length: {} chars", processed_prompt.len());

    match crate::llm_client::send_chat_completion(
        &provider,
        api_key,
        &model,
        processed_prompt,
        disable_reasoning,
    )
    .await
    {
        Ok(Some(content)) => {
            let content = strip_invisible_chars(strip_think_block(&content));
            debug!(
                "LLM post-processing succeeded for provider '{}'. Output length: {} chars",
                provider.id,
                content.len()
            );
            PostProcessOutcome::Done(content)
        }
        Ok(None) => {
            error!("LLM API response has no content");
            PostProcessOutcome::Failed
        }
        Err(e) => {
            error!(
                "LLM post-processing failed for provider '{}': {}. Falling back to original transcription.",
                provider.id,
                e
            );
            PostProcessOutcome::Failed
        }
    }
}

pub(crate) struct ProcessedTranscription {
    pub final_text: String,
    pub post_processed_text: Option<String>,
    pub post_process_prompt: Option<String>,
    /// `final_text` is the bare transcript because post-processing failed.
    pub post_process_failed: bool,
}

pub(crate) async fn process_transcription_output(
    app: &AppHandle,
    transcription: &str,
    post_process: bool,
) -> ProcessedTranscription {
    let settings = get_settings(app);
    let mut final_text = transcription.to_string();
    let mut post_processed_text: Option<String> = None;
    let mut post_process_prompt: Option<String> = None;
    let mut post_process_failed = false;

    if post_process {
        // A reply that's blank once cleaned is no better than none.
        let outcome = match tokio::time::timeout(
            POST_PROCESS_TIMEOUT,
            post_process_transcription(&settings, &final_text),
        )
        .await
        {
            Ok(PostProcessOutcome::Done(text)) => non_blank_post_processed_text(text)
                .map_or(PostProcessOutcome::Failed, PostProcessOutcome::Done),
            Ok(outcome) => outcome,
            Err(_) => {
                warn!(
                    "Post-processing timed out after {:?}; pasting the original transcription",
                    POST_PROCESS_TIMEOUT
                );
                PostProcessOutcome::Failed
            }
        };
        match outcome {
            PostProcessOutcome::Skipped => {}
            PostProcessOutcome::Failed => post_process_failed = true,
            PostProcessOutcome::Done(processed_text) => {
                post_processed_text = Some(processed_text.clone());
                final_text = processed_text;

                if let Some(prompt_id) = &settings.post_process_selected_prompt_id {
                    if let Some(prompt) = settings
                        .post_process_prompts
                        .iter()
                        .find(|prompt| &prompt.id == prompt_id)
                    {
                        post_process_prompt = Some(prompt.prompt.clone());
                    }
                }
            }
        }
    }

    ProcessedTranscription {
        final_text,
        post_processed_text,
        post_process_prompt,
        post_process_failed,
    }
}

impl ShortcutAction for TranscribeAction {
    fn start(&self, app: &AppHandle, binding_id: &str, _shortcut_str: &str) {
        let start_time = Instant::now();
        debug!("TranscribeAction::start called for binding: {}", binding_id);

        // Load model in the background
        let tm = app.state::<Arc<TranscriptionManager>>();
        let rm = app.state::<Arc<AudioRecordingManager>>();

        // Load ASR model and VAD model in parallel
        let kickoff_started = Instant::now();
        // An empty selection has nothing to load; the check below says so.
        let settings = get_settings(app);
        let selected_model = settings.selected_model.clone();
        let voice_instructions =
            settings.shortcut_activation == ShortcutActivation::VoiceInstructions;
        let load_started = !selected_model.is_empty() && tm.initiate_model_load(true);
        let rm_clone = Arc::clone(&rm);
        std::thread::spawn(move || {
            if let Err(e) = rm_clone.preload_vad() {
                debug!("VAD pre-load failed: {}", e);
            }
        });
        let kickoff_elapsed = kickoff_started.elapsed();

        // Don't open the mic if nothing can transcribe the recording. Virtual
        // cloud models do not need a downloaded local model file.
        let selected_is_cloud = selected_model == CODEX_LOCAL_MODEL_ID;
        if needs_local_recording_model(tm.is_model_loaded(), selected_is_cloud) {
            if selected_model.is_empty() {
                warn!("Not starting recording: no model is selected");
                tm.raise_no_model_selected();
                return;
            }
            if let Err(e) = app
                .state::<Arc<ModelManager>>()
                .get_model_path(&selected_model)
            {
                warn!("Not starting recording: no model can transcribe it ({})", e);
                if !load_started {
                    tm.raise_model_load_failed(&selected_model, &e);
                }
                return;
            }
        }

        let binding_id = binding_id.to_string();
        RECORDING_SESSION.fetch_add(1, Ordering::SeqCst);
        let tray_started = Instant::now();
        set_tray_state(app, TrayIconState::Recording);
        let tray_elapsed = tray_started.elapsed();

        // Get the microphone mode to determine audio feedback timing
        let plan_started = Instant::now();
        let is_always_on = settings.always_on_microphone;

        let selected_model_info = app
            .state::<Arc<ModelManager>>()
            .get_model_info(&settings.selected_model);

        // Use the app-facing model capability as the single pre-recording source
        // for live streaming decisions. Unknown support is represented as false
        // until the model registry is updated by discovery or runtime load.
        let model_supports_streaming = !voice_instructions
            && selected_model_info
                .as_ref()
                .map(|m| m.supports_streaming)
                .unwrap_or(false);
        // Delayed VAD prefill must not move spoken instructions across keyboard
        // boundaries. This mode segments the unfiltered 16 kHz stream instead.
        let vad_policy = if voice_instructions || !settings.vad_enabled {
            VadPolicy::Disabled
        } else if model_supports_streaming {
            VadPolicy::Streaming
        } else {
            VadPolicy::Offline
        };
        // Before the model loads, whether it keeps its accuracy on long audio
        // is unknown, so assume not: the worker decides again with the loaded
        // model, and a wrong guess costs only an idle worker.
        let expected_model = ModelTraits {
            streaming: model_supports_streaming,
            long_form: false,
        };
        if !voice_instructions
            && live_decode(expected_model, settings.long_form_chunking) != LiveDecode::None
        {
            tm.start_stream();
        }
        let plan_elapsed = plan_started.elapsed();

        // Sizing the overlay follows the same advertised capability. A model that
        // doesn't stream (or whose capability is not known yet) gets the compact
        // pill instead of an oversized transparent live window.
        let overlay_started = Instant::now();
        match settings.overlay_style {
            OverlayStyle::Live if model_supports_streaming => utils::show_streaming_overlay(app),
            OverlayStyle::Live | OverlayStyle::Minimal => show_recording_overlay(app),
            OverlayStyle::None => {} // show_overlay_state no-ops on None anyway
        }
        // Everything above runs before capture can begin, so each span here is
        // added keypress->capture latency.
        debug!(
            "start-path pre-recording steps: model_kickoff={:?} tray={:?} settings+stream_plan={:?} overlay={:?}",
            kickoff_elapsed,
            tray_elapsed,
            plan_elapsed,
            overlay_started.elapsed()
        );
        debug!("Microphone mode - always_on: {}", is_always_on);

        let mut recording_error: Option<anyhow::Error> = None;
        let recording_start_time = Instant::now();
        if voice_instructions {
            rm.voice_instructions().start(app, selected_model);
        }
        match rm.try_start_recording(&binding_id, vad_policy) {
            Ok(readiness) => {
                debug!(
                    "Recording request accepted in {:?}; waiting for first microphone samples",
                    recording_start_time.elapsed()
                );
                let generation = readiness.generation();
                let app_clone = app.clone();
                let rm_clone = Arc::clone(&rm);
                std::thread::spawn(move || {
                    if !readiness.wait() {
                        debug!("Microphone readiness wait ended without receiving samples");
                        return;
                    }

                    // Development-only preview hook for evaluating the brief
                    // arming animation on hardware that normally starts too fast
                    // to make it visible.
                    #[cfg(debug_assertions)]
                    if let Ok(delay_ms) = std::env::var("HANDY_DEBUG_MIC_READY_DELAY_MS")
                        .unwrap_or_default()
                        .parse::<u64>()
                    {
                        let delay_ms = delay_ms.min(10_000);
                        if delay_ms > 0 {
                            debug!("Delaying microphone-ready cue by {delay_ms}ms for UI preview");
                            std::thread::sleep(Duration::from_millis(delay_ms));
                        }
                    }

                    if !rm_clone.is_recording_readiness_current(generation) {
                        debug!("Microphone became ready for an inactive recording");
                        return;
                    }

                    debug!("Microphone is receiving samples; recording is ready");
                    utils::emit_recording_ready(&app_clone);

                    // The start chime is a readiness cue, so it must follow the
                    // first real input callback rather than Stream::play() or a
                    // fixed delay. The helper returns immediately when feedback
                    // is disabled; mute still follows the same readiness point.
                    if rm_clone.is_recording_readiness_current(generation) {
                        play_feedback_sound_blocking(&app_clone, SoundType::Start);
                    }
                    if rm_clone.is_recording_readiness_current(generation) {
                        rm_clone.apply_mute();
                    }
                });
            }
            Err(e) => {
                debug!("Failed to start recording: {}", e);
                recording_error = Some(e);
            }
        }

        if recording_error.is_none() {
            // Dynamically register the cancel shortcut in a separate task to avoid deadlock
            shortcut::register_cancel_shortcut(app);
        } else {
            // Starting failed (for example due to blocked microphone permissions).
            // Revert UI state so we don't stay stuck in the recording overlay.
            tm.cancel_stream();
            rm.voice_instructions().cancel();
            set_tray_state(app, TrayIconState::Idle);
            if let Some(err) = recording_error {
                notices::raise(
                    app,
                    Notice::new(recording_notice_code(&err), NoticeSource::Dictation)
                        .with_detail(format!("{err:#}")),
                );
            }
        }

        debug!(
            "TranscribeAction::start completed in {:?}",
            start_time.elapsed()
        );
    }

    fn stop(&self, app: &AppHandle, binding_id: &str, _shortcut_str: &str) {
        let ah = app.clone();
        let stop_time = Instant::now();
        let rm = Arc::clone(&app.state::<Arc<AudioRecordingManager>>());
        let voice_instructions = rm.voice_instructions().is_active();
        // Invalidate synchronously, before scheduling the blocking stop, so a
        // slow microphone cannot play its ready chime after Stop was requested.
        rm.invalidate_recording_readiness();
        let tm = Arc::clone(&app.state::<Arc<TranscriptionManager>>());
        let hm = Arc::clone(&app.state::<Arc<HistoryManager>>());
        let settings = get_settings(app);
        let model_id = settings.selected_model;
        let use_streaming_overlay =
            should_use_streaming_overlay(settings.overlay_style, tm.is_streaming());
        set_tray_state(app, TrayIconState::Transcribing);
        if use_streaming_overlay {
            tm.emit_stream_working(StreamWorkKind::Transcribing);
        } else {
            show_transcribing_overlay(app);
        }
        rm.remove_mute();
        play_feedback_sound(app, SoundType::Stop);

        let binding_id = binding_id.to_owned();
        let post_process = self.post_process;
        let cancel_generation = rm.cancel_generation();
        tauri::async_runtime::spawn(async move {
            // Keep cancellation available throughout network requests/polishing.
            // This guard also drains the coordinator on every early return.
            let mut guard = FinishGuard {
                app: ah.clone(),
                transcription: Arc::clone(&tm),
                preserve_overlay: false,
            };
            let rm_for_stop = Arc::clone(&rm);
            let (samples, input_silent) = match tauri::async_runtime::spawn_blocking(move || {
                let samples = rm_for_stop.stop_recording(&binding_id, cancel_generation);
                // Read the pre-VAD microphone result with the stopped take, before
                // another recording can replace it. VAD may have removed all zeros.
                let input_silent = rm_for_stop.last_input_silent();
                (samples, input_silent)
            })
            .await
            {
                Ok((Some(samples), input_silent)) if !samples.is_empty() => (samples, input_silent),
                Ok((samples, input_silent)) => {
                    tm.cancel_stream();
                    if !rm.was_cancelled_since(cancel_generation) {
                        let input_silent = samples.is_some() && input_silent;
                        guard.preserve_overlay = input_silent;
                        finish_without_text(&ah, input_silent, 0, stop_time);
                    }
                    return;
                }
                Err(e) => {
                    tm.cancel_stream();
                    error!("Recording stop failed: {e}");
                    notices::raise(
                        &ah,
                        Notice::new(NoticeCode::RecordingFailed, NoticeSource::Dictation)
                            .with_detail(format!("Recording stop failed: {e}")),
                    );
                    let _ = ah.emit("transcription-error", format!("Recording stop failed: {e}"));
                    if !rm.was_cancelled_since(cancel_generation) {
                        emit_transcription_complete(
                            &ah,
                            TranscriptionOutcome::Failed,
                            0,
                            stop_time,
                        );
                    }
                    return;
                }
            };
            if rm.was_cancelled_since(cancel_generation) {
                tm.cancel_stream();
                return;
            }

            let voice_output = rm.voice_instructions().finish();
            // Cancel can take the segmented capture between the generation
            // check above and finish(). Never fall back to transcribing the
            // full microphone take, which contains spoken commands.
            if voice_instructions && voice_output.is_none() {
                return;
            }
            // The raw take contains command speech. Neither History audio nor
            // its Retry path may receive it; keep only the dictated intervals.
            let samples = voice_output
                .as_ref()
                .map(|voice| voice.samples.clone())
                .unwrap_or(samples);
            let sample_count = samples.len();
            if samples.is_empty() {
                guard.preserve_overlay = input_silent;
                finish_without_text(&ah, input_silent, 0, stop_time);
                return;
            }

            // Persist audio before calling either provider. Publish the History
            // entry for *every* settled outcome, including error/cancellation,
            // before polishing. Pending requests should not look like failures.
            let persisted = persist_then_transcribe(hm.save_recording(samples.clone()), || async {
                match voice_output {
                    Some(voice) => voice.complete().await,
                    None => tm
                        .transcribe_audio(samples, &model_id, true, || {
                            rm.was_cancelled_since(cancel_generation)
                        })
                        .await
                        .map(|text| text.map(VoiceOutput::plain)),
                }
            })
            .await;
            let (file_name, result) = match persisted {
                Ok(saved) => saved,
                Err(e) => {
                    tm.cancel_stream();
                    error!("Failed to preserve recording: {e}");
                    notices::raise(
                        &ah,
                        Notice::new(NoticeCode::TranscriptionFailed, NoticeSource::Dictation)
                            .with_detail(format!("Failed to save recording: {e}")),
                    );
                    let _ = ah.emit(
                        "transcription-error",
                        format!("Failed to save recording: {e}"),
                    );
                    emit_transcription_complete(
                        &ah,
                        TranscriptionOutcome::Failed,
                        sample_count,
                        stop_time,
                    );
                    return;
                }
            };
            let raw_text = result
                .as_ref()
                .ok()
                .and_then(|text| text.as_ref())
                .map(|output| output.raw_text.clone())
                .unwrap_or_default();
            // Store an intentional deletion as Some("") too: the original is
            // still recoverable without presenting it as the requested result.
            let voice_edited_text = result.as_ref().ok().and_then(|output| {
                output
                    .as_ref()
                    .filter(|output| output.edited)
                    .map(|output| output.text.clone())
            });
            let entry = match hm.save_entry(
                file_name,
                raw_text,
                post_process,
                voice_edited_text,
                None,
                None,
            ) {
                Ok(entry) => Some(entry),
                Err(e) => {
                    // The verified WAV is still present for manual recovery.
                    error!("Failed to save recording to History: {e}");
                    notices::raise(
                        &ah,
                        Notice::new(NoticeCode::TranscriptionFailed, NoticeSource::Dictation)
                            .with_detail(format!("Failed to save recording to History: {e}")),
                    );
                    let _ = ah.emit(
                        "transcription-error",
                        format!("Failed to save recording to History: {e}"),
                    );
                    None
                }
            };
            let transcription = match result {
                Ok(Some(text)) => text,
                Ok(None) => {
                    tm.cancel_stream();
                    return;
                }
                Err(e) => {
                    error!("Transcription failed: {e}");
                    if !rm.was_cancelled_since(cancel_generation) {
                        notices::raise(
                            &ah,
                            Notice::new(NoticeCode::TranscriptionFailed, NoticeSource::Dictation)
                                .with_detail(e.to_string()),
                        );
                        let _ = ah.emit("transcription-error", e);
                        emit_transcription_complete(
                            &ah,
                            TranscriptionOutcome::Failed,
                            sample_count,
                            stop_time,
                        );
                    }
                    return; // The empty History entry already offers Retry.
                }
            };
            if rm.was_cancelled_since(cancel_generation) {
                return;
            }
            if is_blank_transcription(&transcription.text) {
                guard.preserve_overlay = input_silent;
                finish_without_text(&ah, input_silent, sample_count, stop_time);
                if transcription.edit_failed {
                    guard.preserve_overlay = true;
                    notices::raise(
                        &ah,
                        Notice::new(NoticeCode::VoiceInstructionFailed, NoticeSource::Dictation),
                    );
                }
                return;
            }
            if post_process {
                if use_streaming_overlay {
                    tm.emit_stream_working(StreamWorkKind::Polishing);
                } else {
                    show_processing_overlay(&ah);
                }
            }
            let Some(mut processed) = complete_unless_cancelled(
                process_transcription_output(&ah, &transcription.text, post_process),
                || rm.was_cancelled_since(cancel_generation),
            )
            .await
            else {
                return;
            };
            if rm.was_cancelled_since(cancel_generation) {
                return;
            }
            if transcription.edited && processed.post_processed_text.is_none() {
                processed.post_processed_text = Some(processed.final_text.clone());
            }
            if let Some(entry) = entry {
                if let Err(e) = hm.update_transcription(
                    entry.id,
                    transcription.raw_text,
                    processed.post_processed_text,
                    processed.post_process_prompt,
                    None,
                ) {
                    error!("Failed to save processed transcription: {e}");
                }
            }
            // Apply upstream's user-defined transcription hook only after history
            // has been saved, so History keeps the unmodified transcription.
            let Some(final_text) = complete_unless_cancelled(
                crate::transcription_hook::apply(&ah, processed.final_text),
                || rm.was_cancelled_since(cancel_generation),
            )
            .await
            else {
                return;
            };
            if final_text.trim().is_empty() {
                guard.preserve_overlay = input_silent;
                finish_without_text(&ah, input_silent, sample_count, stop_time);
                return;
            }

            let paste_app = ah.clone();
            let voice_edit_failed = transcription.edit_failed;
            let post_process_failed = processed.post_process_failed;
            let session = RECORDING_SESSION.load(Ordering::SeqCst);
            if let Err(e) = ah.run_on_main_thread(move || {
                // Do not notify ProcessingFinished until this queued paste and
                // UI cleanup finish. Otherwise an old callback can paste into or
                // reset the overlay/tray of the next recording.
                let mut guard = guard;
                if rm.was_cancelled_since(cancel_generation) {
                    return;
                }
                let outcome = match utils::paste(final_text, paste_app.clone()) {
                    Ok(utils::PasteOutcome::Pasted) => {
                        // A later recording must not lose its own error notice.
                        if RECORDING_SESSION.load(Ordering::SeqCst) == session {
                            notices::clear(&paste_app, NoticeSource::Dictation);
                            guard.preserve_overlay = voice_edit_failed || post_process_failed;
                            if voice_edit_failed {
                                notices::raise(
                                    &paste_app,
                                    Notice::new(
                                        NoticeCode::VoiceInstructionFailed,
                                        NoticeSource::Dictation,
                                    ),
                                );
                            } else if post_process_failed {
                                notices::raise(
                                    &paste_app,
                                    Notice::new(
                                        NoticeCode::PostProcessFailed,
                                        NoticeSource::Dictation,
                                    ),
                                );
                            }
                        }
                        TranscriptionOutcome::Typed
                    }
                    Ok(utils::PasteOutcome::Blocked) => {
                        let notice =
                            Notice::new(NoticeCode::PasteBlockedElevated, NoticeSource::Dictation);
                        if RECORDING_SESSION.load(Ordering::SeqCst) == session {
                            guard.preserve_overlay = true;
                            notices::raise(&paste_app, notice);
                        } else {
                            notices::raise_without_overlay(&paste_app, notice);
                        }
                        let _ = paste_app.emit("paste-error", ());
                        TranscriptionOutcome::Failed
                    }
                    Err(e) => {
                        error!("Failed to paste transcription: {e}");
                        let notice = Notice::new(NoticeCode::PasteFailed, NoticeSource::Dictation)
                            .with_detail(e.to_string());
                        if RECORDING_SESSION.load(Ordering::SeqCst) == session {
                            guard.preserve_overlay = true;
                            notices::raise(&paste_app, notice);
                        } else {
                            notices::raise_without_overlay(&paste_app, notice);
                        }
                        let _ = paste_app.emit("paste-error", ());
                        TranscriptionOutcome::Failed
                    }
                };
                emit_transcription_complete(&paste_app, outcome, sample_count, stop_time);
            }) {
                error!("Failed to schedule transcription paste: {e}");
                notices::raise(
                    &ah,
                    Notice::new(NoticeCode::PasteFailed, NoticeSource::Dictation)
                        .with_detail(e.to_string()),
                );
                let _ = ah.emit("paste-error", ());
                emit_transcription_complete(
                    &ah,
                    TranscriptionOutcome::Failed,
                    sample_count,
                    stop_time,
                );
            }
        });
    }
}

// Cancel Action
struct CancelAction;

impl ShortcutAction for CancelAction {
    fn start(&self, app: &AppHandle, _binding_id: &str, _shortcut_str: &str) {
        utils::cancel_current_operation(app);
    }

    fn stop(&self, _app: &AppHandle, _binding_id: &str, _shortcut_str: &str) {
        // Nothing to do on stop for cancel
    }
}

// Test Action
struct TestAction;

impl ShortcutAction for TestAction {
    fn start(&self, app: &AppHandle, binding_id: &str, shortcut_str: &str) {
        log::info!(
            "Shortcut ID '{}': Started - {} (App: {})", // Changed "Pressed" to "Started" for consistency
            binding_id,
            shortcut_str,
            app.package_info().name
        );
    }

    fn stop(&self, app: &AppHandle, binding_id: &str, shortcut_str: &str) {
        log::info!(
            "Shortcut ID '{}': Stopped - {} (App: {})", // Changed "Released" to "Stopped" for consistency
            binding_id,
            shortcut_str,
            app.package_info().name
        );
    }
}

// Static Action Map
pub static ACTION_MAP: Lazy<HashMap<String, Arc<dyn ShortcutAction>>> = Lazy::new(|| {
    let mut map = HashMap::new();
    map.insert(
        "transcribe".to_string(),
        Arc::new(TranscribeAction {
            post_process: false,
        }) as Arc<dyn ShortcutAction>,
    );
    map.insert(
        "transcribe_with_post_process".to_string(),
        Arc::new(TranscribeAction { post_process: true }) as Arc<dyn ShortcutAction>,
    );
    map.insert(
        "cancel".to_string(),
        Arc::new(CancelAction) as Arc<dyn ShortcutAction>,
    );
    map.insert(
        "test".to_string(),
        Arc::new(TestAction) as Arc<dyn ShortcutAction>,
    );
    map
});

#[cfg(test)]
mod tests {
    use super::{
        complete_unless_cancelled, is_blank_transcription, non_blank_post_processed_text,
        post_process_transcription, should_use_streaming_overlay, strip_invisible_chars,
        strip_think_block, PostProcessOutcome,
    };
    use crate::settings::{get_default_settings, AppSettings, OverlayStyle};
    use std::future;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    /// Settings that run unstructured post-processing against `base_url`.
    fn post_process_settings(base_url: &str) -> AppSettings {
        let mut settings = get_default_settings();
        let provider = settings
            .post_process_providers
            .iter_mut()
            .find(|provider| provider.id == settings.post_process_provider_id)
            .expect("the default provider exists");
        provider.base_url = base_url.to_string();
        provider.supports_structured_output = false;
        let provider_id = provider.id.clone();
        settings
            .post_process_models
            .insert(provider_id, "model".to_string());
        settings.post_process_selected_prompt_id =
            settings.post_process_prompts.first().map(|p| p.id.clone());
        settings
    }

    /// Answers one chat completion request with `body`, and returns its URL.
    fn serve_once(body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 8192];
            let _ = stream.read(&mut request);
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        format!("http://{address}")
    }

    fn run_post_process(settings: &AppSettings, transcription: &str) -> PostProcessOutcome {
        tauri::async_runtime::block_on(post_process_transcription(settings, transcription))
    }

    #[test]
    fn blank_speech_is_skipped_but_missing_setup_failed() {
        let settings = post_process_settings("http://127.0.0.1:1");
        assert_eq!(
            run_post_process(&settings, "  "),
            PostProcessOutcome::Skipped
        );

        let mut settings = post_process_settings("http://127.0.0.1:1");
        settings.post_process_models.clear();
        assert_eq!(
            run_post_process(&settings, "hello"),
            PostProcessOutcome::Failed
        );
    }

    #[test]
    fn a_post_processing_reply_is_done() {
        let url = serve_once(r#"{"choices":[{"message":{"content":"polished"}}]}"#);
        assert_eq!(
            run_post_process(&post_process_settings(&url), "hello"),
            PostProcessOutcome::Done("polished".to_string())
        );
    }

    #[test]
    fn a_post_processing_reply_with_no_content_failed() {
        let url = serve_once(r#"{"choices":[]}"#);
        assert_eq!(
            run_post_process(&post_process_settings(&url), "hello"),
            PostProcessOutcome::Failed
        );
    }

    #[test]
    fn virtual_provider_never_requires_a_local_recording_model() {
        for loaded in [false, true] {
            assert!(!super::needs_local_recording_model(loaded, true,));
        }
    }

    #[test]
    fn unloaded_local_or_unknown_model_requires_the_missing_file_guard() {
        assert!(super::needs_local_recording_model(false, false));
        assert!(!super::needs_local_recording_model(true, false));
    }

    #[test]
    fn blank_transcription_is_detected() {
        assert!(is_blank_transcription(""));
        assert!(is_blank_transcription("   "));
        assert!(is_blank_transcription("\t\n  \r\n"));
    }

    #[test]
    fn non_blank_transcription_is_kept() {
        assert!(!is_blank_transcription("hello"));
        assert!(!is_blank_transcription("  hello  "));
    }

    #[test]
    fn blank_post_processed_text_is_rejected() {
        for text in ["", "   ", "\t\n\r\n", "\u{00A0}\u{2003}"] {
            assert_eq!(non_blank_post_processed_text(text.to_string()), None);
        }
    }

    #[test]
    fn cleaned_empty_post_processed_text_is_rejected() {
        for text in [
            "\u{200B}\u{200C}\u{200D}\u{FEFF}",
            "<think>reasoning only</think>",
            "<think>reasoning only</think>\n\u{200B} ",
        ] {
            let text = strip_invisible_chars(strip_think_block(text));
            assert_eq!(non_blank_post_processed_text(text), None);
        }
    }

    #[test]
    fn non_blank_post_processed_text_is_preserved() {
        for text in ["Cleaned text.", "  정리된 문장입니다.\n", "0"] {
            assert_eq!(
                non_blank_post_processed_text(text.to_string()),
                Some(text.to_string())
            );
        }
    }

    #[test]
    fn completed_operation_returns_its_output() {
        let result = tauri::async_runtime::block_on(complete_unless_cancelled(
            future::ready("done"),
            || false,
        ));

        assert_eq!(result, Some("done"));
    }

    #[test]
    fn pending_operation_stops_after_cancellation() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancelled_for_thread = Arc::clone(&cancelled);
        let cancel_thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(10));
            cancelled_for_thread.store(true, Ordering::Release);
        });

        let result = tauri::async_runtime::block_on(complete_unless_cancelled(
            future::pending::<()>(),
            || cancelled.load(Ordering::Acquire),
        ));

        cancel_thread.join().unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn leading_think_block_is_stripped() {
        assert_eq!(
            strip_think_block("<think>pondering...</think>Cleaned text."),
            "Cleaned text."
        );
        assert_eq!(
            strip_think_block("  \n<think>multi\nline</think>\n  Cleaned text."),
            "Cleaned text."
        );
    }

    #[test]
    fn content_without_think_block_is_unchanged() {
        assert_eq!(strip_think_block("Cleaned text."), "Cleaned text.");
        assert_eq!(
            strip_think_block("Mentions <think> mid-sentence."),
            "Mentions <think> mid-sentence."
        );
        // Unclosed block: leave untouched rather than guess
        assert_eq!(
            strip_think_block("<think>never closed"),
            "<think>never closed"
        );
    }

    #[test]
    fn live_overlay_uses_streaming_states_only_for_streaming_models() {
        assert!(should_use_streaming_overlay(OverlayStyle::Live, true));
        assert!(!should_use_streaming_overlay(OverlayStyle::Live, false));
        assert!(!should_use_streaming_overlay(OverlayStyle::Minimal, true));
        assert!(!should_use_streaming_overlay(OverlayStyle::None, true));
    }
}
