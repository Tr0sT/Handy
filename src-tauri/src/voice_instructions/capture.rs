//! Segment a continuous, unfiltered microphone stream at observed key edges.
//!
//! Keeping frame timestamps lets a release deferred for X11 auto-repeat still
//! split at the original key-up, rather than consuming the next dictation.

use std::time::Instant;

#[derive(Debug, PartialEq)]
pub(super) enum Part {
    Dictation(Vec<f32>),
    Instruction(Vec<f32>),
}

#[derive(Default)]
pub(super) struct Capture {
    samples: Vec<f32>,
    frames: Vec<(Instant, usize)>,
    start: usize,
    instruction: bool,
    dictation: Vec<f32>,
}

impl Capture {
    pub fn feed(&mut self, frame: &[f32], at: Instant) {
        self.samples.extend_from_slice(frame);
        self.frames.push((at, self.samples.len()));
    }

    fn position(&self, at: Instant) -> usize {
        let frame = self.frames.partition_point(|(time, _)| *time <= at);
        frame
            .checked_sub(1)
            .map(|index| self.frames[index].1)
            .unwrap_or(0)
            .max(self.start)
    }

    fn take_dictation(&mut self, end: usize) -> Part {
        let samples = self.samples[self.start..end].to_vec();
        self.dictation.extend_from_slice(&samples);
        self.start = end;
        Part::Dictation(samples)
    }

    pub fn begin_instruction(&mut self, at: Instant) -> Option<Part> {
        if self.instruction {
            return None;
        }
        let part = self.take_dictation(self.position(at));
        self.instruction = true;
        Some(part)
    }

    pub fn finish_instruction(&mut self, at: Instant) -> Option<Part> {
        if !self.instruction {
            return None;
        }
        let end = self.position(at);
        let samples = self.samples[self.start..end].to_vec();
        self.start = end;
        self.instruction = false;
        Some(Part::Instruction(samples))
    }

    /// An unfinished instruction is the tentative hold of a short stop tap.
    /// Discard it, including the recorder's optional trailing capture buffer.
    /// History receives only dictated audio, so Retry cannot type commands.
    pub fn finish(mut self) -> (Vec<f32>, Option<Part>) {
        let last = (!self.instruction).then(|| self.take_dictation(self.samples.len()));
        (self.dictation, last)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn delayed_edges_preserve_every_dictated_frame_and_exclude_commands() {
        let t = Instant::now();
        let at = |ms| t + Duration::from_millis(ms);
        let mut capture = Capture::default();
        capture.feed(&[1., 2.], at(10));
        capture.feed(&[3., 4.], at(20));
        // The coordinator receives this press after command audio has arrived.
        capture.feed(&[50., 60.], at(40));
        assert_eq!(
            capture.begin_instruction(at(30)),
            Some(Part::Dictation(vec![1., 2., 3., 4.]))
        );
        capture.feed(&[70.], at(60));
        // Speech after key-up arrives during the release grace window.
        capture.feed(&[5., 6.], at(90));
        assert_eq!(
            capture.finish_instruction(at(80)),
            Some(Part::Instruction(vec![50., 60., 70.]))
        );
        capture.feed(&[7., 8.], at(110));
        assert_eq!(
            capture.finish(),
            (
                vec![1., 2., 3., 4., 5., 6., 7., 8.],
                Some(Part::Dictation(vec![5., 6., 7., 8.]))
            )
        );
    }

    #[test]
    fn several_holds_and_short_stop_never_save_instruction_audio() {
        let t = Instant::now();
        let mut capture = Capture::default();
        let mut expected = Vec::new();
        for n in 0..3 {
            let at = t + Duration::from_secs(n * 10);
            let text = n as f32 + 1.;
            capture.feed(&[text], at);
            expected.push(text);
            assert_eq!(
                capture.begin_instruction(at),
                Some(Part::Dictation(vec![text]))
            );
            // Repeated downs do not move the boundary or duplicate work.
            assert_eq!(capture.begin_instruction(at), None);
            capture.feed(&[99.], at + Duration::from_secs(1));
            assert_eq!(
                capture.finish_instruction(at + Duration::from_secs(2)),
                Some(Part::Instruction(vec![99.]))
            );
        }
        let end = t + Duration::from_secs(40);
        capture.feed(&[4.], end);
        expected.push(4.);
        assert_eq!(
            capture.begin_instruction(end),
            Some(Part::Dictation(vec![4.]))
        );
        capture.feed(&[100.], end + Duration::from_millis(50));
        assert_eq!(capture.finish(), (expected, None));
    }

    #[test]
    fn stop_without_any_instruction_keeps_the_whole_take() {
        let mut capture = Capture::default();
        capture.feed(&[1., 2.], Instant::now());
        assert_eq!(
            capture.finish(),
            (vec![1., 2.], Some(Part::Dictation(vec![1., 2.])))
        );
    }

    #[test]
    fn empty_capture_and_unmatched_releases_do_not_create_commands() {
        let mut capture = Capture::default();
        assert_eq!(capture.finish_instruction(Instant::now()), None);
        assert_eq!(capture.finish(), (vec![], Some(Part::Dictation(vec![]))));
    }
}
