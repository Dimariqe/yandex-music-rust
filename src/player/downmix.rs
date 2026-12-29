use rodio::Source;
use std::f64::consts::FRAC_1_SQRT_2;
use std::time::Duration;
use symphonia::core::audio::Channels;

pub(super) struct Downmix<S> {
    inner: S,
    weights: Box<[[f64; 2]]>,
    channels: u16,
    right: Option<f32>,
}

fn conventional(count: u16) -> Option<Channels> {
    let pair = Channels::FRONT_LEFT | Channels::FRONT_RIGHT;
    let front = pair | Channels::FRONT_CENTRE;
    let rear = Channels::REAR_LEFT | Channels::REAR_RIGHT;
    let side = Channels::SIDE_LEFT | Channels::SIDE_RIGHT;
    Some(match count {
        2 => pair,
        3 => front,
        4 => pair | rear,
        5 => front | rear,
        6 => front | Channels::LFE1 | rear,
        7 => front | Channels::LFE1 | Channels::REAR_CENTRE | side,
        8 => front | Channels::LFE1 | rear | side,
        _ => return None,
    })
}

fn panning(speaker: Channels) -> [f64; 2] {
    let s = FRAC_1_SQRT_2;
    match speaker {
        Channels::FRONT_LEFT => [1.0, 0.0],
        Channels::FRONT_RIGHT => [0.0, 1.0],
        Channels::FRONT_CENTRE => [s, s],
        Channels::LFE1 | Channels::LFE2 => [0.0, 0.0],
        Channels::REAR_LEFT
        | Channels::SIDE_LEFT
        | Channels::FRONT_LEFT_CENTRE
        | Channels::TOP_FRONT_LEFT
        | Channels::TOP_REAR_LEFT
        | Channels::FRONT_LEFT_HIGH
        | Channels::FRONT_LEFT_WIDE
        | Channels::REAR_LEFT_CENTRE => [s, 0.0],
        Channels::REAR_RIGHT
        | Channels::SIDE_RIGHT
        | Channels::FRONT_RIGHT_CENTRE
        | Channels::TOP_FRONT_RIGHT
        | Channels::TOP_REAR_RIGHT
        | Channels::FRONT_RIGHT_HIGH
        | Channels::FRONT_RIGHT_WIDE
        | Channels::REAR_RIGHT_CENTRE => [0.0, s],
        _ => [0.5, 0.5],
    }
}

impl<S: Source<Item = f32>> Downmix<S> {
    pub(super) fn new(inner: S, layout: Option<Channels>, channels: u16) -> Result<Self, S> {
        let count = inner.channels();
        if channels >= count || !matches!(channels, 1 | 2) {
            return Err(inner);
        }
        let Some(speakers) = layout
            .filter(|c| c.count() == usize::from(count))
            .or_else(|| conventional(count))
        else {
            return Err(inner);
        };
        let mut weights: Box<[_]> = speakers.iter().map(panning).collect();
        let mut sum = [0.0_f64; 2];
        for pair in &mut weights {
            if channels == 1 {
                pair[0] = (pair[0] + pair[1]) * 0.5;
                pair[1] = 0.0;
            }
            sum[0] += pair[0];
            sum[1] += pair[1];
        }
        let peak = sum[0].max(sum[1]).max(1.0);
        for pair in &mut weights {
            pair[0] /= peak;
            pair[1] /= peak;
        }
        Ok(Self {
            inner,
            weights,
            channels,
            right: None,
        })
    }
}

impl<S: Source<Item = f32>> Iterator for Downmix<S> {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if let Some(value) = self.right.take() {
            return Some(value);
        }
        let mut left = 0.0;
        let mut right = 0.0;
        for &[l, r] in &self.weights {
            let value = f64::from(self.inner.next()?);
            left += value * l;
            right += value * r;
        }
        if self.channels == 2 {
            self.right = Some(right as f32);
        }
        Some(left as f32)
    }
}

impl<S: Source<Item = f32>> Source for Downmix<S> {
    fn current_frame_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> u16 {
        self.channels
    }
    fn sample_rate(&self) -> u32 {
        self.inner.sample_rate()
    }
    fn total_duration(&self) -> Option<Duration> {
        self.inner.total_duration()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rodio::buffer::SamplesBuffer;

    fn samples(count: u16, values: Vec<f32>) -> SamplesBuffer<f32> {
        SamplesBuffer::new(count, 44100, values)
    }

    #[test]
    fn mono_contains_the_left_and_right_channels_at_equal_levels() {
        let stereo = samples(2, vec![1.0, 0.0, 0.0, 1.0, 1.0, 1.0, 0.2, -0.2]);
        let folded = Downmix::new(stereo, None, 1).unwrap();
        assert_eq!(folded.channels(), 1);
        assert_eq!(folded.sample_rate(), 44100);
        assert_eq!(folded.collect::<Vec<_>>(), [0.5, 0.5, 1.0, 0.0]);
    }

    #[test]
    fn preserves_every_sample_when_no_fold_is_needed() {
        for (src, out) in [(1, 2), (2, 2), (2, 8), (6, 6), (6, 8), (8, 8)] {
            let frame: Vec<_> = (0..src).map(|k| k as f32 * 0.122).collect();
            let original = Downmix::new(samples(src, frame.clone()), None, out)
                .err()
                .unwrap();
            assert!(original.eq(frame));
        }
    }

    #[test]
    fn different_four_channel_layouts_have_different_routing() {
        let with_centre =
            Channels::FRONT_LEFT | Channels::FRONT_RIGHT | Channels::FRONT_CENTRE | Channels::LFE1;
        let values = vec![0.0, 0.0, 0.75, 0.0, 0.0, 0.0, 0.0, 0.75];
        let quad = Downmix::new(samples(4, values.clone()), None, 2)
            .unwrap()
            .collect::<Vec<_>>();
        let cinema = Downmix::new(samples(4, values), Some(with_centre), 2)
            .unwrap()
            .collect::<Vec<_>>();
        assert!(quad[0] > 0.2 && cinema[0] > 0.2);
        assert_eq!(quad, [quad[0], 0.0, 0.0, quad[0]]);
        assert_eq!(cinema, [cinema[0], cinema[0], 0.0, 0.0]);
    }

    #[test]
    fn identical_full_scale_channels_do_not_overload_smaller_outputs() {
        for src in 2..=8 {
            for out in 1..=2.min(src - 1) {
                let mut frame = vec![1.0; usize::from(src)];
                frame.extend(vec![-1.0; usize::from(src)]);
                let signal = Downmix::new(samples(src, frame), None, out)
                    .unwrap()
                    .collect::<Vec<_>>();
                assert_eq!(signal.len(), usize::from(out) * 2);
                for (i, s) in signal.iter().enumerate() {
                    let reference = if i < usize::from(out) { 1.0 } else { -1.0 };
                    assert!(
                        (*s - reference).abs() < 2e-6 && s.abs() <= 1.0,
                        "{src}→{out} got {s}"
                    );
                }
            }
        }
    }
}
