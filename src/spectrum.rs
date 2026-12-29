use std::f32::consts::TAU;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use symphonia::core::dsp::{complex::Complex, fft::Fft};

#[derive(Default)]
pub(crate) struct Spectrum {
    pub(crate) active: AtomicBool,
    sources: Mutex<Vec<Reading>>,
}

struct Signal {
    samples: Box<[AtomicU64]>,
    cursor: AtomicUsize,
    beginning: AtomicUsize,
    rate: u32,
}

impl Signal {
    pub(crate) fn push(&self, left: f32, right: f32) {
        let index = self.cursor.load(Ordering::Relaxed);
        let packed = u64::from(left.to_bits()) | (u64::from(right.to_bits()) << 32);
        self.samples[index & (self.samples.len() - 1)].store(packed, Ordering::Relaxed);
        self.cursor.store(index.wrapping_add(1), Ordering::Release);
    }

    pub(crate) fn reset(&self) {
        self.beginning
            .store(self.cursor.load(Ordering::Relaxed), Ordering::Release);
    }
}

pub(crate) struct Input {
    signal: Arc<Signal>,
    frame: [f32; 2],
    running: bool,
}

impl Input {
    pub(crate) fn sample(
        &mut self,
        active: bool,
        channel: usize,
        channels: usize,
        value: f32,
        right: Option<f32>,
    ) {
        if !active {
            if self.running {
                self.reset();
            }
            return;
        }
        self.running = true;
        if let Some(right) = right {
            self.signal.push(value, right);
        } else if channels == 1 {
            self.signal.push(value, value);
        } else if channels == 2 {
            if channel == 0 {
                self.frame[0] = value;
            } else {
                self.signal.push(self.frame[0], value);
            }
        } else {
            if channel == 0 {
                self.frame = [0.; 2];
            }
            self.frame[channel % 2] += value;
            if channel + 1 == channels {
                self.signal.push(
                    self.frame[0] / channels.div_ceil(2) as f32,
                    self.frame[1] / (channels / 2) as f32,
                );
            }
        }
    }

    pub(crate) fn reset(&mut self) {
        self.running = false;
        self.frame = [0.; 2];
        self.signal.reset();
    }
}

struct Reading {
    signal: Weak<Signal>,
    plan: Option<Transform>,
    last: usize,
    energy: [f32; 3],
}

struct Transform {
    fft: Fft,
    bins: Vec<Complex>,
    window: Vec<f32>,
    edges: [usize; 3],
    norm: f32,
}

impl Transform {
    fn new(rate: u32, n: usize) -> Self {
        let window: Vec<_> = (0..n)
            .map(|i| {
                let x = TAU * i as f32 / n as f32;
                0.42 - 0.5 * x.cos() + 0.08 * (2.0 * x).cos()
            })
            .collect();
        let norm = 0.5 / (n as f32 * window.iter().map(|w| w * w).sum::<f32>());
        let end = n / 2 + 1;
        let edge = |hz: usize| (hz * n).div_ceil(rate as usize).min(end);
        Self {
            fft: Fft::new(n),
            bins: vec![Complex::default(); n],
            window,
            edges: [edge(250), edge(2000), end],
            norm,
        }
    }

    fn energy(&mut self, signal: &Signal, end: usize, beginning: usize) -> [f32; 3] {
        let n = self.bins.len();
        let missing = n.saturating_sub(end.wrapping_sub(beginning));
        self.bins[..missing].fill(Complex::default());
        let start = end.wrapping_sub(n);
        for i in missing..n {
            let frame = signal.samples[start.wrapping_add(i) & (signal.samples.len() - 1)]
                .load(Ordering::Relaxed);
            let weight = self.window[i];
            self.bins[i] = Complex::new(
                f32::from_bits(frame as u32) * weight,
                f32::from_bits((frame >> 32) as u32) * weight,
            );
        }
        self.fft.fft_inplace(&mut self.bins);
        let power = |k: usize| {
            let v = self.bins[k];
            v.re * v.re + v.im * v.im
        };
        let mut first = 0;
        self.edges.map(|next| {
            let mut sum = 0.0;
            for k in first..next {
                sum += power(k);
                if k != 0 && k != n / 2 {
                    sum += power(n - k);
                }
            }
            first = next;
            sum * self.norm
        })
    }
}

impl Spectrum {
    pub(crate) fn input(&self, rate: u32) -> Input {
        Input {
            signal: self.signal(rate),
            running: false,
            frame: [0.; 2],
        }
    }

    fn signal(&self, rate: u32) -> Arc<Signal> {
        let rate = rate.max(1);
        let n = rate.div_ceil(48).next_power_of_two().clamp(256, 8192) as usize;
        let signal = Arc::new(Signal {
            samples: (0..2 * n).map(|_| AtomicU64::default()).collect(),
            cursor: AtomicUsize::default(),
            beginning: AtomicUsize::default(),
            rate,
        });
        let mut sources = self.sources.lock().unwrap();
        sources.retain(|entry| entry.signal.strong_count() != 0);
        sources.push(Reading {
            signal: Arc::downgrade(&signal),
            plan: None,
            last: 0,
            energy: [0.0; 3],
        });
        signal
    }

    pub(crate) fn bands(&self, gain: f32) -> [f32; 3] {
        if !gain.is_finite() || gain <= 0.0 {
            return [0.0; 3];
        }
        let mut energy = [0.0; 3];
        let mut sources = self.sources.lock().unwrap();
        sources.retain_mut(|entry| {
            let Some(signal) = entry.signal.upgrade() else {
                return false;
            };
            let beginning = signal.beginning.load(Ordering::Acquire);
            let end = signal.cursor.load(Ordering::Acquire);
            if end == beginning {
                entry.last = end;
                return true;
            }
            if entry.last != end {
                let plan = entry
                    .plan
                    .get_or_insert_with(|| Transform::new(signal.rate, signal.samples.len() / 2));
                entry.energy = plan.energy(&signal, end, beginning);
                entry.last = end;
            }
            for (sum, add) in energy.iter_mut().zip(entry.energy) {
                if add.is_finite() {
                    *sum += add;
                }
            }
            true
        });
        energy.map(|power: f32| {
            ((10.0 * (power * gain * gain).log10() + 72.0) / 56.0).clamp(0.0, 1.0)
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wave_spectrum_uses_latest_samples_and_output_gain() {
        let spectrum = Spectrum::default();
        let signal = spectrum.signal(48000);
        assert_eq!(spectrum.bands(1.0), [0.0; 3]);
        for _ in 0..signal.samples.len() + 32 {
            signal.push(0.1, 0.1);
        }
        let playing = spectrum.bands(1.0);
        assert!(playing[0] > 0.9);
        assert!(spectrum.bands(0.1)[0] < playing[0]);
        assert_eq!(spectrum.bands(0.0), [0.0; 3]);
        for _ in 0..signal.samples.len() / 2 {
            signal.push(0.0, 0.0);
        }
        assert_eq!(spectrum.bands(1.0), [0.0; 3]);
    }

    fn tone(signal: &Signal, hz: u32, phase: f32) {
        for i in 0..signal.samples.len() {
            let x = (TAU * i as f32 * hz as f32 / signal.rate as f32).sin() * 0.1;
            signal.push(x, x * phase);
        }
    }

    #[test]
    fn bass_mids_and_treble_are_distinct_at_each_sample_rate_including_opposite_stereo_phase() {
        for rate in [
            8000, 16000, 22050, 32000, 44100, 48000, 88200, 96000, 192000,
        ] {
            let spectrum = Spectrum::default();
            let signal = spectrum.signal(rate);
            for (hz, band) in [
                (55, 0),
                (100, 0),
                (170, 0),
                (600, 1),
                (1000, 1),
                (1500, 1),
                (2400, 2),
                (3000, 2),
                (3500, 2),
            ] {
                tone(&signal, hz, 1.);
                let levels = spectrum.bands(0.5);
                assert!(levels[band] > 0.7, "{hz}/{rate} {levels:?}");
                for (i, &other) in levels.iter().enumerate() {
                    if i != band {
                        assert!(other + 0.35 < levels[band], "{hz}/{rate} {levels:?}");
                    }
                }
                tone(&signal, hz, -1.);
                let inverted = spectrum.bands(0.5);
                assert!((levels[band] - inverted[band]).abs() < 0.0001);
            }
        }
    }

    #[test]
    fn a_prepared_or_stopped_deck_does_not_change_the_playing_decks_rate() {
        let spectrum = Spectrum::default();
        let a = spectrum.signal(48000);
        tone(&a, 100, 1.);
        let first = spectrum.bands(1.);
        let b = spectrum.signal(192000);
        assert_eq!(spectrum.bands(1.), first);
        tone(&b, 1100, 1.);
        let together = spectrum.bands(1.);
        assert!(together[0] > 0.8 && together[1] > 0.8 && together[2] < 0.1);
        drop(b);
        assert_eq!(spectrum.bands(1.), first);
        a.reset();
        assert_eq!(spectrum.bands(1.), [0.; 3]);
        drop(a);
        assert_eq!(spectrum.bands(1.), [0.; 3]);
        assert!(spectrum.sources.lock().unwrap().is_empty());
    }
}
