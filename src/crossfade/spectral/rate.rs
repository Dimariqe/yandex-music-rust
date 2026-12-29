pub(in crate::crossfade) fn resample(pcm: &[f32], channels: usize, from: u32, to: u32) -> Vec<f32> {
    if pcm.is_empty() || !(1..=2).contains(&channels) {
        return Vec::new();
    }
    Resampler::new(from, to).convert(pcm, channels)
}

pub(in crate::crossfade) struct Resampler {
    from: u32,
    to: u32,
    radius: usize,
    phases: usize,
    table: Vec<f32>,
}

impl Resampler {
    pub(in crate::crossfade) fn new(from: u32, to: u32) -> Self {
        if from == to || from == 0 || to == 0 {
            return Self {
                from,
                to,
                radius: 0,
                phases: 0,
                table: Vec::new(),
            };
        }
        let (mut a, mut b) = (from, to);
        while b != 0 {
            (a, b) = (b, a % b);
        }
        let phases = (to / a).min(2048) as usize;
        let bandwidth = (f64::from(to) / f64::from(from)).min(1.0);
        let radius = ((64.0 / bandwidth).ceil() as usize)
            .min(1024)
            .next_multiple_of(4);
        let taps = 2 * radius;
        let mut table = vec![0.0; taps * phases];
        for (phase, filter) in table.chunks_exact_mut(taps).enumerate() {
            let fraction = phase as f64 / phases as f64;
            let mut sum = 0.0;
            for (i, v) in filter.iter_mut().enumerate() {
                let at = i as f64 + 1.0 - radius as f64 - fraction;
                let x = std::f64::consts::PI * at;
                let angle = x / radius as f64;
                let z = x * bandwidth * 0.955;
                let sinc = if z.abs() < 1e-8 { 1.0 } else { z.sin() / z };
                let weight = sinc * (0.42 + 0.5 * angle.cos() + 0.08 * (2.0 * angle).cos());
                *v = weight as f32;
                sum += weight;
            }
            for v in filter {
                *v /= sum as f32;
            }
        }

        Self {
            from,
            to,
            radius,
            phases,
            table,
        }
    }
    pub(in crate::crossfade) fn convert(&self, pcm: &[f32], channels: usize) -> Vec<f32> {
        let Self {
            from,
            to,
            radius,
            phases,
            ref table,
        } = *self;
        if from == 0 || to == 0 || !(1..=2).contains(&channels) {
            return Vec::new();
        }
        if from == to {
            return pcm.to_vec();
        }
        let frames = pcm.len() / channels;
        if frames == 0 {
            return Vec::new();
        }
        let count = (frames as f64 * f64::from(to) / f64::from(from)).round() as usize;
        let taps = radius * 2;
        let left = (radius - 1) * channels;
        let right = (radius + 1) * channels;
        let width = taps * channels;
        let edge = (width + channels).min(pcm.len());
        let mut front = Vec::with_capacity(left + edge + right);
        for _ in 1..radius {
            front.extend_from_slice(&pcm[..channels]);
        }
        front.extend_from_slice(&pcm[..edge]);
        let mut back = Vec::new();
        if edge < pcm.len() {
            back.reserve(edge + right);
            back.extend_from_slice(&pcm[pcm.len() - edge..]);
        }
        let end = if edge == pcm.len() {
            &mut front
        } else {
            &mut back
        };
        for _ in 0..=radius {
            end.extend_from_slice(&pcm[pcm.len() - channels..]);
        }
        let mut output = vec![0.0; count * channels];
        let scale = u64::from(to);
        let advance = (from / to) as usize;
        let step = u64::from(from % to) * phases as u64;
        let delta = (step / scale) as usize;
        let remainder = step % scale;
        let mut error = scale / 2;
        let mut start = 0usize;
        let mut phase = 0usize;
        for pair in output.chunks_exact_mut(channels) {
            let filter = &table[phase * taps..(phase + 1) * taps];
            let position = start * channels;
            let signal = if position < left || back.is_empty() {
                &front[position..position + width]
            } else {
                let offset = position - left;
                if offset + width <= pcm.len() {
                    &pcm[offset..offset + width]
                } else {
                    let k = offset - (pcm.len() - edge);
                    &back[k..k + width]
                }
            };
            error += remainder;
            phase += delta + usize::from(error >= scale);
            if error >= scale {
                error -= scale;
            }
            start += advance + usize::from(phase >= phases);
            if phase >= phases {
                phase -= phases;
            }
            let mut sums = [[0.0_f32; 8]; 2];
            if channels == 1 {
                for (x, w) in signal
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .zip(filter.as_chunks::<8>().0)
                {
                    for j in 0..8 {
                        sums[0][j] += x[j] * w[j];
                    }
                }
            } else {
                for (x, w) in signal
                    .as_chunks::<16>()
                    .0
                    .iter()
                    .zip(filter.as_chunks::<8>().0)
                {
                    for j in 0..8 {
                        sums[0][j] += x[j * 2] * w[j];
                        sums[1][j] += x[j * 2 + 1] * w[j];
                    }
                }
            }
            for (x, sum) in pair.iter_mut().zip(sums) {
                *x = sum.into_iter().sum();
            }
        }
        output
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn steep_transition_band_keeps_the_highs_and_rejects_foldover() {
        for (rate, out) in [(44100, 16000), (48000, 44100), (96000, 44100)] {
            let tone =
                |i: u32, f: f64| (std::f64::consts::TAU * f * i as f64 / rate as f64).sin() as f32;
            let source: Vec<_> = (0..rate)
                .flat_map(|i| {
                    [
                        tone(i, 0.455 * f64::from(out)),
                        tone(i, 0.51 * f64::from(out)),
                    ]
                })
                .collect();
            let audio = resample(&source, 2, rate, out);
            let pow = |ch: usize| {
                audio.as_chunks::<2>().0[256..out as usize - 256]
                    .iter()
                    .map(|x| x[ch].powi(2))
                    .sum::<f32>()
                    / (out - 512) as f32
            };
            assert!((pow(0) - 0.5).abs() < 0.001);
            assert!(pow(1) < 1e-6);
        }
    }

    #[test]
    fn reusing_a_filter_preserves_independent_clip_edges_and_fractional_positions() {
        for (from, to) in [
            (44_100, 16_000),
            (96_000, 44_100),
            (47_999, 44_100),
            (8_000, 44_100),
        ] {
            let filter = Resampler::new(from, to);
            for (channels, len) in [(1, 3), (2, 721), (1, 7001), (2, 17)] {
                let samples: Vec<_> = (0..channels * len)
                    .map(|i| ((i * 37 + 3) % 91) as f32 / 64. - 0.7)
                    .collect();
                let result = filter.convert(&samples, channels);
                let scale = u64::from(to);
                let phases = filter.phases as u64;
                let width = 2 * filter.radius;
                assert_eq!(
                    result.len(),
                    (len as f64 * f64::from(to) / f64::from(from)).round() as usize * channels
                );
                for (i, pair) in result.chunks_exact(channels).enumerate() {
                    let pos = i as u64 * u64::from(from);
                    let rounded = (pos % scale * phases + scale / 2) / scale;
                    let first =
                        (pos / scale + rounded / phases) as isize + 1 - filter.radius as isize;
                    let start = (rounded % phases) as usize * width;
                    let weights = &filter.table[start..start + width];
                    for (ch, sample) in pair.iter().enumerate() {
                        let mut sums = [0.0f32; 8];
                        for (j, &w) in weights.iter().enumerate() {
                            let k = (first + j as isize).clamp(0, len as isize - 1) as usize;
                            sums[j % 8] += samples[k * channels + ch] * w;
                        }
                        assert_eq!(
                            *sample,
                            sums.into_iter().sum::<f32>(),
                            "{from}/{to} {i}:{ch}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn keeps_positions_and_dc_for_short_irregular_and_stereo_inputs() {
        for rate in [8000, 22050, 44100, 47999, 48000, 96000] {
            for out in [16000, 22050, 44100, 48000] {
                let mut signal = vec![0.0; rate as usize * 2];
                signal[(rate / 2 * 2) as usize] = 1.0;
                let x = resample(&signal, 2, rate, out);
                let peak = x
                    .iter()
                    .enumerate()
                    .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
                    .unwrap()
                    .0;
                assert!(peak.abs_diff(out as usize) <= 2);
                assert!(x.iter().skip(1).step_by(2).all(|&x| x == 0.0));
                for len in [1, 3, 111] {
                    let y = resample(&vec![0.25; len], 1, rate, out);
                    assert_eq!(
                        y.len(),
                        (len as f64 * out as f64 / rate as f64).round() as usize
                    );
                    assert!(y.iter().all(|v| (*v - 0.25).abs() < 2e-6));
                }
            }
        }
    }
}
