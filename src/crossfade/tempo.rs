mod stretch;
pub(super) mod drift;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Tempo {
    pub ramp_offset: Option<f32>,
    pub drift: drift::Drift,
    pub ratio: f32,
    pub end_ratio: f32,
    pub hold: f32,
    pub release: f32,
}

fn waveform_match<const C: usize>(
    pcm: &[f32],
    reference: &[f32],
    center: usize,
    limit: usize,
    search: usize,
    stride: usize,
    scratch: &mut Vec<f32>,
) -> usize {
    const LANES: usize = 8;
    let pcm = pcm.as_chunks::<C>().0;
    let reference = reference.as_chunks::<C>().0;
    let min = center.saturating_sub(search);
    let max = (center + search).min(limit);
    let power = reference
        .iter()
        .step_by(stride)
        .flatten()
        .map(|x| x * x)
        .sum::<f32>()
        .max(1e-9);
    let evaluate = |dot: f32, energy: f32, at: usize| {
        let distance = at.abs_diff(center) as f32 / search.max(1) as f32;
        let similarity = dot / (power * energy).sqrt();
        let mismatch = (power - energy).abs() / (power + energy);
        similarity - 0.075 * mismatch - 0.025 * distance.powi(2)
    };
    let score = |at: usize| {
        let mut dot = 0.;
        let mut energy = 1e-9;
        for (x, y) in pcm[at..].iter().zip(reference).step_by(stride) {
            for ch in 0..C {
                dot += x[ch] * y[ch];
                energy += x[ch] * x[ch];
            }
        }
        evaluate(dot, energy, at)
    };
    let mut best = score(center);
    let mut sweep =
        |data: &[[f32; C]], lo: usize, hi: usize, step: usize, hop: usize, mut picked: usize| {
            let mut cursor = lo;
            let mut start = 0;
            while cursor + (LANES - 1) * step <= hi {
                let mut dots = [0.0f32; LANES];
                let mut energy = [1e-9f32; LANES];
                for (i, p) in reference.iter().step_by(stride).enumerate() {
                    let at = start + i * hop;
                    let values = &data[at..at + LANES];
                    for ch in 0..C {
                        for j in 0..LANES {
                            let x = values[j][ch];
                            dots[j] += x * p[ch];
                            energy[j] += x * x;
                        }
                    }
                }
                for j in 0..LANES {
                    let cost = evaluate(dots[j], energy[j], cursor);
                    if cost > best {
                        picked = cursor;
                        best = cost;
                    }
                    cursor += step;
                }
                start += LANES;
            }
            for at in (cursor..=hi).step_by(step) {
                let cost = score(at);
                if cost > best {
                    picked = at;
                    best = cost;
                }
            }
            picked
        };
    scratch.clear();
    scratch.extend(
        pcm[min..max + reference.len()]
            .iter()
            .step_by(stride)
            .flatten()
            .copied(),
    );
    let coarse = sweep(scratch.as_chunks::<C>().0, min, max, stride, 1, center);
    let first = coarse.saturating_sub(stride).max(min);
    sweep(
        &pcm[first..],
        first,
        (coarse + stride).min(max),
        1,
        stride,
        coarse,
    )
}

fn attack_window(old: &[f32], new: &[f32], channels: usize) -> (usize,usize) {
    let n=old.len()/channels;
    let width=n/10;
    if width<2 { return (0,n); }
    let attack = |audio:&[f32]| {
        let mut last=0.0;
        let mut point=(0,0.0);
        for (i,block) in audio.chunks_exact(width*channels).enumerate() {
            let power=block.iter().map(|x| x*x).sum::<f32>()/block.len() as f32;
            let burst=power-5.0*last;
            if (2..=7).contains(&i) && burst>point.1 { point=(i*width,burst); }
            last=power;
        }
        point
    };
    let (a,x)=attack(old);
    let (b,y)=attack(new);
    if x.max(y)<0.012 { return (0,n); }
    if x>y*1.6 || (x>=y && a.abs_diff(b)>width) {
        ((a+width).min(n-width),n)
    } else if y>x*1.6 || a.abs_diff(b)>width {
        (0,b.max(width))
    } else { (0,n) }
}

impl Tempo {
    pub fn media_time(self, output: f32) -> f32 {
        if let Some(offset)=self.ramp_offset {
            let integrate=|t:f32| {
                let x=(t/self.release).clamp(0.0,1.0);
                let area=x*x*x*(1.0-0.5*x);
                self.release*(self.ratio*x+(self.end_ratio-self.ratio)*area)
                    +self.end_ratio*(t-self.release).max(0.0)+self.drift.at(x)
            };
            return integrate(offset+output)-integrate(offset);
        }
        let ramp = (output-self.hold).clamp(0.0,self.release);
        self.ratio*output.min(self.hold)+ramp*(self.ratio+0.5*(self.end_ratio-self.ratio)*ramp/self.release)
            +(output-self.hold-self.release).max(0.0)*self.end_ratio
    }

    pub fn after(self, output: f32) -> Option<Self> {
        if let Some(offset)=self.ramp_offset {
            let elapsed=offset+output;
            if elapsed>=self.release && self.end_ratio==1.0 { return None; }
            return Some(Self { ramp_offset:Some(elapsed),..self });
        }
        if output < self.hold { return Some(Self { hold: self.hold-output, ..self }); }
        let elapsed = output-self.hold;
        if elapsed >= self.release {
            return (self.end_ratio != 1.0).then_some(Self { drift:Default::default(),ramp_offset:None,ratio: self.end_ratio, end_ratio: self.end_ratio, hold: 0.0, release: 1.0 });
        }
        Some(Self { ramp_offset:None,ratio: self.ratio+(self.end_ratio-self.ratio)*elapsed/self.release, hold: 0.0, release: self.release-elapsed, ..self })
    }

    pub fn output_time(self, media: f32) -> f32 {
        let mut low = 0.0;
        let mut high = (media.max(0.0)+2.0*self.drift.bound())/self.ratio.min(self.end_ratio).max(0.001);
        for _ in 0..32 {
            let center = (low+high)*0.5;
            if self.media_time(center)<media { low = center; } else { high = center; }
        }
        (low+high)*0.5
    }

    pub fn frames(self, rate: u32) -> (usize, usize) {
        let padding = if self.end_ratio == 1.0 { 0.09 } else { 0.0 };
        let output = ((self.hold + (self.release-self.ramp_offset.unwrap_or(0.0)).max(0.0) + padding) * rate as f32).ceil() as usize;
        let input = (self.media_time(output as f32 / rate as f32) * rate as f32).round() as usize;
        (input, output)
    }

    pub fn render(self, pcm: &[f32], rate: u32, channels: usize) -> Option<Vec<f32>> {
        let (input, _) = self.frames(rate);
        if channels == 0 || channels > 2 || pcm.len() != input * channels { return None; }
        self.render_prefix(pcm, rate, channels)
    }

    pub(crate) fn render_prefix(self, pcm: &[f32], rate: u32, channels: usize) -> Option<Vec<f32>> {
        let (input, output) = self.frames(rate);
        if !(1..=2).contains(&channels) || pcm.len() < input * channels { return None; }
        if self.ramp_offset.is_some() {
            if let Some(output) = stretch::render(self,pcm,rate,channels) {return Some(output);}
        }
        let tail = pcm.len() - input * channels;
        let pcm = &pcm[..input * channels];
        let hop = (rate as usize * 20 / 1000).max(1);
        let search = rate as usize * 9 / 1000;
        if input.min(output) < hop * 5 {
            return None;
        }
        let mut audio = Vec::with_capacity(output * channels + tail);
        audio.resize(output * channels, 0.0);
        audio[..2 * hop * channels].copy_from_slice(&pcm[..2 * hop * channels]);
        let window: Vec<_> = (0..=hop).map(|i| {
            let x = i as f32 / hop as f32;
            x * x * (3.0 - 2.0 * x)
        }).collect();
        let stride = (rate as usize / 6000).max(1);
        let mut sampled = Vec::new();
        let mut next = hop;
        while next < output {
            let count = (output - next).min(2 * hop);
            let tail = self.end_ratio == 1.0 && output-next <= 4*hop;
            let center = if tail { input - (output - next) } else {
                (self.media_time(next as f32 / rate as f32) * rate as f32).round() as usize
            }.min(input - count);
            let mut source = center;
            if !tail {
                let reference = &audio[next * channels..(next + count.min(hop)) * channels];
                let find = if channels == 1 {
                    waveform_match::<1>
                } else {
                    waveform_match::<2>
                };
                source = find(
                    pcm,
                    reference,
                    center,
                    input - count,
                    search,
                    stride,
                    &mut sampled,
                );
            }
            let overlap=count.min(hop);
            let (lo,hi) = attack_window(&audio[next*channels..(next+overlap)*channels],
                &pcm[source*channels..(source+overlap)*channels],channels);
            let mut dot=0.0;
            let mut sum=1e-9;
            for i in (0..overlap*channels).step_by(3) {
                let a=audio[next*channels+i];
                let b=pcm[source*channels+i];
                dot+=a*b;
                sum+=a*a+b*b;
            }
            let decorrelation=1.0-(2.0*dot/sum).clamp(0.0,1.0);
            for i in 0..overlap {
                let fade = window[(i.saturating_sub(lo)*hop/(hi-lo)).min(hop)];
                for ch in 0..channels {
                    let old = &mut audio[(next + i) * channels + ch];
                    let compensation=1.0/(1.0-2.0*decorrelation*fade*(1.0-fade)).sqrt();
                    *old = (*old+fade*(pcm[(source + i) * channels + ch] - *old))*compensation.min(1.25);
                }
            }
            if count > hop {
                audio[(next + hop) * channels..(next + count) * channels]
                    .copy_from_slice(&pcm[(source + hop) * channels..(source + count) * channels]);
            }
            next += hop;
        }
        Some(audio)
    }
}

pub(super) fn shift_music(pcm: &[f32], rate: u32, channels: usize, semitone: i8) -> Option<Vec<f32>> {
    if !matches!(semitone, -1 | 1) || !(1..=2).contains(&channels) || rate < 8000 {
        return None;
    }
    let factor = 2.0_f32.powf(f32::from(semitone) / 12.0);
    let stretched_rate = (rate as f32 * factor).round() as u32;
    let ratio = rate as f32 / stretched_rate as f32;
    let tempo = Tempo { drift: Default::default(), ramp_offset: None,
        ratio,
        end_ratio: ratio,
        hold: 0.0,
        release: pcm.len() as f32 / channels as f32 / (rate as f32 * ratio),
    };
    let (n, _) = tempo.frames(rate);
    let mut buffer = pcm.to_vec();
    buffer.resize(n * channels, 0.0);
    let stretched = tempo.render(&buffer, rate, channels)?;
    let mut output = super::spectral::resample(&stretched, channels, stretched_rate, rate);
    output.resize(pcm.len(), 0.0);
    Some(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tempo_prefix_keeps_room_for_unmodified_lookahead() {
        let rate = 16000;
        for channels in [1, 2] {
            for ramp_offset in [None, Some(0.0)] {
                let tempo = Tempo {
                    ramp_offset,
                    drift: Default::default(),
                    ratio: 1.04,
                    end_ratio: 1.0,
                    hold: 0.0,
                    release: 0.58,
                };
                let (input, output) = tempo.frames(rate);
                for extra in [0, 7, rate as usize / 6] {
                    let n = (input + extra) * channels;
                    let pcm: Vec<_> = (0..n).map(|i| (i as f32 * 0.26).sin() * 0.42).collect();
                    let mut intro = tempo.render_prefix(&pcm, rate, channels).unwrap();
                    assert_eq!(intro.len(), output * channels);
                    assert!(intro.iter().all(|v| v.is_finite()));
                    let before = intro.capacity();
                    intro.extend_from_slice(&pcm[input * channels..]);
                    assert_eq!(intro.capacity(), before);
                    assert_eq!(&intro[output * channels..], &pcm[input * channels..]);
                }
            }
        }
    }

    #[test]
    fn waveform_search_keeps_center_ties_and_matches_the_scalar_search() {
        let mut scratch = Vec::new();
        for channels in [1, 2] {
            let find = if channels == 1 {
                waveform_match::<1>
            } else {
                waveform_match::<2>
            };
            let mut rng = 41723u32;
            let mut noise = || {
                rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
                (rng >> 8) as f32 / 8_388_608.0 - 1.0
            };
            let signal: Vec<_> = (0..541 * channels).map(|_| noise()).collect();
            for stride in [1, 2, 7, 8, 16] {
                for center in [0, 2, 126, 185, 305, 307] {
                    let radius = 73;
                    let limit = 307;
                    let silence = vec![0.0; signal.len()];
                    assert_eq!(
                        find(
                            &silence,
                            &silence[..115 * channels],
                            center,
                            limit,
                            radius,
                            stride,
                            &mut scratch
                        ),
                        center
                    );
                    let reference: Vec<_> = (0..115 * channels).map(|_| noise()).collect();
                    let sampled = |offset: usize| {
                        (0..115).step_by(stride).flat_map(move |i| {
                            ((i + offset) * channels)..((i + offset + 1) * channels)
                        })
                    };
                    let power = sampled(0)
                        .map(|i| reference[i] * reference[i])
                        .sum::<f32>()
                        .max(1e-9);
                    let score = |offset: usize| {
                        let mut dot = 0.;
                        let mut energy = 1e-9;
                        for (i, j) in sampled(offset).zip(sampled(0)) {
                            dot += signal[i] * reference[j];
                            energy += signal[i] * signal[i];
                        }
                        let distance = offset.abs_diff(center) as f32 / radius as f32;
                        dot / (power * energy).sqrt()
                            - 0.075 * ((power - energy).abs() / (power + energy))
                            - 0.025 * distance.powi(2)
                    };
                    let min = center.saturating_sub(radius);
                    let max = (center + radius).min(limit);
                    let choose = |a, b| if score(b) > score(a) { b } else { a };
                    let rough = (min..=max).step_by(stride).fold(center, choose);
                    let expected = (rough.saturating_sub(stride).max(min)
                        ..=(rough + stride).min(max))
                        .fold(rough, choose);
                    assert_eq!(
                        find(
                            &signal,
                            &reference,
                            center,
                            limit,
                            radius,
                            stride,
                            &mut scratch
                        ),
                        expected
                    );
                }
            }
        }
    }

    #[test]
    fn pitch_shift_changes_the_tone_and_preserves_duration_and_stereo() {
        let rate=16000;
        let signal:Vec<_>=(0..rate*3).flat_map(|i| {
            let x=(std::f32::consts::TAU*440.0*i as f32/rate as f32).sin();
            [x,-x]
        }).collect();
        for n in [-1,1] {
            let out=shift_music(&signal,rate,2,n).unwrap();
            assert_eq!(signal.len(),out.len());
            assert!(out.as_chunks::<2>().0.iter().all(|p|(p[0]+p[1]).abs()<1e-5));
            let count=out.windows(3).step_by(2).filter(|p|p[0]<0.0 && p[2]>=0.0).count();
            assert!((count as f32/3.0-440.0*2.0_f32.powf(n as f32/12.0)).abs()<2.0);
        }
    }

    #[test]
    fn overlap_protects_an_isolated_stereo_attack() {
        let silence=[0.0;400];
        let mut hit=silence;
        hit[160..200].fill(0.9);
        assert_eq!(attack_window(&silence,&hit,2),(0,80));
        assert_eq!(attack_window(&hit,&silence,2),(100,200));
        assert_eq!(attack_window(&hit,&hit,2),(0,200));
        assert_eq!(attack_window(&silence,&silence,2),(0,200));
    }

    #[test]
    fn eased_grid_preserves_alignment_speed_endpoints_and_late_clock() {
        for ratio in [0.87,1.13] {
            let a=Tempo { drift: Default::default(), ramp_offset:Some(0.0),ratio:1.0,end_ratio:1.0/ratio,hold:0.0,release:12.0 };
            let b=Tempo { ratio,end_ratio:1.0,..a };
            for i in 0..=120 {
                let t=i as f32*0.1;
                assert!((a.media_time(t)*ratio-b.media_time(t)).abs()<0.00001);
                assert!((b.output_time(b.media_time(t))-t).abs()<0.00002);
                let late=b.after(t).map_or(2.0,|curve|curve.media_time(2.0));
                assert!((late-b.media_time(t+2.0)+b.media_time(t)).abs()<0.00001);
            }
            assert!((b.media_time(0.1)/0.1-ratio).abs()<0.0001);
            assert!(((b.media_time(12.0)-b.media_time(11.9))*10.0-1.0).abs()<0.0001);
        }
    }

    #[test]
    fn trimming_a_prepared_transition_keeps_the_media_clock_continuous() {
        let tempo = Tempo { drift: Default::default(), ramp_offset: None, ratio: 1.12, end_ratio: 1.0, hold: 8.0, release: 3.0 };
        for skip in [0.0, 0.02, 2.0, 8.0, 9.5, 11.0, 15.0] {
            for t in [0.0, 0.1, 2.0, 15.0] {
                let expected = tempo.media_time(skip+t)-tempo.media_time(skip);
                let actual = tempo.after(skip).map_or(t, |next| next.media_time(t));
                assert!((actual-expected).abs()<0.00001, "skip {skip}, elapsed {t}");
            }
        }
    }

    #[test]
    fn both_decks_follow_one_accelerating_or_decelerating_grid_and_finish_at_native_incoming_speed() {
        let rate = 44_100;
        for (left,right) in [(102.0,125.0),(125.0,102.0),(90.0,125.0)] {
            let length = 9.537;
            let ratio = left/right;
            let curves = [Tempo { drift: Default::default(), ramp_offset: None, ratio: 1.0, end_ratio: 1.0/ratio, hold: 0.0, release: length },
                Tempo { drift: Default::default(), ramp_offset: None, ratio, end_ratio: 1.0, hold: 0.0, release: length }];
            let mut tracks = Vec::new();
            for (curve,bpm) in curves.into_iter().zip([left,right]) {
                let (input,_) = curve.frames(rate);
                let native: Vec<_> = (0..input).flat_map(|i| {
                    let t = i as f32/rate as f32;
                    let phase = (t*bpm/60.0).fract()*60.0/bpm;
                    let kick = 0.65*(-phase*50.0).exp()*(std::f32::consts::TAU*73.0*phase).sin();
                    let tone = 0.16*(std::f32::consts::TAU*440.0*t).sin();
                    [kick+tone,kick-tone]
                }).collect();
                let rendered = curve.render(&native,rate,2).unwrap();
                let cycles = (rate as usize..rate as usize*9).filter(|&i| {
                    rendered[2*i]-rendered[2*i+1]<0.0 && rendered[2*i+2]-rendered[2*i+3]>=0.0
                }).count();
                assert!((cycles as f32/8.0-440.0).abs()<2.0,"{left}/{right}: pitch {}",cycles as f32/8.0);
                if curve.end_ratio==1.0 { assert_eq!(&rendered[rendered.len()-800..],&native[native.len()-800..]); }
                tracks.push(rendered);
            }
            for beat in 1..16 {
                let at = curves[0].output_time(beat as f32*60.0/left);
                assert!((curves[1].media_time(at)-beat as f32*60.0/right).abs()<0.00002);
                assert!((curves[0].output_time(curves[0].media_time(at))-at).abs()<0.00002);
                let target = (at*rate as f32).round() as usize;
                let radius = rate as usize/12;
                let mut hits = Vec::new();
                for track in &tracks {
                    let (actual,_) = (target-radius..target+radius).step_by(24).map(|i| {
                        let energy: f32 = (i..i+220).map(|n| (track[2*n]+track[2*n+1]).powi(2)).sum();
                        (i,energy)
                    }).max_by(|a,b| a.1.total_cmp(&b.1)).unwrap();
                    assert!(actual.abs_diff(target)<rate as usize/25,"{left}/{right}: grid error {}",actual.abs_diff(target));
                    hits.push(actual);
                }
                assert!(hits[0].abs_diff(hits[1])<rate as usize/30,"{left}/{right}: decks drift {}",hits[0].abs_diff(hits[1]));
            }
            assert!((curves[1].media_time(length+2.0)-curves[1].media_time(length+1.0)-1.0).abs()<0.00001);
        }
    }

    #[test]
    fn locks_repeated_drums_preserves_pitch_stereo_and_rejoins_the_recording() {
        let rate = 44_100;
        for native_bpm in [80.0, 90.0, 105.0, 116.0, 125.0, 139.0, 160.0, 170.0] {
            let tempo = Tempo { drift: Default::default(), ramp_offset: None, ratio: 120.0 / native_bpm, end_ratio: 1.0, hold: 6.0, release: 2.0 };
            let (input, output) = tempo.frames(rate);
            let mut native = Vec::with_capacity(input * 2);
            for i in 0..input {
                let t = i as f32 / rate as f32;
                let phase = (t * native_bpm / 60.0).fract() * 60.0 / native_bpm;
                let kick = 0.75 * (-phase * 50.0).exp() * (std::f32::consts::TAU * 73.0 * phase).sin();
                let tone = 0.18 * (std::f32::consts::TAU * 440.0 * t).sin();
                native.extend([kick + tone, kick - tone]);
            }
            let mix = tempo.render(&native, rate, 2).unwrap();
            assert_eq!(mix.len(), output * 2);
            let chord = |i: usize| (mix[2*i] - mix[2*i+1]) * 0.5;
            let cycles = (rate as usize..rate as usize * 5).filter(|&i| chord(i) < 0.0 && chord(i+1) >= 0.0).count();
            assert!((cycles as f32 / 4.0 - 440.0).abs() < 2.0, "cycles {cycles}");
            for beat in 2..12 {
                let target = (rate as usize * beat) / 2;
                let radius = rate as usize / 12;
                let (actual, _) = (target-radius..target+radius).step_by(24).map(|i| {
                    let energy: f32 = (i..i+220).map(|n| (mix[2*n] + mix[2*n+1]).powi(2)).sum();
                    (i,energy)
                }).max_by(|a,b| a.1.total_cmp(&b.1)).unwrap();
                assert!(actual.abs_diff(target) < rate as usize / 32, "beat {beat}, error {} frames", actual.abs_diff(target));
            }
            assert_eq!(&mix[mix.len()-800..], &native[native.len()-800..]);
            assert!(mix.iter().all(|x| x.is_finite() && x.abs() <= 1.0));
            assert!((tempo.media_time(10.0) - tempo.media_time(9.0) - 1.0).abs() < 0.00001);
        }
    }
}
