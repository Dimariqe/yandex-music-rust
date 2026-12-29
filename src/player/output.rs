use rodio::Source;
use std::time::Duration;

pub(super) struct Stream {
    queue: rodio::queue::SourcesQueueOutput<f32>,
    channels: u16,
    rate: u32,
    priming: u16,
    gate: Option<Arc<Gate>>,
}

impl Stream {
    pub(super) fn new(
        queue: rodio::queue::SourcesQueueOutput<f32>,
        format: &impl Source<Item = f32>,
        after: Option<&StartAfter>,
    ) -> Self {
        Self {
            queue,
            channels: format.channels(),
            rate: format.sample_rate(),
            priming: 2 * format.channels(),
            gate: after.map(|after| after.0.clone()),
        }
    }
}

impl Iterator for Stream {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if self.priming != 0 {
            self.priming -= 1;
            return Some(0.0);
        }
        if let Some(gate) = &self.gate {
            match gate.command.load(Ordering::Acquire) {
                CANCELLED => return None,
                command
                    if command == PREPARING
                        || (command == WAITING
                            && gate.previous.load(Ordering::Acquire) != ENDED) =>
                {
                    self.priming = self.channels - 1;
                    return Some(0.0);
                }
                _ => self.gate = None,
            }
        }
        self.queue.next()
    }
}

impl Source for Stream {
    fn current_frame_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> u16 {
        self.channels
    }
    fn sample_rate(&self) -> u32 {
        self.rate
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

use crate::audio_decoder::Decoder;
use std::sync::{
    atomic::{AtomicU64, AtomicU8, Ordering},
    mpsc::{sync_channel, Receiver, TryRecvError},
    Arc,
};

const DECODING: u8 = 0;
const DRAINING: u8 = 1;
const ENDED: u8 = 2;
const FAILED: u8 = 3;

const PREPARING: u8 = 0;
const WAITING: u8 = 3;
const RELEASED: u8 = 1;
const CANCELLED: u8 = 2;

struct Gate {
    command: AtomicU8,
    previous: Arc<AtomicU8>,
}

pub(super) struct StartAfter(Arc<Gate>);

impl StartAfter {
    pub(super) fn arm(&self) {
        self.0.command.store(WAITING, Ordering::Release);
    }

    pub(super) fn release(self) {
        self.0.command.store(RELEASED, Ordering::Release);
    }
}

impl Drop for StartAfter {
    fn drop(&mut self) {
        if self.0.command.load(Ordering::Relaxed) != RELEASED {
            self.0.command.store(CANCELLED, Ordering::Release);
        }
    }
}

#[derive(Default)]
pub(super) struct Progress {
    rate: u64,
    played: AtomicU64,
    silence: AtomicU64,
}

impl Progress {
    pub(super) fn elapsed(&self) -> f32 {
        (self.played.load(Ordering::Relaxed) as f64 / self.rate.max(1) as f64) as f32
    }
}

#[derive(Default)]
pub(super) struct Health {
    interrupt: Option<crate::stream::ReadCancel>,
    pub(super) progress: Arc<Progress>,
    pub(super) speed: f32,
    state: Arc<AtomicU8>,
}

impl Drop for Health {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl Health {
    pub(super) fn cancel(&mut self) {
        if let Some(interrupt) = self.interrupt.take() {
            interrupt.cancel();
        }
    }

    pub(super) fn gap(&self) -> f32 {
        self.progress.silence.load(Ordering::Relaxed) as f32 / self.progress.rate.max(1) as f32
    }
    pub(super) fn failed(&self) -> bool {
        self.state.load(Ordering::Acquire) == FAILED
    }

    pub(super) fn draining(&self) -> bool {
        self.state.load(Ordering::Acquire) == DRAINING
    }

    pub(super) fn after(&self) -> StartAfter {
        StartAfter(Arc::new(Gate {
            command: AtomicU8::new(PREPARING),
            previous: self.state.clone(),
        }))
    }
}

struct Block {
    data: [f32; 1024],
    len: usize,
}

pub(super) struct Buffered {
    head: Option<crate::audio_decoder::Intro>,
    state: Arc<AtomicU8>,
    queue: Receiver<Block>,
    current: Block,
    offset: usize,
    publish_at: usize,
    stride: usize,
    channels: u16,
    rate: u32,
    duration: Option<Duration>,
    progress: Arc<Progress>,
    played: u64,
    silent: usize,
    fade: usize,
}

fn stretch_stream(
    mut fill: impl FnMut(&mut [f32]) -> usize,
    channels: usize,
    rate: u32,
    speed: f32,
    mut emit: impl FnMut(&[f32]) -> bool,
) {
    let mut stretch = signalsmith_stretch::Stretch::preset_default(channels as u32, rate);
    let mut skip = stretch.output_latency();
    let mut input = vec![0.0; stretch.input_latency() * channels];
    let mut output = vec![0.0; 512 * channels];
    let mut read = |dst: &mut [f32]| {
        let n = fill(dst);
        dst[n..].fill(0.0);
        n / channels
    };
    let mut total = read(&mut input) as u64;
    stretch.seek(&input, f64::from(speed));
    input.resize((512.0 * speed) as usize * channels, 0.0);
    let mut written = 0;
    loop {
        let frames = read(&mut input);
        total += frames as u64;
        let limit = (total as f64 / f64::from(speed)).round() as u64;
        if written >= limit && frames == 0 {
            break;
        }
        stretch.process(&input, &mut output);
        let start = skip.min(512);
        skip -= start;
        let n = (512 - start).min(limit.saturating_sub(written) as usize);
        if n > 0 && !emit(&output[start * channels..(start + n) * channels]) {
            break;
        }
        written += n as u64;
    }
}

fn decode_blocks(
    mut fill: impl FnMut(&mut [f32]) -> usize,
    channels: u16,
    rate: u32,
    speed: f32,
    send: &std::sync::mpsc::SyncSender<Block>,
) {
    let count = 1024 / usize::from(channels) * usize::from(channels);
    if speed != 1.0 {
        stretch_stream(fill, usize::from(channels), rate, speed, |samples| {
            for chunk in samples.chunks(count) {
                let mut block = Block {
                    data: [0.0; 1024],
                    len: chunk.len(),
                };
                block.data[..chunk.len()].copy_from_slice(chunk);
                if send.send(block).is_err() {
                    return false;
                }
            }
            true
        });
    } else {
        loop {
            let mut block = Block {
                data: [0.0; 1024],
                len: 0,
            };
            block.len = fill(&mut block.data[..count]);
            let last = block.len < count;
            if block.len == 0 || send.send(block).is_err() || last {
                break;
            }
        }
    }
}

fn excerpt_gain(frame: usize, frames: usize, rate: u32) -> f32 {
    let ramp = (rate as usize / 50).max(1).min((frames / 2).max(1));
    let edge = frame.min(frames.saturating_sub(frame + 1));
    if edge >= ramp {
        return 1.0;
    }
    let x = edge as f32 / ramp as f32;
    x * x * (3.0 - 2.0 * x)
}

impl Buffered {
    pub(super) fn new(src: Decoder, health: &mut Health, speed: f32) -> Self {
        Self::bounded(src, health, speed, None)
    }

    pub(super) fn bounded(
        mut src: Decoder,
        health: &mut Health,
        speed: f32,
        limit: Option<f32>,
    ) -> Self {
        let channels = src.channels();
        let rate = src.sample_rate();
        let frames = limit.map(|s| (f64::from(s) * f64::from(rate)).round() as usize);
        let duration = limit
            .map(Duration::from_secs_f32)
            .or_else(|| src.total_duration())
            .map(|d| d.div_f32(speed));
        *health = Health {
            interrupt: src.take_interrupt(),
            speed,
            progress: Arc::new(Progress {
                rate: u64::from(rate) * u64::from(channels),
                ..Default::default()
            }),
            state: Arc::new(AtomicU8::new(DECODING)),
        };
        let state = health.state.clone();
        let count = 1024 / usize::from(channels) * usize::from(channels);
        let mut current = Block {
            data: [0.0; 1024],
            len: 0,
        };
        let head = if speed == 1.0 {
            let head = if frames.is_none() {
                src.take_head()
            } else {
                None
            };
            let ready = src.current_frame_len().unwrap_or_default().min(count);
            let ready = frames.map_or(ready, |n| ready.min(n * usize::from(channels)));
            current.len = src.read_into(&mut current.data[..ready]);
            if let Some(total) = frames {
                for (i, sample) in current.data[..current.len].iter_mut().enumerate() {
                    *sample *= excerpt_gain(i / usize::from(channels), total, rate);
                }
            }
            head
        } else {
            None
        };
        let (send, queue) = sync_channel(32);
        let filled = current.len;
        std::thread::spawn(move || {
            if let Some(frames) = frames {
                let ch = usize::from(channels);
                let mut offset = filled;
                let part = |dst: &mut [f32]| {
                    let n = (frames * ch - offset).min(dst.len());
                    let read = src.read_into(&mut dst[..n]);
                    for (i, x) in dst[..read].iter_mut().enumerate() {
                        *x *= excerpt_gain((offset + i) / ch, frames, rate);
                    }
                    offset += read;
                    read
                };
                decode_blocks(part, channels, rate, speed, &send);
            } else {
                decode_blocks(|dst| src.read_into(dst), channels, rate, speed, &send);
            }
            state.store(
                if src.failed() { FAILED } else { DRAINING },
                Ordering::Release,
            );
        });
        let stride = (rate / 400).max(1) as usize * usize::from(channels);
        Self {
            publish_at: stride.min(current.len),
            stride,
            head,
            state: health.state.clone(),
            queue,
            current,
            offset: 0,
            channels,
            rate,
            duration,
            progress: health.progress.clone(),
            played: 0,
            silent: 0,
            fade: 0,
        }
    }
}

impl Iterator for Buffered {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        if let Some(head) = &mut self.head {
            if let Some(v) = head.sample(self.rate, self.channels) {
                self.played += 1;
                if self.played & 63 == 0 {
                    self.progress.played.store(self.played, Ordering::Relaxed);
                }
                return Some(v);
            }
            self.progress.played.store(self.played, Ordering::Relaxed);
            self.head = None;
        }
        if self.offset == self.publish_at && self.silent == 0 {
            self.publish()?;
        }
        if self.silent > 0 {
            self.silent -= 1;
            return Some(0.0);
        }
        let mut value = self.current.data[self.offset];
        self.offset += 1;
        if self.fade > 0 {
            self.fade -= 1;
            value *= 1.0 - (self.fade / usize::from(self.channels)) as f32 / 32.0;
        }
        Some(value)
    }
}

impl Buffered {
    fn publish(&mut self) -> Option<()> {
        if self.offset > 0 {
            self.progress
                .played
                .store(self.played + self.offset as u64, Ordering::Relaxed);
        }
        if self.offset == self.current.len {
            self.played += self.offset as u64;
            self.offset = 0;
            self.current.len = 0;
            self.publish_at = 0;
            let next = match self.queue.try_recv() {
                Err(TryRecvError::Empty) if self.state.load(Ordering::Acquire) != DECODING => self
                    .queue
                    .try_recv()
                    .map_err(|_| TryRecvError::Disconnected),
                next => next,
            };
            match next {
                Ok(block) => self.current = block,
                Err(TryRecvError::Disconnected) => {
                    let end = match self.state.load(Ordering::Acquire) {
                        DRAINING | ENDED => ENDED,
                        _ => FAILED,
                    };
                    self.state.store(end, Ordering::Release);
                    return None;
                }
                Err(TryRecvError::Empty) => {
                    self.silent = usize::from(self.channels) * 32;
                    self.progress
                        .silence
                        .fetch_add(self.silent as u64, Ordering::Relaxed);
                    self.fade = self.silent;
                }
            }
        }
        self.publish_at = (self.offset + self.stride).min(self.current.len);
        Some(())
    }
}

impl Source for Buffered {
    fn current_frame_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> u16 {
        self.channels
    }
    fn sample_rate(&self) -> u32 {
        self.rate
    }
    fn total_duration(&self) -> Option<Duration> {
        self.duration
    }
}

#[cfg(test)]
mod speed_tests {
    use super::*;
    fn read_samples(mut src: impl Iterator<Item = f32>) -> impl FnMut(&mut [f32]) -> usize {
        move |dst| {
            let mut n = 0;
            for (p, sample) in dst.iter_mut().zip(&mut src) {
                *p = sample;
                n += 1;
            }
            n
        }
    }

    #[test]
    fn preserves_pitch_stereo_and_track_length() {
        for speed in [0.75, 1.25, 1.5, 2.0] {
            let frames = 88_337;
            let mut input = (0..frames).flat_map(|i| {
                let x = (i as f32 * 440.0 * std::f32::consts::TAU / 44100.0).sin() * 0.5;
                [x, x]
            });
            let mut audio = Vec::new();
            stretch_stream(read_samples(&mut input), 2, 44100, speed, |block| {
                audio.extend_from_slice(block);
                true
            });
            assert_eq!(
                audio.len(),
                (frames as f64 / f64::from(speed)).round() as usize * 2
            );
            assert!(audio
                .as_chunks::<2>()
                .0
                .iter()
                .all(|p| p[0].is_finite() && (p[0] - p[1]).abs() < 0.01));
            let middle = &audio[10000..audio.len() - 10000];
            let hz = middle
                .windows(3)
                .step_by(2)
                .filter(|v| v[0] <= 0.0 && v[2] > 0.0)
                .count() as f32
                * 88200.0
                / middle.len() as f32;
            assert!((hz - 440.0).abs() < 4.0, "{speed}×: {hz} Hz");
        }
    }

    #[test]
    fn last_samples_do_not_wait_for_the_decoder_thread_to_drop_its_sender() {
        for final_state in [DRAINING, FAILED] {
            let (send, queue) = sync_channel(2);
            let mut audio = Buffered {
                head: None,
                state: Arc::new(AtomicU8::new(DECODING)),
                queue,
                current: Block { data: [0.0; 1024], len: 0 },
                offset: 0,
                publish_at: 0,
                stride: 240,
                channels: 2,
                rate: 48000,
                duration: None,
                progress: Default::default(),
                played: 0,
                silent: 0,
                fade: 0,
            };
            for level in [0.25, 0.125] {
                send.send(Block { data: [level; 1024], len: 2 }).unwrap();
            }
            audio.state.store(final_state, Ordering::Release);
            assert_eq!(audio.by_ref().take(6).collect::<Vec<_>>(), [0.25, 0.25, 0.125, 0.125]);
            assert_eq!(audio.progress.silence.load(Ordering::Acquire), 0);
            assert_eq!(audio.progress.played.load(Ordering::Acquire), 4);
            let expected = if final_state == DRAINING { ENDED } else { FAILED };
            assert_eq!(audio.state.load(Ordering::Acquire), expected);
            drop(send);
            assert_eq!(audio.next(), None);
        }
    }

    #[test]
    fn streaming_silence_stops_the_lyric_clock_until_samples_resume() {
        let (send, queue) = sync_channel(2);
        let mut audio = Buffered {
            head: None,
            state: Arc::new(AtomicU8::new(DECODING)),
            queue,
            current: Block {
                data: [0.5; 1024],
                len: 480,
            },
            offset: 0,
            publish_at: 240,
            stride: 240,
            channels: 2,
            rate: 48000,
            duration: None,
            progress: Arc::new(Progress {
                rate: 96000,
                ..Default::default()
            }),
            played: 0,
            silent: 0,
            fade: 0,
        };
        assert!(audio.by_ref().take(480).all(|x| x == 0.5));
        assert!(audio.by_ref().take(9600).all(|x| x == 0.0));
        assert_eq!(audio.progress.elapsed(), 0.005);
        assert_eq!(audio.progress.silence.load(Ordering::Relaxed), 9600);
        send.send(Block {
            data: [0.5; 1024],
            len: 480,
        })
        .unwrap();
        drop(send);
        assert_eq!(audio.by_ref().count(), 480);
        assert_eq!(audio.progress.elapsed(), 0.01);
    }

    #[test]
    fn partial_blocks_drain_and_cancel() {
        let mut len = 0;
        stretch_stream(
            read_samples([0.1; 99].into_iter()),
            1,
            48000,
            0.75,
            |data| {
                len += data.len();
                true
            },
        );
        assert_eq!(len, 132);
        let mut called = 0;
        stretch_stream(read_samples(std::iter::repeat(0.0)), 1, 48000, 2.0, |_| {
            called += 1;
            false
        });
        assert_eq!(called, 1);
    }
}
