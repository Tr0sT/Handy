//! Segment the unfiltered 16 kHz microphone stream on its capture clock.
//! Key edges and audio can arrive in either order (recorder buffering, X11 release grace).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

const SAMPLE_RATE: u128 = crate::audio_toolkit::constants::WHISPER_SAMPLE_RATE as u128;

#[derive(Debug, PartialEq)]
pub(super) enum Part {
    Dictation(Vec<f32>),
    Instruction(Vec<f32>),
}

#[derive(Default)]
pub(super) struct Capture {
    samples: Vec<f32>,
    // Capture time and sample index of each frame's first sample.
    frames: Vec<(Instant, usize)>,
    pending: VecDeque<(Instant, bool)>,
    start: usize,
    instruction: bool,
    dictation: Vec<f32>,
}

impl Capture {
    pub fn feed(&mut self, frame: &[f32], captured_at: Instant) -> Vec<Part> {
        if frame.is_empty() {
            return Vec::new();
        }
        let at = self
            .frames
            .last()
            .map_or(captured_at, |(last, _)| captured_at.max(*last));
        self.frames.push((at, self.samples.len()));
        self.samples.extend_from_slice(frame);
        self.drain_edges(false)
    }

    pub fn edge(&mut self, at: Instant, instruction: bool) -> Vec<Part> {
        if self
            .pending
            .back()
            .map_or(self.instruction, |&(_, next)| next)
            != instruction
        {
            self.pending.push_back((at, instruction));
        }
        self.drain_edges(false)
    }

    // Count samples strictly before the key edge, also when it bisects a frame.
    fn position(&self, at: Instant) -> usize {
        let next = self.frames.partition_point(|(start, _)| *start <= at);
        let Some(index) = next.checked_sub(1) else {
            return 0;
        };
        let (start, offset) = self.frames[index];
        let count = ((at - start).as_nanos() * SAMPLE_RATE).div_ceil(1_000_000_000);
        let end = self
            .frames
            .get(next)
            .map_or(self.samples.len(), |&(_, i)| i);
        offset + count.min((end - offset) as u128) as usize
    }

    fn drain_edges(&mut self, finishing: bool) -> Vec<Part> {
        let mut parts = Vec::new();
        while let Some(&(at, next)) = self.pending.front() {
            if !finishing {
                let Some(&(start, offset)) = self.frames.last() else {
                    break;
                };
                let duration = Duration::from_nanos(
                    ((self.samples.len() - offset) as u128 * 1_000_000_000 / SAMPLE_RATE) as u64,
                );
                if at > start + duration {
                    break;
                }
            }
            self.pending.pop_front();
            parts.push(self.take_part(self.position(at).max(self.start)));
            self.instruction = next;
        }
        parts
    }

    fn take_part(&mut self, end: usize) -> Part {
        let samples = self.samples[self.start..end].to_vec();
        self.start = end;
        if self.instruction {
            Part::Instruction(samples)
        } else {
            self.dictation.extend_from_slice(&samples);
            Part::Dictation(samples)
        }
    }

    pub fn finish(mut self) -> (Vec<f32>, Vec<Part>) {
        let mut parts = self.drain_edges(true);
        // A short stop tap leaves a tentative instruction open. Discard its audio.
        if !self.instruction {
            parts.push(self.take_part(self.samples.len()));
        }
        (self.dictation, parts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Part::{Dictation, Instruction};

    #[test]
    fn release_inside_frame_excludes_command_tail_from_history() {
        let t = Instant::now();
        let ms = |n| t + Duration::from_millis(n);
        let mut cap = Capture::default();
        cap.feed(&[1.; 256], t);
        assert_eq!(cap.edge(ms(16), true), [Dictation(vec![1.; 256])]);
        let mut mixed = [2.; 256];
        mixed[128..].fill(3.);
        cap.feed(&mixed, ms(16));
        assert_eq!(cap.edge(ms(24), false), [Instruction(vec![2.; 128])]);
        assert_eq!(
            cap.finish(),
            (
                [vec![1.; 256], vec![3.; 128]].concat(),
                vec![Dictation(vec![3.; 128])]
            )
        );
    }

    #[test]
    fn both_edges_can_arrive_before_their_audio() {
        let t = Instant::now();
        let mut cap = Capture::default();
        cap.edge(t + Duration::from_millis(4), true);
        cap.edge(t + Duration::from_millis(12), false);
        assert_eq!(
            cap.feed(&[1.; 256], t),
            [Dictation(vec![1.; 64]), Instruction(vec![1.; 128])]
        );
        assert_eq!(cap.finish(), (vec![1.; 128], vec![Dictation(vec![1.; 64])]));
    }

    #[test]
    fn stop_tap_keeps_pending_audio_up_to_the_press() {
        let t = Instant::now();
        let mut cap = Capture::default();
        cap.edge(t + Duration::from_millis(8), true);
        cap.feed(&[1.; 256], t);
        cap.feed(&[2.; 256], t + Duration::from_millis(16));
        assert_eq!(cap.finish(), (vec![1.; 128], vec![]));
    }

    #[test]
    fn delayed_edges_multiple_holds_and_repeats_keep_each_sample_once() {
        let t = Instant::now();
        let ms = |n| t + Duration::from_millis(n);
        let mut cap = Capture::default();
        for n in 0..5 {
            cap.feed(&[n as f32; 256], ms(n * 16));
        }
        assert_eq!(cap.edge(ms(16), true), [Dictation(vec![0.; 256])]);
        assert!(cap.edge(ms(20), true).is_empty());
        assert_eq!(cap.edge(ms(32), false), [Instruction(vec![1.; 256])]);
        assert!(cap.edge(ms(32), false).is_empty());
        assert_eq!(cap.edge(ms(48), true), [Dictation(vec![2.; 256])]);
        assert_eq!(cap.edge(ms(64), false), [Instruction(vec![3.; 256])]);
        assert_eq!(
            cap.finish(),
            (
                [vec![0.; 256], vec![2.; 256], vec![4.; 256]].concat(),
                vec![Dictation(vec![4.; 256])]
            )
        );
    }

    #[test]
    fn finish_clamps_an_edge_after_the_last_sample() {
        let t = Instant::now();
        let mut cap = Capture::default();
        cap.feed(&[1.], t);
        cap.edge(t + Duration::from_secs(1), true);
        assert_eq!(cap.finish(), (vec![1.], vec![Dictation(vec![1.])]));
    }

    #[test]
    fn finish_without_any_instruction_keeps_the_whole_take() {
        let mut cap = Capture::default();
        assert!(cap.edge(Instant::now(), false).is_empty());
        cap.feed(&[1., 2.], Instant::now());
        assert_eq!(cap.finish(), (vec![1., 2.], vec![Dictation(vec![1., 2.])]));
    }
}
