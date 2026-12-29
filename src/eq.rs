//! Эквалайзер из «Настроек звука»: предусиление и 10 пиковых фильтров ±12 дБ.

use rodio::source::SeekError;
use rodio::Source;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const DEFAULT_Q: f32 = 1.4;
pub const FREQS: [f32; 10] = [60.0, 170.0, 310.0, 600.0, 1000.0, 3000.0, 6000.0, 12000.0, 14000.0, 16000.0];

/// Пресеты в порядке выпадающего списка. Первый — «Своя настройка».
pub const PRESETS: [(&str, [f32; 10]); 19] = [
    ("Своя настройка", [0.0; 10]),
    ("По умолчанию", [0.0; 10]),
    ("Классическая музыка", [-0.5, -0.5, -0.5, -0.5, -0.5, -0.5, -3.5, -3.5, -3.5, -4.5]),
    ("Клубная музыка", [-0.5, -0.5, 4.0, 2.5, 2.5, 2.5, 1.5, -0.5, -0.5, -0.5]),
    ("Танцевальная музыка", [4.5, 3.5, 1.0, -0.5, -0.5, -2.5, -3.5, -3.5, -0.5, -0.5]),
    ("Усиление НЧ", [4.0, 4.5, 4.5, 2.5, 0.5, -2.0, -4.0, -5.0, -5.5, -5.5]),
    ("Усиление НЧ и ВЧ", [3.5, 2.5, -0.5, -3.5, -2.0, 0.5, 4.0, 5.5, 6.0, 6.0]),
    ("Усиление ВЧ", [-4.5, -4.5, -4.5, -2.0, 1.0, 5.5, 8.0, 8.0, 8.0, 8.0]),
    ("Колонки ноутбука", [2.0, 5.5, 2.5, -1.5, -1.0, 0.5, 2.0, 4.5, 6.0, 7.0]),
    ("Большой зал", [5.0, 5.0, 2.5, 2.5, -0.5, -2.0, -2.0, -2.0, -0.5, -0.5]),
    ("Концерт", [-2.0, -0.5, 2.0, 2.5, 2.5, 2.5, 2.0, 1.0, 1.0, 1.0]),
    ("Вечеринка", [3.5, 3.5, -0.5, -0.5, -0.5, -0.5, -0.5, -0.5, 3.5, 3.5]),
    ("Поп", [-0.5, 2.0, 3.5, 4.0, 2.5, -0.5, -1.0, -1.0, -0.5, -0.5]),
    ("Регги", [-0.5, -0.5, -0.5, -2.5, -0.5, 3.0, 3.0, -0.5, -0.5, -0.5]),
    ("Рок", [4.0, 2.0, -2.5, -4.0, -1.5, 2.0, 4.0, 5.5, 5.5, 5.5]),
    ("Ска", [-1.0, -2.0, -2.0, -0.5, 2.0, 2.5, 4.0, 4.5, 5.5, 4.5]),
    ("Мягкое звучание", [2.0, 0.5, -0.5, -1.0, -0.5, 2.0, 4.0, 4.5, 5.5, 6.0]),
    ("Софт-рок", [2.0, 2.0, 1.0, -0.5, -2.0, -2.5, -1.5, -0.5, 1.0, 4.0]),
    ("Техно", [4.0, 2.5, -0.5, -2.5, -2.0, -0.5, 4.0, 4.5, 4.5, 4.0]),
];

/// Настройки, общие для UI и аудиопотока.
pub struct EqParams {
    #[cfg(any(windows, target_os = "macos"))]
    pub(crate) spectrum: Arc<crate::spectrum::Spectrum>,
    values: Mutex<Values>,
    version: AtomicU64,
}

#[derive(Clone, Copy, PartialEq)]
struct Values {
    on: bool,
    preamp: f32,
    gains: [f32; 10],
    frequencies: [f32; 10],
    q: [f32; 10],
}

pub(crate) fn normalize(
    preamp: &mut f32,
    gains: &mut [f32; 10],
    frequencies: &mut [f32; 10],
    q: &mut [f32; 10],
) {
    fn limit(x: f32, low: f32, high: f32, default: f32) -> f32 {
        if x.is_finite() {
            x.clamp(low, high)
        } else {
            default
        }
    }
    *preamp = limit(*preamp, 0.5, 1.5, 1.0);
    for i in 0..10 {
        gains[i] = limit(gains[i], -12.0, 12.0, 0.0);
        frequencies[i] = limit(frequencies[i], 20.0, 20000.0, FREQS[i]);
        q[i] = limit(q[i], 0.3, 8.0, DEFAULT_Q);
    }
}

impl Default for EqParams {
    fn default() -> Self {
        EqParams {
            #[cfg(any(windows, target_os = "macos"))]
            spectrum: Default::default(),
            values: Mutex::new(Values {
                on: false,
                preamp: 1.0,
                gains: [0.0; 10],
                frequencies: FREQS,
                q: [DEFAULT_Q; 10],
            }),
            version: AtomicU64::new(1),
        }
    }
}

impl EqParams {
    /// `preamp` — множитель громкости 0,5…1,5, `gains` — дБ по полосам.
    pub fn set(
        &self,
        on: bool,
        preamp: f32,
        gains: &[f32; 10],
        frequencies: &[f32; 10],
        q: &[f32; 10],
    ) {
        let mut next = Values {
            on,
            preamp,
            gains: *gains,
            frequencies: *frequencies,
            q: *q,
        };
        normalize(
            &mut next.preamp,
            &mut next.gains,
            &mut next.frequencies,
            &mut next.q,
        );
        let mut current = self.values.lock().unwrap();
        if *current != next {
            *current = next;
            self.version.fetch_add(1, Ordering::Release);
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Biquad {
    b0: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

impl Biquad {
    #[inline]
    fn step(&self, y: f64, s: &mut [f64; 2]) -> f64 {
        let z = self.b0 * y + s[0];
        s[0] = self.a1 * (y - z) + s[1];
        s[1] = self.b2 * y - self.a2 * z;
        z
    }

    fn peaking(freq: f32, gain_db: f32, q: f32, rate: u32) -> Biquad {
        let a = 10f64.powf(f64::from(gain_db) / 40.0);
        let w = std::f64::consts::TAU * (f64::from(freq) / f64::from(rate)).min(0.45);
        let (sin, cos) = w.sin_cos();
        let alpha = sin / (2.0 * f64::from(q));
        let a0 = 1.0 + alpha / a;
        Biquad {
            b0: (1.0 + alpha * a) / a0,
            b2: (1.0 - alpha * a) / a0,
            a1: -2.0 * cos / a0,
            a2: (1.0 - alpha / a) / a0,
        }
    }
}

struct FilterBank {
    on: bool,
    preamp: f64,
    bands: Vec<Biquad>,
    state: Vec<[[f64; 2]; 10]>,
}

impl FilterBank {
    fn new(channels: usize) -> Self {
        Self {
            on: false,
            preamp: 1.0,
            bands: Vec::with_capacity(10),
            state: vec![[[0.0; 2]; 10]; channels],
        }
    }

    fn set(&mut self, values: Values, rate: u32) {
        self.on = values.on;
        self.preamp = f64::from(values.preamp);
        self.state.fill([[0.0; 2]; 10]);
        self.bands.clear();
        if self.on {
            for (i, gain) in values.gains.into_iter().enumerate() {
                if gain.abs() > 0.01 {
                    self.bands.push(Biquad::peaking(
                        values.frequencies[i],
                        gain,
                        values.q[i],
                        rate,
                    ));
                }
            }
        }
    }

    fn seed(&mut self, previous: &Self, channel: usize, signal: f32) {
        if self.bands == previous.bands {
            let ratio = self.preamp / previous.preamp;
            for (s, old) in self.state[channel].iter_mut().zip(previous.state[channel]) {
                *s = [old[0] * ratio, old[1] * ratio];
            }
        } else {
            for (f, s) in self.bands.iter().zip(&mut self.state[channel]) {
                *s = [(1.0 - f.b0) * f64::from(signal) * self.preamp; 2];
            }
        }
    }

    #[inline]
    fn pair(&mut self, left: f32, right: f32, pair: usize) -> [f32; 2] {
        let [l, r] = &mut self.state.as_chunks_mut::<2>().0[pair];
        let mut a = f64::from(left) * self.preamp;
        let mut b = f64::from(right) * self.preamp;
        for ((band, x), y) in self.bands.iter().zip(l).zip(r) {
            a = band.step(a, x);
            b = band.step(b, y);
        }
        [a as f32, b as f32]
    }

    #[inline]
    fn sample(&mut self, x: f32, channel: usize) -> f32 {
        if !self.on {
            return x;
        }
        let mut y = f64::from(x) * self.preamp;
        for (f, s) in self.bands.iter().zip(&mut self.state[channel]) {
            y = f.step(y, s);
        }
        y as f32
    }
}

struct Echo {
    delay: Vec<f32>,
    rate: usize,
    channels: usize,
    cursor: usize,
    filled: usize,
    length: usize,
    milliseconds: u16,
}

impl Echo {
    fn new(rate: u32, channels: u16) -> Self {
        let rate = rate as usize;
        let channels = usize::from(channels);
        let capacity = (rate * 511 / 1000 + 1) * channels;
        Self { delay: if channels <= 2 { vec![0.0; capacity] } else { Vec::new() }, rate, channels,
            cursor: 0, filled: 0, length: 0, milliseconds: 0 }
    }

    fn tap(&mut self, signal: f32, ms: u16, send: f32) -> f32 {
        if self.delay.is_empty() { return 0.0; }
        if self.milliseconds != ms {
            self.milliseconds = ms;
            self.length = ((self.rate * usize::from(ms) / 1000).max(1) * self.channels).min(self.delay.len());
            self.cursor = 0;
            self.filled = 0;
        }
        let repeat = if self.filled == self.length { self.delay[self.cursor] } else { 0.0 };
        self.delay[self.cursor] = signal * send + repeat * 0.34;
        self.cursor += 1;
        if self.cursor == self.length { self.cursor = 0; }
        self.filled = (self.filled + 1).min(self.length);
        repeat
    }
}

pub struct Eq<S> {
    inner: S,
    params: Arc<EqParams>,
    version: u64,
    current: FilterBank,
    previous: FilterBank,
    transition: u32,
    ramp: u32,
    poll: u32,
    until_poll: u32,
    fade: crate::crossfade::Envelope,
    frame: Vec<f32>,
    next: usize,
    filled: usize,
    peak_gain:f32,
    release:f32,
    mix_low: [f32; 8],
    mix_alpha: f32,
    mix_upper: [f32; 8],
    upper_alpha: f32,
    echo: Echo,
    #[cfg(any(windows, target_os = "macos"))]
    meter: crate::spectrum::Input,
}

impl<S: Source<Item = f32>> Eq<S> {
    pub fn new(inner: S, params: Arc<EqParams>, control: crate::crossfade::Control) -> Self {
        let fade = crate::crossfade::Envelope::new(control, inner.sample_rate());
        let mix_alpha = 1.0 - (-std::f32::consts::TAU * 160.0 / inner.sample_rate().max(1) as f32).exp();
        let upper_alpha = 1.0 - (-std::f32::consts::TAU * 2600.0 / inner.sample_rate().max(1) as f32).exp();
        let echo = Echo::new(inner.sample_rate(), inner.channels());
        let release=1.0-(-1.0/(0.18*inner.sample_rate().max(1) as f32)).exp();
        #[cfg(any(windows, target_os = "macos"))]
        let meter = params.spectrum.input(inner.sample_rate());
        let channels = usize::from(inner.channels().max(1));
        let rate = inner.sample_rate().max(1);
        let mut eq = Eq {
            current: FilterBank::new(channels),
            previous: FilterBank::new(channels),
            transition: 0,
            ramp: (rate.saturating_mul(12) / 1000).max(1),
            poll: (rate / 200).clamp(16, 1024),
            until_poll: 0,
            frame: vec![0.0; channels],
            next: 0,
            filled: 0,
            peak_gain: 1.0,
            release,
            inner,
            params,
            version: 0,
            fade,
            mix_low: [0.0; 8], mix_alpha, mix_upper: [0.0; 8], upper_alpha, echo,
            #[cfg(any(windows, target_os = "macos"))]
            meter,
        };
        eq.refresh(false);
        eq
    }

    pub(crate) fn handoff(&mut self, previous: crate::crossfade::Control) {
        self.fade.handoff(previous);
    }

    fn refresh(&mut self, animate: bool) {
        let version = self.params.version.load(Ordering::Acquire);
        if self.version == version {
            return;
        }
        let Ok(next) = self.params.values.try_lock() else {
            return;
        };
        let settings = *next;
        self.version = self.params.version.load(Ordering::Relaxed);
        drop(next);
        std::mem::swap(&mut self.current, &mut self.previous);
        self.current.set(settings, self.inner.sample_rate().max(1));
        if animate && (self.current.on || self.previous.on) {
            self.transition = self.ramp;
        }
    }

    fn sample(&mut self, x: f32, ch: usize, gain: f32, blend: f32) -> f32 {
        if self.transition == self.ramp {
            self.current.seed(&self.previous, ch, x);
        }
        let mut y = self.current.sample(x, ch);
        if self.transition != 0 {
            let old = self.previous.sample(x, ch);
            y = old + (y - old) * blend;
        }
        let dry = y;
        y *= gain;
        if ch < self.mix_low.len() && (self.fade.low_delta != 0.0 || self.fade.mid_delta != 0.0 || self.fade.echo_ms != 0) {
            self.mix_low[ch] += self.mix_alpha * (dry - self.mix_low[ch]);
            self.mix_upper[ch] += self.upper_alpha * (dry - self.mix_upper[ch]);
            y += self.fade.low_delta * self.mix_low[ch] + self.fade.mid_delta * self.mix_upper[ch];
            if self.fade.echo_ms > 0 {
                let band = self.mix_upper[ch] - self.mix_low[ch];
                y += self.echo.tap(band, self.fade.echo_ms, self.fade.echo_send) * self.fade.echo_wet;
            } else { self.echo.milliseconds = 0; }
        }
        y * self.fade.headroom
    }

    #[inline]
    fn fill_frame(&mut self) -> Option<()> {
        let first = self.inner.next()?;
        if self.until_poll == 0 && self.transition == 0 {
            self.refresh(true);
            if self.current.on {
                for channel in &mut self.current.state {
                    for s in &mut channel[..self.current.bands.len()] {
                        if s[0].abs().max(s[1].abs()) < 1e-24 {
                            *s = [0.0; 2];
                        }
                    }
                }
            }
            self.until_poll = self.poll;
        }
        self.until_poll = self.until_poll.saturating_sub(1);
        let blend = if self.transition != 0 {
            let t = 1.0 - self.transition as f32 / self.ramp as f32;
            t * t * (3.0 - 2.0 * t)
        } else {
            1.0
        };
        let gain = self.fade.frame();
        let channels = self.frame.len();
        self.filled = 1;
        let simple_gain = self.transition == 0
            && self.fade.low_delta == 0.0
            && self.fade.mid_delta == 0.0
            && self.fade.echo_ms == 0;
        if simple_gain && !self.current.on {
            self.frame[0] = first * gain * self.fade.headroom;
            for sample in &mut self.frame[1..] {
                let Some(x) = self.inner.next() else { break };
                *sample = x * gain * self.fade.headroom;
                self.filled += 1;
            }
        } else if simple_gain && channels >= 2 {
            self.filled = 0;
            for (i, pair) in self.frame.chunks_mut(2).enumerate() {
                let Some(left) = (if i == 0 {
                    Some(first)
                } else {
                    self.inner.next()
                }) else {
                    break;
                };
                if pair.len() == 2 {
                    if let Some(right) = self.inner.next() {
                        let [a, b] = self.current.pair(left, right, i);
                        pair[0] = a * gain * self.fade.headroom;
                        pair[1] = b * gain * self.fade.headroom;
                        self.filled += 2;
                        continue;
                    }
                }
                pair[0] = self.current.sample(left, 2 * i) * gain * self.fade.headroom;
                self.filled += 1;
                break;
            }
        } else {
            self.frame[0] = self.sample(first, 0, gain, blend);
            for i in 1..channels {
                let Some(x) = self.inner.next() else { break };
                self.frame[i] = self.sample(x, i, gain, blend);
                self.filled += 1;
            }
        }
        let frame = &mut self.frame[..self.filled];
        if self.current.on || self.transition != 0 {
            let peak = if let [left, right] = frame {
                left.abs().max(right.abs())
            } else {
                frame.iter().map(|s| s.abs()).fold(0.0, f32::max)
            };
            self.peak_gain += (1.0 - self.peak_gain) * self.release;
            let mut level = if self.current.on {
                self.peak_gain
            } else {
                self.peak_gain + (1.0 - self.peak_gain) * blend
            };
            let ceiling = if self.current.on {
                0.94
            } else {
                0.94 + blend * 0.06
            };
            if peak * level > ceiling {
                self.peak_gain = ceiling / peak;
                level = self.peak_gain;
            }
            if level != 1.0 {
                for sample in &mut *frame {
                    *sample *= level;
                }
            }
        }
        self.transition = self.transition.saturating_sub(1);
        if !self.current.on && self.transition == 0 {
            self.peak_gain = 1.0;
        }
        #[cfg(any(windows, target_os = "macos"))]
        {
            let active = self.params.spectrum.active.load(Ordering::Relaxed);
            if active && channels > 2 {
                for (i, &v) in frame.iter().enumerate() {
                    self.meter.sample(true, i, channels, v, None);
                }
            } else {
                self.meter
                    .sample(active, 0, channels, frame[0], frame.get(1).copied());
            }
        }
        self.next = 0;
        Some(())
    }
}

impl<S: Source<Item = f32>> Iterator for Eq<S> {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if self.next == self.filled {
            self.fill_frame()?;
        }
        let sample = self.frame[self.next];
        self.next += 1;
        Some(sample)
    }
}

impl<S: Source<Item = f32>> Source for Eq<S> {
    fn current_frame_len(&self) -> Option<usize> {
        self.inner
            .current_frame_len()
            .map(|n| n.saturating_add(self.filled - self.next))
    }

    fn channels(&self) -> u16 {
        self.inner.channels()
    }

    fn sample_rate(&self) -> u32 {
        self.inner.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.inner.total_duration()
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        self.inner.try_seek(pos)?;
        self.next = 0;
        self.filled = 0;
        self.transition = 0;
        self.until_poll = 0;
        self.peak_gain = 1.0;
        self.current.state.fill([[0.0; 2]; 10]);
        self.mix_low.fill(0.0);
        self.mix_upper.fill(0.0);
        self.echo.milliseconds = 0;
        #[cfg(any(windows, target_os = "macos"))]
        self.meter.reset();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rodio::buffer::SamplesBuffer;

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn spectrum_follows_stereo_and_filtering_without_modifying_a_single_sample() {
        for on in [false, true] {
            for channels in [1, 2, 6] {
                let samples: Vec<_> = (0..4800)
                    .flat_map(|frame| {
                        let x = 0.2 * (std::f32::consts::TAU * frame as f32 / 48.).sin();
                        (0..channels).map(move |i| if i % 2 == 0 { x } else { -x })
                    })
                    .collect();
                let params = Arc::new(EqParams::default());
                let mut gains = [0.; 10];
                gains[5] = 3.;
                params.set(on, 1.0, &gains, &FREQS, &[1.; 10]);
                let make = || {
                    Eq::new(
                        SamplesBuffer::new(channels, 48000, samples.clone()),
                        params.clone(),
                        Default::default(),
                    )
                };
                let baseline: Vec<_> = make().collect();
                let mut stream = make();
                params.spectrum.active.store(true, Ordering::Relaxed);
                let half = baseline.len() / 2;
                let output: Vec<_> = stream.by_ref().take(half).collect();
                assert_eq!(baseline[..half], output);
                let bands = params.spectrum.bands(1.);
                assert!(
                    bands[1] > 0.75 && bands[0] < 0.15 && bands[2] < 0.15,
                    "{channels} {on} {bands:?}"
                );
                params.spectrum.active.store(false, Ordering::Relaxed);
                assert_eq!(baseline[half..], stream.by_ref().collect::<Vec<_>>());
                assert_eq!(params.spectrum.bands(1.), [0.; 3]);
            }
        }
    }

    #[test]
    fn paired_filters_keep_independent_state_and_a_short_final_frame() {
        let rate = 48000;
        for channels in [1, 2, 3, 6, 8] {
            let params = Arc::new(EqParams::default());
            params.set(true, 1.08, &PRESETS[4].1, &FREQS, &[DEFAULT_Q; 10]);
            let mut reference = FilterBank::new(channels);
            reference.set(*params.values.lock().unwrap(), rate);
            let input: Vec<_> = (0..581 * channels - 1)
                .map(|i| {
                    let ch = i % channels;
                    let frame = (i / channels) as f32;
                    (frame * (0.081 + ch as f32 * 0.171)).sin() * 0.02
                })
                .collect();
            let expected: Vec<_> = input
                .iter()
                .enumerate()
                .map(|(i, &x)| reference.sample(x, i % channels))
                .collect();
            let source = SamplesBuffer::new(channels as u16, rate, input);
            let actual: Vec<_> = Eq::new(source, params, Default::default()).collect();
            assert_eq!(expected, actual, "{channels} channels");
        }
    }

    #[test]
    fn preamp_changes_smoothly_at_the_same_time_on_every_channel() {
        for (rate, channels) in [(8000, 1), (44100, 2), (48000, 6), (96000, 8)] {
            let params = Arc::new(EqParams::default());
            let update = |on, gain| params.set(on, gain, &[0.0; 10], &FREQS, &[DEFAULT_Q; 10]);
            update(true, 0.5);
            let block = rate as usize / 20 * channels as usize;
            let source = SamplesBuffer::new(channels, rate, vec![0.25; block * 3]);
            let mut eq = Eq::new(source, params.clone(), Default::default());
            assert!(eq.by_ref().take(block).all(|s| s == 0.125));
            for (on, from, to) in [(true, 0.125, 0.375), (false, 0.375, 0.25)] {
                update(on, 1.5);
                let out = eq.by_ref().take(block).collect::<Vec<_>>();
                assert_eq!(out.len(), block);
                assert_eq!(out[0], from);
                assert!(out[block / 2..].iter().all(|&s| s == to));
                for frame in out.chunks_exact(usize::from(channels)) {
                    assert!(frame.iter().all(|&s| s == frame[0]));
                }
                assert!(out.windows(2).all(|x| (x[1] - x[0]).abs() < 0.005));
            }
        }
    }

    #[test]
    fn retuning_an_active_resonant_filter_keeps_the_waveform_continuous() {
        let params = Arc::new(EqParams::default());
        let update = |freq| {
            let mut gains = [0.0; 10];
            gains[0] = 12.0;
            let mut centers = FREQS;
            centers[0] = freq;
            params.set(true, 1.0, &gains, &centers, &[4.0; 10]);
        };
        update(47.0);
        let samples: Vec<_> = (0..48000)
            .map(|i| 0.2 * (std::f32::consts::TAU * 47.0 * i as f32 / 48000.0).sin())
            .collect();
        let mut eq = Eq::new(
            SamplesBuffer::new(1, 48000, samples),
            params.clone(),
            Default::default(),
        );
        let mut previous = 0.0;
        for i in 0..48000 {
            if i > 0 && i % 6800 == 0 {
                update(if i % 13600 == 0 { 47.0 } else { 7210.0 });
            }
            let value = eq.next().unwrap();
            assert!((value - previous).abs() < 0.01);
            previous = value;
        }
    }

    #[test]
    fn sub_bass_gain_stays_accurate_at_high_sample_rates() {
        for rate in [44100, 192000, 384000] {
            let params = Arc::new(EqParams::default());
            let mut gains = [0.0; 10];
            let mut freq = FREQS;
            gains[0] = 12.0;
            freq[0] = 20.0;
            params.set(true, 1.0, &gains, &freq, &[1.4; 10]);
            let input: Vec<_> = (0..rate)
                .map(|i| {
                    (0.1 * (std::f64::consts::TAU * 20.0 * f64::from(i) / f64::from(rate)).sin())
                        as f32
                })
                .collect();
            let eq = Eq::new(
                SamplesBuffer::new(1, rate, input),
                params,
                Default::default(),
            );
            let power: f64 = eq
                .skip(rate as usize / 2)
                .map(|x| f64::from(x).powi(2))
                .sum();
            let db = 10.0 * (power * 400.0 / f64::from(rate)).log10();
            assert!((db - 12.0).abs() < 0.01, "{rate} Hz, {db} dB");
        }
    }

    #[test]
    fn invalid_knob_values_and_a_loud_last_channel_cannot_corrupt_a_frame() {
        for channels in [3, 6, 8] {
            let params = Arc::new(EqParams::default());
            params.set(
                true,
                1.5,
                &[f32::NAN; 10],
                &[f32::INFINITY; 10],
                &[f32::NAN; 10],
            );
            let source: Vec<_> = (1..=channels)
                .map(|v| f32::from(v) / f32::from(channels))
                .collect();
            let mut stream = Eq::new(
                SamplesBuffer::new(channels, 48000, source.clone()),
                params,
                Default::default(),
            );
            let first = stream.next().unwrap();
            assert!(first.is_finite());
            let gain = first / source[0];
            assert!((0.9..0.96).contains(&gain));
            let others = stream.collect::<Vec<_>>();
            assert_eq!(others.len() + 1, usize::from(channels));
            for (&actual, &input) in others.iter().zip(&source[1..]) {
                assert!((actual - input * gain).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn louder_right_channel_does_not_move_the_stereo_image() {
        let params = Arc::new(EqParams::default());
        params.set(true, 1.5, &[0.0; 10], &FREQS, &[1.0; 10]);
        let source = SamplesBuffer::new(2, 48000, vec![0.25, 1.0, -0.5, -0.125]);
        let output: Vec<_> = Eq::new(source, params, Default::default()).collect();
        assert_eq!(output.len(), 4);
        assert!(output[1] > 0.9 && output[1] < 0.96);
        assert_eq!(output[0] * 4.0, output[1]);
        assert_eq!(output[3] * 4.0, output[2]);
    }

    #[test]
    fn boosted_tone_keeps_peak_margin_and_dynamics() {
        for gain in [6.0,12.0] {
            let params=Arc::new(EqParams::default());
            let mut bands=[0.0;10];
            bands[4]=gain;
            let mut freq=FREQS;
            freq[4]=1000.0;
            params.set(true,1.0,&bands,&freq,&[1.0;10]);
            let input:Vec<_>=(0..96000).map(|i|0.8*((i/2) as f32*std::f32::consts::TAU/48.0).sin()).collect();
            let output:Vec<_>=Eq::new(SamplesBuffer::new(2,48000,input),params,Default::default()).collect();
            assert!(output.iter().all(|v|v.abs()<0.981));
            assert!(output[48000..].iter().any(|v|v.abs()>0.9));
            assert!(output[48000..].iter().filter(|v|v.abs()>0.97).count()<6000);
        }
    }

    fn level(tone: f32, center: f32, q: f32, on: bool) -> f32 {
        let rate = 48000;
        let samples: Vec<f32> = (0..rate / 2).flat_map(|i| {
            let x = 0.05 * (i as f32 * tone * std::f32::consts::TAU / rate as f32).sin();
            [x, x]
        }).collect();
        let params = Arc::new(EqParams::default());
        let mut frequencies = FREQS;
        frequencies[4] = center;
        let mut gains = [0.0; 10];
        gains[4] = 6.0;
        params.set(on, 1.0, &gains, &frequencies, &[q; 10]);
        let audio = Eq::new(SamplesBuffer::new(2, rate, samples), params, Default::default());
        audio.skip(24000).map(|x| x * x).sum::<f32>().sqrt()
    }

    #[test]
    fn echo_repeats_on_the_selected_subdivision_and_keeps_stereo_separate() {
        let mut echo = Echo::new(48_000, 2);
        let mut taps = Vec::new();
        for frame in 0..=24_000 {
            let left = echo.tap(if frame == 0 { 1.0 } else { 0.0 }, 250, 1.0);
            let right = echo.tap(0.0, 250, 1.0);
            assert_eq!(right, 0.0);
            if left != 0.0 { taps.push((frame, left)); }
        }
        assert_eq!(taps, vec![(12_000, 1.0), (24_000, 0.34)]);
        echo.milliseconds = 0;
        assert_eq!(echo.tap(0.0, 250, 1.0), 0.0);
    }

    #[test]
    fn parametric_band_changes_center_and_bandwidth_and_bypasses_flat() {
        let reference = level(2000.0, 2000.0, 2.0, false);
        let peak = level(2000.0, 2000.0, 2.0, true);
        assert!((peak / reference - 2.0).abs() < 0.03);
        assert!(level(2000.0, 4000.0, 6.0, true) < reference * 1.05);
        assert!(level(1600.0, 2000.0, 0.5, true) > level(1600.0, 2000.0, 6.0, true) * 1.3);
    }
}
