use crate::TranscriptionCoordinator;
#[cfg(unix)]
use log::debug;
use log::warn;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};

#[cfg(target_os = "macos")]
use signal_hook::consts::SIGUSR1;
#[cfg(unix)]
use signal_hook::consts::SIGUSR2;
#[cfg(unix)]
use signal_hook::iterator::Signals;
#[cfg(unix)]
use std::thread;

/// Send a transcription input to the coordinator.
/// Used by signal handlers, CLI flags, and any other external trigger.
pub fn send_transcription_input(app: &AppHandle, binding_id: &str, source: &str) {
    if let Some(c) = app.try_state::<TranscriptionCoordinator>() {
        c.send_external_input(binding_id, source);
    } else {
        warn!("TranscriptionCoordinator not initialized");
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TranscriptionKeyEdge {
    pressed: bool,
    received_at: Instant,
}

#[derive(Default)]
struct KeyEdgeQueue {
    ready: bool,
    pending: VecDeque<TranscriptionKeyEdge>,
}

impl KeyEdgeQueue {
    fn push(&mut self, edge: TranscriptionKeyEdge) -> Option<TranscriptionKeyEdge> {
        if self.ready {
            Some(edge)
        } else {
            self.pending.push_back(edge);
            None
        }
    }

    fn activate(&mut self) -> VecDeque<TranscriptionKeyEdge> {
        self.ready = true;
        std::mem::take(&mut self.pending)
    }
}

/// Compositor key edges may reach the single-instance callback before the
/// microphone/model managers exist. Preserve their order and original times
/// until setup is complete, including the first process's startup press.
pub(crate) struct TranscriptionKeyBridge {
    queue: Mutex<KeyEdgeQueue>,
}

impl TranscriptionKeyBridge {
    pub fn new(startup_press: bool) -> Self {
        let mut queue = KeyEdgeQueue::default();
        if startup_press {
            queue.push(TranscriptionKeyEdge {
                pressed: true,
                received_at: Instant::now(),
            });
        }
        Self {
            queue: Mutex::new(queue),
        }
    }

    pub fn forward(&self, app: &AppHandle, pressed: bool) {
        let edge = TranscriptionKeyEdge {
            pressed,
            received_at: Instant::now(),
        };
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(edge) = queue.push(edge) {
            send_transcription_key_edge(app, edge);
        }
    }

    /// Called only after all recording dependencies have been initialized.
    pub fn activate(&self, app: &AppHandle) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        // Keep the lock while dispatching, so a new release cannot overtake the
        // initial press between draining the queue and sending to coordinator.
        for edge in queue.activate() {
            send_transcription_key_edge(app, edge);
        }
    }
}

fn send_transcription_key_edge(app: &AppHandle, edge: TranscriptionKeyEdge) {
    if let Some(coordinator) = app.try_state::<TranscriptionCoordinator>() {
        let settings = crate::settings::get_settings(app);
        coordinator.send_input_at(
            "transcribe",
            "CLI key",
            edge.pressed,
            settings.shortcut_activation,
            Duration::from_millis(settings.hold_threshold_ms),
            edge.received_at,
        );
    } else {
        warn!("TranscriptionCoordinator not initialized for compositor key edge");
    }
}

/// Listen for Unix signals that remotely toggle transcription.
///
/// SIGUSR2 toggles plain transcription on all Unix platforms. SIGUSR1
/// (transcription with post-processing) is only handled on macOS: on Linux,
/// WebKitGTK's JavaScriptCore garbage collector sends SIGUSR1 to its own
/// threads to suspend them, so handling it caused phantom recordings on every
/// GC cycle (#1660). Linux users should use `handy --toggle-post-process`
/// instead.
#[cfg(unix)]
pub fn setup_signal_handler(app_handle: AppHandle) {
    #[cfg(target_os = "macos")]
    let mut signals =
        Signals::new([SIGUSR1, SIGUSR2]).expect("failed to register transcription signal handlers");
    #[cfg(not(target_os = "macos"))]
    let mut signals =
        Signals::new([SIGUSR2]).expect("failed to register transcription signal handlers");
    #[cfg(target_os = "macos")]
    debug!("Signal handlers registered (SIGUSR1, SIGUSR2)");
    #[cfg(not(target_os = "macos"))]
    debug!("Signal handler registered (SIGUSR2; SIGUSR1 is left to WebKitGTK)");
    thread::spawn(move || {
        for sig in signals.forever() {
            let (binding_id, signal_name) = match sig {
                #[cfg(target_os = "macos")]
                SIGUSR1 => ("transcribe_with_post_process", "SIGUSR1"),
                SIGUSR2 => ("transcribe", "SIGUSR2"),
                _ => continue,
            };
            debug!("Received {signal_name}");
            send_transcription_input(&app_handle, binding_id, signal_name);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_press_precedes_release_that_arrives_during_initialization() {
        let t0 = Instant::now();
        let press = TranscriptionKeyEdge {
            pressed: true,
            received_at: t0,
        };
        let release = TranscriptionKeyEdge {
            pressed: false,
            received_at: t0 + Duration::from_millis(100),
        };
        let mut queue = KeyEdgeQueue::default();
        assert_eq!(queue.push(press), None);
        assert_eq!(queue.push(release), None);
        assert_eq!(queue.activate(), VecDeque::from([press, release]));
        assert!(queue.activate().is_empty());
    }

    #[test]
    fn running_bridge_preserves_each_edges_timestamp_without_queueing() {
        let mut queue = KeyEdgeQueue::default();
        queue.activate();
        let edge = TranscriptionKeyEdge {
            pressed: false,
            received_at: Instant::now(),
        };
        assert_eq!(queue.push(edge), Some(edge));
        assert!(queue.pending.is_empty());
    }

    #[test]
    fn release_only_launch_does_not_invent_an_initial_press() {
        let bridge = TranscriptionKeyBridge::new(false);
        let queue = bridge.queue.lock().unwrap();
        assert!(queue.pending.is_empty());
        assert!(!queue.ready);
    }

    #[test]
    fn first_press_launch_is_queued_exactly_once() {
        let bridge = TranscriptionKeyBridge::new(true);
        let mut queue = bridge.queue.lock().unwrap();
        let initial = queue.activate();
        assert_eq!(initial.len(), 1);
        assert!(initial[0].pressed);
        assert!(queue.activate().is_empty());
    }
}
