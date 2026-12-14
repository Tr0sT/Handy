use super::*;
use std::collections::VecDeque;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::Duration;
use tokio::sync::{mpsc, Notify};

#[test]
fn short_words_keep_their_audio_and_gain_only_trailing_padding() {
    let original = vec![0.25; 4_800];
    let padded = pad_short_segment(original.clone());
    assert_eq!(padded.len(), 20_000);
    assert_eq!(&padded[..original.len()], &original);
    assert!(padded[original.len()..].iter().all(|sample| *sample == 0.0));
    assert!(pad_short_segment(vec![]).is_empty());
    let full_second = vec![0.5; 16_000];
    assert_eq!(pad_short_segment(full_second.clone()), full_second);
}

#[derive(Clone, Debug, PartialEq)]
enum Call {
    Transcribe(Vec<f32>),
    Edit(String, String),
}

type SpeechResult = Result<Option<String>, String>;

#[derive(Clone, Default)]
struct MockProvider {
    speech: Arc<Mutex<VecDeque<SpeechResult>>>,
    edits: Arc<Mutex<VecDeque<Result<String, String>>>>,
    calls: Arc<Mutex<Vec<Call>>>,
    called: Arc<Notify>,
    cancelled: Arc<AtomicBool>,
}

impl MockProvider {
    fn new(speech: Vec<SpeechResult>, edits: Vec<Result<String, String>>) -> Self {
        Self {
            speech: Arc::new(Mutex::new(speech.into())),
            edits: Arc::new(Mutex::new(edits.into())),
            ..Self::default()
        }
    }

    fn log(&self, call: Call) {
        self.calls.lock().unwrap().push(call);
        self.called.notify_one();
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    async fn wait_for_calls(&self, count: usize) {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let notified = self.called.notified();
                if self.calls.lock().unwrap().len() >= count {
                    return;
                }
                notified.await;
            }
        })
        .await
        .expect("worker did not begin queued work while capture remained open");
    }
}

impl Provider for MockProvider {
    async fn transcribe(&self, samples: Vec<f32>) -> Result<Option<String>, String> {
        self.log(Call::Transcribe(samples));
        self.speech
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected transcription call")
    }

    async fn edit(&self, text: String, instruction: String) -> Result<String, String> {
        self.log(Call::Edit(text, instruction));
        self.edits
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected edit call")
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

fn speech(text: &str) -> Result<Option<String>, String> {
    Ok(Some(text.to_owned()))
}

fn dictation(id: u8) -> Part {
    Part::Dictation(vec![f32::from(id)])
}

fn instruction(id: u8) -> Part {
    Part::Instruction(vec![f32::from(id)])
}

async fn process<P: Provider>(
    parts: impl IntoIterator<Item = Part>,
    provider: P,
) -> Result<Option<VoiceOutput>, String> {
    let (sender, receiver) = mpsc::unbounded_channel();
    for part in parts {
        sender.send(part).unwrap();
    }
    drop(sender);
    run(receiver, provider).await
}

#[tokio::test]
async fn transcription_and_edits_run_before_capture_finishes_but_output_waits_for_stop() {
    let provider = MockProvider::new(
        vec![speech("first"), speech("make it polite"), speech("last")],
        vec![Ok("Polite first.".into())],
    );
    let (sender, receiver) = mpsc::unbounded_channel();
    let task = tokio::spawn(run(receiver, provider.clone()));
    sender.send(dictation(1)).unwrap();
    provider.wait_for_calls(1).await;
    assert!(!task.is_finished());
    sender.send(instruction(2)).unwrap();
    provider.wait_for_calls(3).await;
    assert!(!task.is_finished());
    sender.send(dictation(3)).unwrap();
    drop(sender);
    let output = task.await.unwrap().unwrap().unwrap();
    assert_eq!(output.raw_text, "first last");
    assert_eq!(output.text, "Polite first. last");
    assert!(output.edited);
    assert!(!output.edit_failed);
    assert_eq!(
        provider.calls(),
        vec![
            Call::Transcribe(vec![1.]),
            Call::Transcribe(vec![2.]),
            Call::Edit("first".into(), "make it polite".into()),
            Call::Transcribe(vec![3.]),
        ]
    );
}

#[tokio::test]
async fn repeated_holds_after_silence_revise_the_last_fragment_in_order() {
    let provider = MockProvider::new(
        vec![
            speech("first"),
            speech("capitalize"),
            speech(""),
            speech("add punctuation"),
            speech("second"),
            speech("make a list"),
        ],
        vec![
            Ok("First".into()),
            Ok("First.".into()),
            Ok("- second\n- item".into()),
        ],
    );
    let output = process(
        [
            dictation(1),
            instruction(2),
            dictation(0),
            dictation(3),
            instruction(4),
            dictation(5),
            instruction(6),
        ],
        provider.clone(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(output.raw_text, "first second");
    assert_eq!(output.text, "First.\n\n- second\n- item");
    let edits = provider
        .calls()
        .into_iter()
        .filter(|call| matches!(call, Call::Edit(..)))
        .collect::<Vec<_>>();
    assert_eq!(
        edits,
        vec![
            Call::Edit("first".into(), "capitalize".into()),
            Call::Edit("First".into(), "add punctuation".into()),
            Call::Edit("second".into(), "make a list".into()),
        ]
    );
}

#[tokio::test]
async fn instructions_before_speech_and_empty_or_digital_silence_do_not_call_providers() {
    let provider = MockProvider::default();
    let output = process(
        [
            Part::Dictation(vec![]),
            dictation(0),
            instruction(1),
            Part::Instruction(vec![]),
        ],
        provider.clone(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(output, VoiceOutput::plain(String::new()));
    assert!(provider.calls().is_empty());
}

#[tokio::test]
async fn empty_instruction_transcript_keeps_text_without_an_edit_call() {
    let provider = MockProvider::new(vec![speech("text"), speech(" ")], vec![]);
    let output = process([dictation(1), instruction(2)], provider.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(output, VoiceOutput::plain("text".into()));
    assert_eq!(provider.calls().len(), 2);
}

#[tokio::test]
async fn instruction_transcription_failure_preserves_dictation_and_reports_fallback() {
    let provider = MockProvider::new(
        vec![
            speech("first"),
            Err("STT unavailable".into()),
            speech("second"),
        ],
        vec![],
    );
    let output = process(
        [dictation(1), instruction(2), dictation(3)],
        provider.clone(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(output.raw_text, "first second");
    assert_eq!(output.text, "first second");
    assert!(!output.edited);
    assert!(output.edit_failed);
    assert_eq!(provider.calls().len(), 3);
}

#[tokio::test]
async fn failed_edit_keeps_the_last_successful_revision_and_later_dictation() {
    let provider = MockProvider::new(
        vec![
            speech("first"),
            speech("capitalize"),
            speech("shorten"),
            speech("second"),
        ],
        vec![Ok("First".into()), Err("HTTP 429".into())],
    );
    let output = process(
        [dictation(1), instruction(2), instruction(3), dictation(4)],
        provider,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(output.raw_text, "first second");
    assert_eq!(output.text, "First second");
    assert!(output.edited);
    assert!(output.edit_failed);
}

#[tokio::test]
async fn lost_dictation_fails_the_take_and_never_edits_an_unrelated_previous_fragment() {
    let provider = MockProvider::new(
        vec![speech("first"), Err("dictation failed".into())],
        vec![],
    );
    let error = process(
        [dictation(1), dictation(2), instruction(3), dictation(4)],
        provider.clone(),
    )
    .await
    .unwrap_err();
    assert_eq!(error, "dictation failed");
    assert_eq!(
        provider.calls(),
        vec![Call::Transcribe(vec![1.]), Call::Transcribe(vec![2.])]
    );
}

#[tokio::test]
async fn deliberate_deletion_is_a_successful_empty_result_with_recoverable_original() {
    let provider = MockProvider::new(
        vec![speech("remove me"), speech("delete the fragment")],
        vec![Ok(String::new())],
    );
    let output = process([dictation(1), instruction(2)], provider)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(output.raw_text, "remove me");
    assert!(output.text.is_empty());
    assert!(output.edited);
    assert!(!output.edit_failed);
}

#[tokio::test]
async fn a_list_keeps_its_block_boundary_after_deleted_and_following_fragments() {
    let provider = MockProvider::new(
        vec![
            speech("alpha beta"),
            speech("make a list"),
            speech("remove me"),
            speech("delete it"),
            speech("Following paragraph."),
        ],
        vec![Ok("- alpha\n- beta".into()), Ok(String::new())],
    );
    let output = process(
        [
            dictation(1),
            instruction(2),
            dictation(3),
            instruction(4),
            dictation(5),
        ],
        provider,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(output.raw_text, "alpha beta remove me Following paragraph.");
    assert_eq!(output.text, "- alpha\n- beta\n\nFollowing paragraph.");
}

#[tokio::test]
async fn provider_cancellation_never_returns_or_processes_a_partial_take() {
    let provider = MockProvider::new(vec![speech("first"), Ok(None)], vec![]);
    let result = process(
        [dictation(1), dictation(2), instruction(3)],
        provider.clone(),
    )
    .await
    .unwrap();
    assert!(result.is_none());
    assert_eq!(provider.calls().len(), 2);
}

#[tokio::test]
async fn cancellation_while_waiting_for_more_audio_does_not_wait_for_channel_close() {
    let provider = MockProvider::default();
    let (_sender, receiver) = mpsc::unbounded_channel();
    let task = tokio::spawn(run(receiver, provider.clone()));
    provider.cancelled.store(true, Ordering::Release);
    assert!(tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .is_none());
    assert!(provider.calls().is_empty());
}

struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

struct StalledEditor {
    mock: MockProvider,
    started: Arc<Notify>,
    dropped: Arc<AtomicBool>,
}

impl Provider for StalledEditor {
    async fn transcribe(&self, samples: Vec<f32>) -> Result<Option<String>, String> {
        self.mock.transcribe(samples).await
    }

    async fn edit(&self, _text: String, _instruction: String) -> Result<String, String> {
        let _drop = DropFlag(Arc::clone(&self.dropped));
        self.started.notify_one();
        std::future::pending().await
    }

    fn is_cancelled(&self) -> bool {
        self.mock.is_cancelled()
    }
}

#[tokio::test]
async fn cancelling_a_stalled_edit_drops_the_request_and_discards_the_whole_result() {
    let mock = MockProvider::new(vec![speech("text"), speech("instruction")], vec![]);
    let started = Arc::new(Notify::new());
    let dropped = Arc::new(AtomicBool::new(false));
    let provider = StalledEditor {
        mock: mock.clone(),
        started: Arc::clone(&started),
        dropped: Arc::clone(&dropped),
    };
    let task = tokio::spawn(process([dictation(1), instruction(2)], provider));
    tokio::time::timeout(Duration::from_secs(1), started.notified())
        .await
        .unwrap();
    mock.cancelled.store(true, Ordering::Release);
    assert!(tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .is_none());
    assert!(dropped.load(Ordering::Acquire));
}

struct LocalInference {
    started: Arc<Notify>,
    drain: Arc<Notify>,
    cancelled: Arc<AtomicBool>,
    drained: Arc<AtomicBool>,
}

impl Provider for LocalInference {
    async fn transcribe(&self, _samples: Vec<f32>) -> Result<Option<String>, String> {
        self.started.notify_one();
        self.drain.notified().await;
        self.drained.store(true, Ordering::Release);
        Ok(Some("obsolete".into()))
    }

    async fn edit(&self, _text: String, _instruction: String) -> Result<String, String> {
        panic!("cancelled local text must never be edited");
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

#[tokio::test]
async fn cancellation_drains_local_inference_and_checks_its_final_poll() {
    let started = Arc::new(Notify::new());
    let drain = Arc::new(Notify::new());
    let cancelled = Arc::new(AtomicBool::new(false));
    let drained = Arc::new(AtomicBool::new(false));
    let provider = LocalInference {
        started: Arc::clone(&started),
        drain: Arc::clone(&drain),
        cancelled: Arc::clone(&cancelled),
        drained: Arc::clone(&drained),
    };
    let mut task = tokio::spawn(process([dictation(1), instruction(2)], provider));
    tokio::time::timeout(Duration::from_secs(1), started.notified())
        .await
        .unwrap();
    cancelled.store(true, Ordering::Release);
    assert!(tokio::time::timeout(Duration::from_millis(60), &mut task)
        .await
        .is_err());
    assert!(!drained.load(Ordering::Acquire));
    drain.notify_one();
    assert!(tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .is_none());
    assert!(drained.load(Ordering::Acquire));
}
