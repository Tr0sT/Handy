use clap::Parser;
use std::path::PathBuf;

#[derive(Parser, Debug, Clone, Default)]
#[command(name = "handy", about = "Handy - Speech to Text")]
pub struct CliArgs {
    /// Start with the main window hidden
    #[arg(long)]
    pub start_hidden: bool,

    /// Disable the system tray icon
    #[arg(long)]
    pub no_tray: bool,

    /// Toggle transcription on/off (sent to the running instance, or starts
    /// recording once Handy has launched)
    #[arg(long)]
    pub toggle_transcription: bool,

    /// Toggle transcription with post-processing on/off (sent to the running
    /// instance, or starts recording once Handy has launched)
    #[arg(long)]
    pub toggle_post_process: bool,

    /// Forward a transcription shortcut press (for compositor bindings).
    /// Uses the selected shortcut behavior and starts Handy hidden if needed.
    #[arg(long, conflicts_with_all = [
        "transcription_release", "toggle_transcription", "toggle_post_process",
        "cancel", "transcribe_file", "list_devices", "list_models"
    ])]
    pub transcription_press: bool,

    /// Forward the matching transcription shortcut release. Does nothing if
    /// Handy is not running. Pair with --transcription-press; disable key repeat.
    #[arg(long, conflicts_with_all = [
        "transcription_press", "toggle_transcription", "toggle_post_process",
        "cancel", "transcribe_file", "list_devices", "list_models"
    ])]
    pub transcription_release: bool,

    /// Cancel the current operation (sent to the running instance; does
    /// nothing if Handy isn't running yet)
    #[arg(long)]
    pub cancel: bool,

    /// Enable debug mode with verbose logging
    #[arg(long)]
    pub debug: bool,

    /// Transcribe this WAV (16 kHz mono) headlessly and exit. Runs the same
    /// batch transcription path as the app — no mic, no silence removal, no
    /// download (the model must already be installed). Long audio is still
    /// chunked at pauses, as in the app.
    #[arg(short = 'f', long, value_name = "WAV")]
    pub transcribe_file: Option<PathBuf>,

    /// Model id to load for --transcribe-file (default: the selected model).
    #[arg(long)]
    pub model: Option<String>,

    /// Hard-select the compute device for --transcribe-file by its registry
    /// index (see --list-devices). Omit to use the persisted accelerator
    /// setting. transcribe-cpp (whisper-family) models only.
    #[arg(long, value_name = "N")]
    pub device_index: Option<usize>,

    /// List the transcribe-cpp compute devices (with indices) and exit.
    #[arg(long)]
    pub list_devices: bool,

    /// List the available models (with ids) and exit. Pass an id to --model.
    /// Honors --json for machine-readable output.
    #[arg(long)]
    pub list_models: bool,

    /// Repeat the transcription N times (best_ms reports the fastest run).
    #[arg(long, value_name = "N")]
    pub repeat: Option<usize>,

    /// Emit --transcribe-file results as JSON.
    #[arg(long)]
    pub json: bool,
}

impl CliArgs {
    /// Shortcut launches must preserve focus in the application being dictated
    /// into. This is a runtime override, never a persisted preference.
    pub(crate) fn starts_hidden(&self) -> bool {
        self.start_hidden || self.transcription_press
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compositor_press_starts_hidden_without_changing_explicit_startup_flag() {
        let args = CliArgs::try_parse_from(["handy", "--transcription-press"]).unwrap();
        assert!(args.transcription_press);
        assert!(!args.transcription_release);
        assert!(!args.start_hidden);
        assert!(args.starts_hidden());
    }

    #[test]
    fn release_is_distinct_from_a_start_or_toggle() {
        let args = CliArgs::try_parse_from(["handy", "--transcription-release"]).unwrap();
        assert!(args.transcription_release);
        assert!(!args.transcription_press);
        assert!(!args.toggle_transcription);
        assert!(!args.starts_hidden());
    }

    #[test]
    fn compositor_edges_cannot_be_combined_with_other_remote_or_headless_actions() {
        for edge in ["--transcription-press", "--transcription-release"] {
            for other in [
                "--toggle-transcription",
                "--toggle-post-process",
                "--cancel",
                "--list-devices",
                "--list-models",
            ] {
                assert!(CliArgs::try_parse_from(["handy", edge, other]).is_err());
            }
            assert!(
                CliArgs::try_parse_from(["handy", edge, "--transcribe-file", "take.wav"]).is_err()
            );
        }
        assert!(CliArgs::try_parse_from([
            "handy",
            "--transcription-press",
            "--transcription-release"
        ])
        .is_err());
    }

    #[test]
    fn legacy_toggle_and_startup_flags_keep_their_meaning() {
        let args = CliArgs::try_parse_from(["handy", "--toggle-transcription"]).unwrap();
        assert!(args.toggle_transcription);
        assert!(!args.starts_hidden());
        let args = CliArgs::try_parse_from([
            "handy",
            "--transcription-press",
            "--start-hidden",
            "--no-tray",
        ])
        .unwrap();
        assert!(args.starts_hidden());
        assert!(args.no_tray);
    }
}
