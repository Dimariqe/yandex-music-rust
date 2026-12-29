use super::*;
use crate::crossfade::{Control, Mix};
use rodio::dynamic_mixer::mixer;

fn tone() -> (Arc<Buf>, Vec<f32>) {
    let mut frame = vec![0u8; 417];
    frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0]);
    let buf = Buf::completed_bytes(frame.repeat(160));
    let samples = (0..88_200)
        .flat_map(|i| {
            let t = i as f32 * std::f32::consts::TAU / 44100.0;
            [
                (t * 1000.0).sin() * 0.32 + (t * 173.0).cos() * 0.12,
                (t * 713.0).sin() * 0.28 - 0.09,
            ]
        })
        .collect();
    (buf, samples)
}

#[test]
fn prefetch_delivers_audio_ahead_of_the_transition_without_repeating_the_entrance() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("entry.wav");
    let rate = 48_000u32;
    let bytes = 2 * rate;
    let mut wav = b"RIFF".to_vec();
    wav.extend((bytes + 36).to_le_bytes());
    wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    wav.extend(rate.to_le_bytes());
    wav.extend(bytes.to_le_bytes());
    wav.extend(b"\x02\0\x10\0data");
    wav.extend(bytes.to_le_bytes());
    for i in 0..rate {
        wav.extend((i as i16).to_le_bytes());
    }
    std::fs::write(&path, &wav).unwrap();
    let (tx, rx) = mpsc::channel();
    let mut e = Engine::new(tx, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    e.paused = false;
    e.loaded = true;
    e.current = Some(tests::test_song(1));
    e.sh().duration = 5.0;
    e.queue.push_back(Track::on_device(path, "Test".into(), String::new()));
    e.prefetch_next();
    e.handle(rx.recv_timeout(Duration::from_secs(5)).unwrap());
    let (_, (_buf, mut decoder)) = e.prefetch.take().unwrap();
    assert!(decoder.current_frame_len().unwrap() >= rate as usize / 5);
    let mut head = decoder.take_head().unwrap();
    let combined = std::iter::from_fn(|| head.sample(rate, 1)).chain(decoder);
    let original = Decoder::new(std::io::Cursor::new(wav)).unwrap();
    assert!(combined.eq(original));
}

#[test]
fn transition_reads_compressed_media_off_the_output_thread() {
    use std::io::{Read, Seek, SeekFrom};
    use symphonia::core::io::MediaSource;

    struct Checked {
        source: crate::stream::Reader,
        output: thread::ThreadId,
        reads: Arc<[AtomicU32; 2]>,
    }
    impl Read for Checked {
        fn read(&mut self, data: &mut [u8]) -> std::io::Result<usize> {
            let from_output = thread::current().id() == self.output;
            self.reads[usize::from(from_output)].fetch_add(1, Ordering::Relaxed);
            self.source.read(data)
        }
    }
    impl Seek for Checked {
        fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
            self.source.seek(pos)
        }
    }
    impl MediaSource for Checked {
        fn is_seekable(&self) -> bool {
            self.source.is_seekable()
        }
        fn byte_len(&self) -> Option<u64> {
            self.source.byte_len()
        }
    }

    let mut frame = vec![0u8; 417];
    frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0]);
    let buf = Buf::completed_bytes(frame.repeat(300));
    let reads: Arc<[AtomicU32; 2]> = Arc::default();
    let next = Decoder::new(Checked {
        source: buf.reader(),
        output: thread::current().id(),
        reads: reads.clone(),
    })
    .unwrap();
    let mut engine = tests::test_engine();
    let (input, mut mix) = mixer::<f32>(2, 44100);
    let output = PlaybackOutput::Mixer(input);
    let zero = rodio::source::Zero::<f32>::new(2, 44100);
    let main = output.connect(&zero).unwrap();
    main.append(zero);
    engine.audio = Some((output, main));
    engine.current = Some(tests::test_song(1));
    engine.queue.push_back(tests::test_song(2));
    engine.paused = false;
    engine.loaded = true;
    engine.media_seconds = 20.0;
    engine.song_cue = 18.0;
    engine.crossfade_seconds = 3;
    engine.prefetch = Some(("2".into(), (buf, next)));
    reads[1].store(0, Ordering::Relaxed);
    engine.begin_overlap();
    assert!(engine.overlap.is_some());
    let deadline = Instant::now() + Duration::from_secs(8);
    while reads[0].load(Ordering::Relaxed) == 0 && reads[1].load(Ordering::Relaxed) == 0 {
        assert!(Instant::now() < deadline);
        assert_eq!(mix.by_ref().take(2048).count(), 2048);
        thread::yield_now();
    }
    assert_eq!(reads[1].load(Ordering::Relaxed), 0);
    assert!(reads[0].load(Ordering::Relaxed) > 0);
}

#[test]
fn exhausted_studio_transition_does_not_freeze_the_player() {
    let (buf, _) = tone();
    let mut engine = tests::test_engine();
    let (input, mut mix) = mixer::<f32>(2, 44100);
    let output = PlaybackOutput::Mixer(input);
    let zero = rodio::source::Zero::<f32>::new(2, 44100);
    let main = output.connect(&zero).unwrap();
    let incoming = output.connect(&zero).unwrap();
    main.append(zero);
    incoming.append(rodio::source::Zero::<f32>::new(2, 44100).take_duration(Duration::from_millis(8)));
    engine.audio = Some((output, main));
    engine.current = Some(tests::test_song(1));
    engine.queue.push_back(tests::test_song(2));
    engine.paused = false;
    engine.loaded = true;
    engine.overlap = Some(Overlap {
        track_id: "2".into(),
        sink: incoming,
        health: Default::default(),
        control: Default::default(),
        tempo: None,
        outgoing: None,
        cue: 0.0,
        buffer: buf,
        duration: Duration::from_secs(2),
        media_seconds: 4.0,
        rendered: true,
    });
    assert_eq!(mix.by_ref().take(8192).count(), 8192);
    assert!(engine.overlap.as_ref().unwrap().sink.empty());
    engine.tick();
    assert!(engine.overlap.is_none());
    assert_eq!(engine.current.as_ref().unwrap().id, "2");
}

#[test]
fn buffered_intro_preserves_the_split_frame_and_stereo_order() {
    let (buf, samples) = tone();
    for skip in [0, 100, 4301, 55122, 85201] {
        let mut next = Decoder::new(buf.reader()).unwrap();
        next.replace_intro(samples.clone());
        assert!(next.skip_intro(
            skip as f32 / 44100.0,
            crate::crossfade::Alignment {
                previous: Default::default(),
                next: Default::default(),
                cue: 0.0,
                tempo: None,
                start: 0.0,
                outgoing: None,
            }
        ));
        let mut head = next.take_head().unwrap();
        let mut output = std::iter::from_fn(|| head.sample(44100, 2)).chain(next);
        for expected in &samples[skip * 2..] {
            assert_eq!(output.next(), Some(*expected));
        }
        let dry = Decoder::new(buf.reader()).unwrap();
        assert!(output.take(3072).eq(dry.take(3072)));
    }
}

#[test]
fn first_stereo_frames_reach_both_output_channels() {
    let (buf, samples) = tone();
    for rate in [48000, 44100, 96000] {
        let (input, mut mixer) = mixer::<f32>(2, rate);
        let output = PlaybackOutput::Mixer(input);
        let mut decoder = Decoder::new(buf.reader()).unwrap();
        decoder.replace_intro(samples.clone());
        let sink = output.connect(&decoder).unwrap();
        sink.append(Eq::new(decoder, Default::default(), Control::default()));
        let played: Vec<_> = mixer.by_ref().take(4096).collect();
        let start = played
            .as_chunks::<2>()
            .0
            .iter()
            .position(|s| s[0].abs() + s[1].abs() > 0.05)
            .unwrap();
        let split = played[start * 2..][..400]
            .as_chunks::<2>()
            .0
            .iter()
            .filter(|s| (s[0] - s[1]).abs() > 0.03)
            .count();
        println!("output {rate}, first nonzero frame {start}, stereo {split}/200");
        assert!(split > 150);
    }
}

#[test]
fn studio_replacing_a_track_with_itself_keeps_the_waveform() {
    let (buf, samples) = tone();
    for rate in [48000, 44100, 96000] {
        for gap in [0, 61, 243, 997] {
            let (input, mut mixer) = mixer::<f32>(2, rate);
            let output = PlaybackOutput::Mixer(input);
            let a = Control::default();
            let b = Control::default();
            let mut first = Decoder::new(buf.reader()).unwrap();
            first.replace_intro(samples.clone());
            let sink = output.connect(&first).unwrap();
            sink.append(Eq::new(first, Default::default(), a.clone()));
            let frames = rate as usize / 3 + 33;
            for _ in 0..frames * 2 {
                mixer.next().unwrap();
            }
            let at = sink.get_pos().as_secs_f32();
            let mut next = Decoder::new(buf.reader()).unwrap();
            next.replace_intro(samples.clone());
            assert!(next.skip_intro(
                at,
                crate::crossfade::Alignment {
                    previous: a.clone(),
                    next: b.clone(),
                    cue: 0.0,
                    tempo: None,
                    start: 0.0,
                    outgoing: None,
                }
            ));
            b.start(
                10,
                0,
                Mix {
                    dense: true,
                    ..Mix::default()
                },
            );
            let mut health = output::Health::default();
            let next = output::Buffered::new(next, &mut health, 1.0);
            let mut source = Eq::new(next, Default::default(), b.clone());
            source.handoff(a);
            for _ in 0..gap * 2 {
                mixer.next().unwrap();
            }
            let join = output.connect(&source).unwrap();
            join.append(source);
            let played: Vec<_> = mixer.by_ref().take(4000).collect();
            let start = (frames + gap) as f64;
            let mut worst = 0.0_f32;
            for (i, pair) in played.as_chunks::<2>().0.iter().enumerate() {
                let t = (start + i as f64) * 44100.0 / rate as f64 - 2.0;
                let k = t.floor() as usize * 2;
                for ch in 0..2 {
                    let expected = samples[k + ch]
                        + (samples[k + 2 + ch] - samples[k + ch]) * t.fract() as f32;
                    worst = worst.max((pair[ch] - expected).abs());
                }
            }
            println!("output {rate}, delayed {gap}, peak error {worst}");
            assert!(worst < 0.05);
            let aligned = (at + b.correction()) as f64;
            assert!((aligned - start / rate as f64).abs() < 1.1 / 44100.0);
        }
    }
}

#[test]
#[ignore = "requires local audio fixtures"]
fn studio_cues_match_continuous_decoding() {
    let dir = std::path::PathBuf::from(std::env::var_os("MUSIC_FIXTURES").unwrap());
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "audio"))
        .collect();
    files.sort();
    assert!(!files.is_empty());
    let mut failed = 0;
    for path in files {
        let buf = Buf::completed_bytes(std::fs::read(&path).unwrap());
        let mut dry = Decoder::new(buf.reader()).unwrap();
        let hz = dry.sample_rate() as usize;
        let channels = dry.channels() as usize;
        let seconds = dry.total_duration().unwrap().as_secs() as usize;
        assert!(seconds > 20);
        let mut start = 0;
        let mut peak = 0.0_f32;
        let mut points = vec![
            1,
            2,
            5,
            11,
            seconds / 2,
            seconds - 9,
            seconds - 8,
            seconds - 7,
            seconds - 6,
            seconds - 5,
            seconds - 4,
        ];
        points.sort_unstable();
        points.dedup();
        for at in points {
            let frame = at * hz * channels;
            assert_eq!(dry.by_ref().take(frame - start).count(), frame - start);
            let mut cue = Decoder::new(buf.reader()).unwrap();
            cue.try_seek(Duration::from_secs(at as u64)).unwrap();
            let width = (hz / 20) * channels;
            for _ in 0..width {
                let error = (dry.next().unwrap() - cue.next().unwrap()).abs();
                assert!(error.is_finite());
                peak = peak.max(error);
            }
            start = frame + width;
        }
        println!(
            "cue {:?} worst sample error {peak:.7}",
            path.file_name().unwrap()
        );
        failed += usize::from(peak > 0.00001);
    }
    assert_eq!(failed, 0);
}
