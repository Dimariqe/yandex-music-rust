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

fn short_audio(sample: i16) -> Audio {
    pcm_audio(sample, 4800)
}

fn pcm_audio(sample: i16, count: u32) -> Audio {
    let mut wav = b"RIFF".to_vec();
    wav.extend((count * 2 + 36).to_le_bytes());
    wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    wav.extend(48_000u32.to_le_bytes());
    wav.extend(96_000u32.to_le_bytes());
    wav.extend(b"\x02\0\x10\0data");
    wav.extend((count * 2).to_le_bytes());
    wav.extend(sample.to_le_bytes().repeat(count as usize));
    let buf = Buf::completed_bytes(wav);
    let decoder = Decoder::new(buf.reader()).unwrap();
    prime_next((buf, decoder))
}

#[test]
fn trailer_audio_has_a_bounded_frame_count_and_soft_edges_without_changing_normal_playback() {
    for speed in SPEEDS {
        let mut health = output::Health::default();
        let audio = short_audio(8192);
        let sample_rate = audio.1.sample_rate();
        let stream = output::Buffered::bounded(audio.1, &mut health, speed, Some(0.06));
        let deadline = Instant::now() + Duration::from_secs(8);
        while !health.draining() {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        let samples: Vec<_> = stream.collect();
        assert_eq!(
            samples.len(),
            (sample_rate as f64 * 0.06 / f64::from(speed)).round() as usize
        );
        assert!(samples.iter().all(|v| v.is_finite()));
        assert!(!health.failed());
        assert_eq!(health.gap(), 0.0);
        if speed == 1.0 {
            assert_eq!(samples[0], 0.0);
            assert_eq!(*samples.last().unwrap(), 0.0);
            assert!(samples[1040..1840].iter().all(|v| *v == 0.25));
            assert!(samples
                .windows(2)
                .all(|pair| (pair[0] - pair[1]).abs() < 0.001));
        }
    }
    let mut health = output::Health::default();
    let normal = output::Buffered::new(short_audio(8192).1, &mut health, 1.0);
    let deadline = Instant::now() + Duration::from_secs(8);
    while !health.draining() {
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    let samples: Vec<_> = normal.collect();
    assert_eq!(samples.len(), 4800);
    assert!(samples.iter().all(|s| *s == 0.25));
}

fn start_test_trailer(e: &mut Engine, count: usize) {
    let t = tests::test_song(41);
    e.cmd(Cmd::PlayList {
        source: Source::List {
            kind: ListKind::Tracks,
            id: "trailer:artists/1".into(),
            title: "Трейлер".into(),
        },
        tracks: vec![t; count].into(),
        start: 0,
        selected: false,
        after: After::Trailer,
    });
}

#[test]
fn trailer_plays_each_occurrence_once_then_pauses_without_switching_to_radio() {
    for repeat in [Repeat::Off, Repeat::One, Repeat::All] {
        let mut e = tests::test_engine();
        let (tx, rx) = mpsc::channel();
        e.tx = tx;
        let (input, mut mix) = mixer::<f32>(2, 48_000);
        e.audio = Some((PlaybackOutput::Mixer(input), Sink::new_idle().0));
        e.crossfade_seconds = 10;
        e.repeat = repeat;
        e.paused = false;
        start_test_trailer(&mut e, 3);
        e.play_loaded(short_audio(8192));
        for i in 0..3 {
            assert_eq!(e.current.as_ref().unwrap().queue_index, Some(i));
            assert!(e.trailer_end.is_some());
            if i < 2 {
                e.handle(rx.recv_timeout(Duration::from_secs(8)).unwrap());
                assert!(e.prefetch.is_some());
            }
            e.tick();
            assert!(e.overlap.is_none() && e.mix_probe.is_none());
            let deadline = Instant::now() + Duration::from_secs(8);
            while !e.health.draining() {
                assert!(Instant::now() < deadline);
                thread::yield_now();
            }
            let samples: Vec<_> = mix.by_ref().take(12_000).collect();
            assert!(samples.iter().filter(|v| **v > 0.02).count() > 4_000);
            e.tick();
            assert_eq!(e.paused, i == 2);
        }
        assert_eq!(e.repeat, repeat);
        assert!(!e.sh().loading && e.trailer_end.is_none());
        assert!(e.source.station().is_none());
        assert!(e.prefetch_target().is_none());
        e.cmd(Cmd::Resume);
        assert!(!e.paused);
        assert!(!e.sink().unwrap().empty());
        assert!(e.trailer_end.is_none());
    }
}

#[test]
fn trailer_seek_cannot_change_a_full_play_of_the_same_recording() {
    let mut e = tests::test_engine();
    let (tx, rx) = mpsc::channel();
    e.tx = tx;
    let (input, _mix) = mixer::<f32>(2, 48_000);
    e.audio = Some((PlaybackOutput::Mixer(input), Sink::new_idle().0));
    e.paused = false;
    start_test_trailer(&mut e, 1);
    e.play_loaded(pcm_audio(8192, 48_000 * 20));
    assert!(e.pending_seek.is_some());
    let ready = rx.recv_timeout(Duration::from_secs(8)).unwrap();
    assert!(matches!(&ready,Msg::TrailerReady{cue,..} if (*cue-6.5).abs()<0.0001));
    e.cmd(Cmd::PlayList {
        source: Source::List {
            kind: ListKind::Tracks,
            id: "search".into(),
            title: String::new(),
        },
        tracks: vec![tests::test_song(41)].into(),
        start: 0,
        selected: true,
        after: After::Loop,
    });
    e.play_loaded(short_audio(-8192));
    e.handle(ready);
    assert!(e.pending_seek.is_none());
    assert!(e.trailer_end.is_none());
    assert_eq!(e.song_cue, 0.);
    assert_eq!(e.media_seconds, 0.1);
}

fn paused_mixer() -> Engine {
    let mut e = tests::test_engine();
    let mut song = tests::test_song(41);
    song.user_requested = true;
    e.current = Some(song);
    tests::attach_mixer(&mut e);
    e.play_loaded(pcm_audio(8192, 48_000 * 4));
    e.cmd(Cmd::Seek(1.25));
    e
}

#[test]
fn a_long_pause_releases_the_output_after_preparing_the_same_audio_position() {
    let mut e = paused_mixer();
    let now = Instant::now();
    e.release_paused_output(now);
    assert_eq!(e.wake_after(), Some(Duration::from_millis(100)));
    e.release_paused_output(now + Duration::from_secs(59));
    assert!(e.sink().unwrap().is_paused() && e.cued.is_none());
    assert_eq!(e.wake_after(), Some(Duration::from_secs(1)));
    while e.audio.is_some() {
        assert!(now.elapsed() < Duration::from_secs(3));
        e.release_paused_output(now + Duration::from_secs(61));
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(e.paused && e.cued.is_some());
    assert_eq!(e.pos(), 1.25);
    assert_eq!(e.wake_after(), None);
    tests::attach_mixer(&mut e);
    e.cmd(Cmd::Resume);
    e.sync();
    assert!(e.sh().playing && e.cued.is_none());
    assert_eq!(e.song_cue, 1.25);
    assert!(!e.sink().unwrap().empty());
}

#[test]
fn a_delayed_pause_cannot_override_play_seek_or_logout() {
    for action in 0..3 {
        let mut e = paused_mixer();
        let now = Instant::now();
        e.release_paused_output(now);
        e.release_paused_output(now + Duration::from_secs(61));
        assert!(matches!(
            e.paused_output,
            Some(PausedOutput::Preparing { .. })
        ));
        match action {
            0 => e.cmd(Cmd::Resume),
            1 => e.cmd(Cmd::Seek(2.5)),
            _ => e.cmd(Cmd::Logout),
        }
        e.tick();
        assert!(e.cued.is_none());
        match action {
            0 => assert!(e.sh().playing && e.audio.is_some()),
            1 => assert!(e.paused && e.audio.is_some() && e.pos() == 2.5),
            _ => assert!(e.paused && e.current_buf.is_none() && e.audio.is_none()),
        }
    }
}

#[test]
fn changing_device_preserves_the_excerpt_boundary_only_until_the_trailer_finishes() {
    let (tx, rx) = mpsc::channel();
    let mut e = tests::test_engine();
    e.tx = tx;
    let (input, _mix) = mixer::<f32>(2, 48_000);
    let output = || (PlaybackOutput::Mixer(input.clone()), Sink::new_idle().0);
    e.audio = Some(output());
    e.paused = false;
    start_test_trailer(&mut e, 1);
    e.play_loaded(pcm_audio(8192, 48_000 * 20));
    e.handle(rx.recv_timeout(Duration::from_secs(8)).unwrap());
    e.cmd(Cmd::Seek(12.0));
    e.switch_output(false);
    assert!(e.paused && e.audio.is_none());
    e.audio = Some(output());
    e.cmd(Cmd::Resume);
    assert_eq!(e.trailer_end, Some(19.0));
    assert_eq!(e.pos(), 12.0);
    let end = e.trailer_end.take().unwrap();
    e.finish_trailer_part(end);
    assert!(e.paused && e.trailer_end.is_none());
    e.switch_output(true);
    e.audio = Some(output());
    e.cmd(Cmd::Resume);
    assert!(!e.paused && e.trailer_end.is_none());
}

#[test]
fn trailer_restart_uses_the_cue_and_a_wave_pending_at_the_end_does_not_pause() {
    let (input, _mix) = mixer::<f32>(2, 48_000);
    let mut e = tests::test_engine();
    e.audio = Some((PlaybackOutput::Mixer(input), Sink::new_idle().0));
    let (tx, rx) = mpsc::channel();
    e.tx = tx;
    e.paused = false;
    start_test_trailer(&mut e, 1);
    e.play_loaded(pcm_audio(8192, 48_000 * 20));
    e.handle(rx.recv_timeout(Duration::from_secs(8)).unwrap());
    assert_eq!(e.trailer_end, Some(19.0));
    e.cmd(Cmd::Seek(12.0));
    e.cmd(Cmd::Prev);
    assert_eq!(e.pos(), 6.5);
    e.start_wave(Source::Wave, true);
    let end = e.trailer_end.take().unwrap();
    e.finish_trailer_part(end);
    assert!(!e.paused);
    assert_eq!(e.source, Source::Wave);
}

#[test]
fn trailer_does_not_cut_a_manual_queue_entry_or_a_previous_song_with_the_same_id() {
    let mut e = tests::test_engine();
    let mut previous = tests::test_song(41);
    previous.queue_index = Some(0);
    e.current = Some(previous.clone());
    e.history.push(previous.clone());
    start_test_trailer(&mut e, 1);
    assert!(e.trailer_slot());
    assert!(e.history.iter().all(|t| t.queue_index.is_none()));
    e.cmd(Cmd::Enqueue {
        track: previous,
        next: true,
    });
    e.cmd(Cmd::Next);
    assert!(!e.trailer_slot());
    assert_eq!(e.current.as_ref().unwrap().id, "41");
    e.cmd(Cmd::Prev);
    assert!(e.trailer_slot());
    e.cmd(Cmd::Prev);
    assert!(!e.trailer_slot());
}

fn short_playlist(album: bool) -> (Engine, rodio::dynamic_mixer::DynamicMixer<f32>) {
    let (input, mix) = mixer::<f32>(2, 48_000);
    let mut e = tests::test_engine();
    e.audio = Some((PlaybackOutput::Mixer(input), Sink::new_idle().0));
    e.paused = false;
    e.volume = 1.0;
    let first = tests::test_song(1);
    let next = tests::test_song(2);
    let kind = if album {
        ListKind::Album
    } else {
        ListKind::Tracks
    };
    e.source = Source::List {
        kind,
        id: "x".into(),
        title: String::new(),
    };
    e.list = Some(ListPlay {
        cursor: 0,
        all: vec![first.clone(), next.clone()].into(),
        deferred: Default::default(),
        after: After::Loop,
    });
    e.cmd(Cmd::Crossfade(if album { 6 } else { 0 }));
    e.current = Some(first);
    e.queue.push_back(next);
    e.start_current();
    e.play_loaded(short_audio(8192));
    e.prefetch = Some(("2".into(), short_audio(-8192)));
    e.tick();
    (e, mix)
}

#[test]
fn ready_track_starts_on_the_next_frame_without_waiting_for_a_player_tick() {
    for album in [false, true] {
        let (mut e, mut mix) = short_playlist(album);
        let deadline = Instant::now() + Duration::from_secs(8);
        while !e.health.draining() {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        let frames: Vec<_> = mix.by_ref().take(2 * (2 + 4_800 + 960)).collect();
        assert_eq!(frames.len(), 2 * (2 + 4_800 + 960));
        assert!(frames[4..9604].iter().all(|v| *v > 0.22));
        assert!(frames[9604..].iter().all(|v| *v < -0.22));
        e.tick();
        assert_eq!(e.current.as_ref().unwrap().id, "2");
        assert!(!e.paused);
        assert!(e.pos() >= 0.014 && e.pos() <= 0.021);
        assert_eq!(e.health.gap(), 0.0);
    }
}

fn prepare_loop(engine: &mut Engine, repeat: Repeat) {
    let (tx, rx) = mpsc::channel();
    engine.tx = tx;
    engine.cmd(Cmd::Repeat(repeat));
    engine.tick();
    assert_eq!(engine.prefetching.as_deref(), Some("1"));
    engine.handle(rx.recv_timeout(Duration::from_secs(3)).unwrap());
    engine.tick();
    assert!(engine.joining());
    let deadline = Instant::now() + Duration::from_secs(2);
    while !engine.health.draining() || !engine.overlap.as_ref().unwrap().health.draining() {
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
}

#[test]
fn repeating_one_uses_the_completed_audio_without_consuming_the_queue() {
    let (mut e, mut mix) = short_playlist(false);
    let current = e.current_buf.clone().unwrap();
    prepare_loop(&mut e, Repeat::One);
    assert!(Arc::ptr_eq(&e.overlap.as_ref().unwrap().buffer, &current));
    let samples: Vec<_> = mix.by_ref().take(2 * (2 + 4800 + 960)).collect();
    assert_eq!(samples.len(), 2 * (2 + 4800 + 960));
    assert!(samples[4..].iter().all(|s| *s > 0.22));
    e.tick();
    assert_eq!(e.current.as_ref().unwrap().id, "1");
    assert_eq!(e.queue.front().unwrap().id, "2");
    assert!(e.history.is_empty());
    assert!(Arc::ptr_eq(e.current_buf.as_ref().unwrap(), &current));
    assert!((0.014..=0.021).contains(&e.sh().position));
    assert_eq!(e.health.gap(), 0.0);
}

#[test]
fn cancelling_repeat_discards_the_armed_copy_even_before_the_next_tick() {
    let (mut e, mut mix) = short_playlist(false);
    prepare_loop(&mut e, Repeat::One);
    assert_eq!(mix.by_ref().take(1024).count(), 1024);
    e.cmd(Cmd::Repeat(Repeat::Off));
    assert!(!e.joining());
    e.prefetch = Some(("2".into(), short_audio(-8192)));
    e.tick();
    assert_eq!(e.overlap.as_ref().unwrap().track_id, "2");
    let end: Vec<_> = mix.by_ref().take(9604).collect();
    assert!(end[8700..].iter().all(|s| *s < -0.22));
    e.tick();
    assert_eq!(e.current.as_ref().unwrap().id, "2");
}

#[test]
fn skipping_a_repeating_track_keeps_the_requested_next_track() {
    let (mut e, mut mix) = short_playlist(false);
    prepare_loop(&mut e, Repeat::One);
    assert_eq!(mix.by_ref().take(1024).count(), 1024);
    e.cmd(Cmd::Next);
    assert_eq!(e.current.as_ref().unwrap().id, "2");
    assert!(!e.joining());
    assert_eq!(e.repeat, Repeat::One);
    assert_eq!(e.history.len(), 1);
    assert!(mix.take(10000).skip(4096).all(|s| s == 0.0));
}

#[test]
fn list_end_only_prepares_another_lap_when_the_rules_allow_it() {
    let (mut e, mut mix) = short_playlist(true);
    e.cancel_overlap(OverlapExit::Discard);
    e.queue.clear();
    e.prefetch = None;
    let current = e.current.as_ref().unwrap().clone();
    e.list = Some(ListPlay {
        cursor: 1,
        all: vec![current].into(),
        deferred: Default::default(),
        after: After::Loop,
    });
    e.rules.stop_at_end = true;
    e.tick();
    assert!(!e.joining() && e.prefetching.is_none());
    prepare_loop(&mut e, Repeat::All);
    let samples: Vec<_> = mix.by_ref().take(2 * (2 + 4800 + 960)).collect();
    assert_eq!(samples.len(), 2 * (2 + 4800 + 960));
    assert!(samples[4..].iter().all(|s| *s > 0.22));
    e.tick();
    assert!(e.loaded);
    assert_eq!(e.current.as_ref().unwrap().id, "1");
    assert_eq!(e.history.len(), 1);
    assert_eq!(e.health.gap(), 0.0);
}

#[test]
fn the_next_local_recording_is_requested_at_handoff_without_a_timer_delay() {
    let (mut e, mut mix) = short_playlist(false);
    let (tx, rx) = mpsc::channel();
    e.tx = tx;
    let file = tempfile::NamedTempFile::new().unwrap();
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut short_audio(4096).0.reader(), &mut bytes).unwrap();
    std::fs::write(file.path(), bytes).unwrap();
    let third = Track::on_device(file.path().to_owned(), "Next".into(), String::new());
    let id = third.id.clone();
    e.queue.push_back(third);
    let deadline = Instant::now() + Duration::from_secs(2);
    while !e.health.draining() || !e.overlap.as_ref().unwrap().health.draining() {
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    assert_eq!(mix.by_ref().take(10000).count(), 10000);
    e.tick();
    assert_eq!(e.current.as_ref().unwrap().id, "2");
    assert_eq!(e.prefetching.as_ref(), Some(&id));
    e.handle(rx.recv_timeout(Duration::from_secs(3)).unwrap());
    e.tick();
    assert_eq!(e.overlap.as_ref().unwrap().track_id, id);
}

#[test]
fn changing_the_next_track_discards_the_armed_stream() {
    let (mut e, mut mix) = short_playlist(false);
    assert!(e.joining());
    assert_eq!(mix.by_ref().take(1024).count(), 1024);
    e.cmd(Cmd::Enqueue {
        track: tests::test_song(3),
        next: true,
    });
    e.tick();
    assert!(e.overlap.is_none());
    assert_eq!(e.queue.front().unwrap().id, "3");
    assert!(mix.by_ref().take(14_400).all(|v| v >= 0.0));
    drop(e);
    assert!(mix.take(1024).count() < 1024);
}

#[test]
fn stream_quality_changes_cancel_future_audio_without_disturbing_the_playing_track() {
    let mut e = paused_mixer();
    let next = tests::test_song(2);
    e.queue.push_back(next.clone());
    e.prefetching = Some(next.id.clone());
    let original = e.current_buf.clone().unwrap();
    let pending = e.prefetch_ticket.begin();
    let revision = e.prefetch_revision;
    e.cmd(Cmd::StreamQualityChanged);
    assert!(pending.cancelled() && e.prefetching.is_none());
    e.prefetching = Some(next.id.clone());
    e.handle(Msg::Prefetch {
        id: next.id.clone(),
        revision,
        res: Ok(short_audio(8192)),
    });
    assert!(e.prefetch.is_none() && e.prefetching.is_some());
    e.handle(Msg::Prefetch {
        id: next.id,
        revision: e.prefetch_revision,
        res: Ok(short_audio(-8192)),
    });
    assert!(e.prefetch.is_some());
    e.cmd(Cmd::StreamQualityChanged);
    assert!(e.prefetch.is_none());
    assert!(e.paused && e.loaded && Arc::ptr_eq(&original, e.current_buf.as_ref().unwrap()));
    assert_eq!(e.pos(), 1.25);
}

#[test]
fn stream_quality_changes_preserve_local_tracks_and_pending_playback() {
    let mut e = tests::test_engine();
    e.current = Some(tests::test_song(1));
    e.prefetching = Some("1".into());
    e.queue.push_back(tests::test_song(2));
    let active = e.prefetch_ticket.begin();
    e.cmd(Cmd::StreamQualityChanged);
    assert!(!active.cancelled());
    assert_eq!(e.prefetching.as_deref(), Some("1"));
    e.loaded = true;
    e.prefetching = None;
    let local = Track::on_device("abc.wav".into(), "title".into(), "artist".into());
    e.prefetch = Some((local.id.clone(), short_audio(8192)));
    e.horizon = Some(Horizon {
        next: local.id.clone(),
        after: "2".into(),
        revision: e.prefetch_revision,
        audio: mpsc::channel().1,
        loaded: Some(short_audio(8192)),
        following: Default::default(),
        _request: Pending::default(),
    });
    e.queue.push_front(local);
    e.cmd(Cmd::StreamQualityChanged);
    assert!(e.prefetch.is_some() && e.horizon.is_none());
}

#[test]
fn stream_quality_changes_keep_the_next_stream_connected_once_armed() {
    let (mut e, mut mix) = short_playlist(false);
    assert!(e.joining());
    e.cmd(Cmd::StreamQualityChanged);
    assert!(e.joining());
    e.cmd(Cmd::Next);
    assert_eq!(e.current.as_ref().unwrap().id, "2");
    let samples: Vec<_> = mix.by_ref().take(4800).collect();
    assert_eq!(samples.len(), 4800);
    assert!(samples[512..].iter().all(|s| *s < -0.22));
}

#[test]
fn unchanged_mix_duration_keeps_the_planner_running() {
    let mut e = tests::test_engine();
    e.cmd(Cmd::Crossfade(6));
    let (sender, receiver) = mpsc::channel();
    e.mix_probe = Some(MixProbe {
        gen: e.gen,
        next: "2".into(),
        seconds: 6,
        advanced: true,
        clock: Arc::default(),
        started: Instant::now(),
        pending: Some(receiver),
        prepared: None,
    });
    e.cmd(Cmd::Crossfade(6));
    assert!(sender.send(None).is_ok());
    e.cmd(Cmd::Crossfade(12));
    assert!(sender.send(None).is_err());
}

#[test]
fn user_skip_releases_the_next_stream_even_before_track_end() {
    let (mut e, mut mix) = short_playlist(false);
    assert!(e.joining());
    assert_eq!(mix.by_ref().take(1024).count(), 1024);
    e.cmd(Cmd::Next);
    assert_eq!(e.current.as_ref().unwrap().id, "2");
    let samples: Vec<_> = mix.by_ref().take(4800).collect();
    assert_eq!(samples.len(), 4800);
    assert!(samples[512..].iter().all(|s| *s < -0.22));
}

#[test]
fn pausing_before_track_end_keeps_the_armed_track_silent() {
    let (mut e, mut mix) = short_playlist(true);
    assert!(e.joining());
    assert_eq!(mix.by_ref().take(1024).count(), 1024);
    e.cmd(Cmd::Pause);
    let samples: Vec<_> = mix.by_ref().take(14_400).collect();
    assert_eq!(samples.len(), 14_400);
    assert!(samples[512..].iter().all(|s| *s == 0.0));
    assert_eq!(e.overlap.as_ref().unwrap().elapsed(), 0.0);
    e.cmd(Cmd::Resume);
    assert!(mix.by_ref().take(4096).skip(512).all(|s| s > 0.22));
    e.cmd(Cmd::Repeat(Repeat::One));
    assert!(e.overlap.is_none());
    assert!(mix.by_ref().take(14_400).all(|v| v >= 0.0));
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
        after: None,
        outgoing: None,
        cue: 0.0,
        standby: None,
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
fn stereo_player_keeps_the_centre_and_surround_channels_in_the_correct_ear() {
    let (input, mut mixer) = mixer::<f32>(2, 48000);
    let output = PlaybackOutput::Mixer(input);
    let mut samples = Vec::new();
    for speaker in [0, 1, 2, 3, 4, 5] {
        let mut frame = [0.0; 6];
        frame[speaker] = 0.8;
        samples.extend(frame.repeat(256));
    }
    let audio = rodio::buffer::SamplesBuffer::new(6, 48000, samples);
    let sink = output.connect(&audio).unwrap();
    sink.append(audio);
    let played: Vec<_> = mixer.by_ref().take(6 * 256 * 2).collect();
    let at = |i: usize| [played[(i * 256 + 128) * 2], played[(i * 256 + 128) * 2 + 1]];
    let [l, r] = at(0);
    assert!(l > 0.1 && r == 0.0);
    assert_eq!(at(1), [0.0, l]);
    let [cl, cr] = at(2);
    assert!(cl > 0.1 && cl == cr, "missing centre: {cl} {cr}");
    assert!((cl / l - std::f32::consts::FRAC_1_SQRT_2).abs() < 0.00001);
    assert_eq!(at(3), [0.0, 0.0]);
    assert_eq!(at(4), [cl, 0.0]);
    assert_eq!(at(5), [0.0, cr]);
}

#[test]
fn pulling_output_while_the_sink_is_being_prepared_keeps_whole_frames() {
    let count = 480u32;
    let mut wav = b"RIFF".to_vec();
    wav.extend((count * 6 + 36).to_le_bytes());
    wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x03\0");
    wav.extend(48_000u32.to_le_bytes());
    wav.extend(288_000u32.to_le_bytes());
    wav.extend(b"\x06\0\x10\0data");
    wav.extend((count * 6).to_le_bytes());
    wav.extend([0, 0, 0, 0, 0, 64].repeat(count as usize));
    let buf = Buf::completed_bytes(wav);
    for advance in [5, 45, 158] {
        let (input, mut mix) = mixer::<f32>(2, 48_000);
        let output = PlaybackOutput::Mixer(input);
        let audio = Decoder::new(buf.reader()).unwrap();
        let start = output::Health::default().after();
        let sink = output.connect_after(&audio, &start).unwrap();
        assert!(mix
            .by_ref()
            .take(advance * 2)
            .eq(std::iter::repeat_n(0.0, advance * 2)));
        sink.append(audio);
        start.release();
        let played: Vec<_> = mix.by_ref().take(96).collect();
        assert_eq!(played.len(), 96);
        assert!(played[8..]
            .as_chunks::<2>()
            .0
            .iter()
            .all(|s| s[0] == s[1] && s[0] > 0.2));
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

fn active_render() -> Engine {
    let (buffer, _) = tone();
    let (input, _mix) = mixer::<f32>(2, 44100);
    let output = PlaybackOutput::Mixer(input);
    let zero = rodio::source::Zero::<f32>::new(2, 44100);
    let current = output.connect(&zero).unwrap();
    let incoming = output.connect(&zero).unwrap();
    current.append(zero);
    incoming.append(rodio::source::Zero::<f32>::new(2, 44100));
    let tempo = crate::crossfade::tempo::Tempo {
        ramp_offset: None,
        drift: Default::default(),
        ratio: 1.0,
        end_ratio: 1.0,
        hold: 0.0,
        release: 1.5,
    };
    let mut engine = tests::test_engine();
    engine.audio = Some((output, current));
    engine.current = Some(tests::test_song(1));
    engine.current_buf = Some(buffer.clone());
    engine.queue.push_back(tests::test_song(2));
    engine.paused = false;
    engine.loaded = true;
    engine.media_seconds = 4.0;
    engine.sh().mix_transition = "mix".to_owned();
    engine.overlap = Some(Overlap {
        track_id: "2".into(),
        sink: incoming,
        health: Default::default(),
        control: Default::default(),
        tempo: None,
        after: None,
        outgoing: Some((2.5, tempo, 0.25)),
        cue: 0.0,
        standby: Some(Decoder::new(buffer.reader()).unwrap()),
        buffer,
        duration: Duration::from_secs(1),
        media_seconds: 4.0,
        rendered: true,
    });
    engine
}

#[test]
fn stream_quality_changes_keep_the_active_studio_render_at_its_audible_position() {
    let mut e = active_render();
    e.cmd(Cmd::StreamQualityChanged);
    assert!(e.overlap.as_ref().is_some_and(|o| o.rendered));
    assert_eq!(e.pos(), 2.75);
    assert_eq!(e.sh().mix_transition, "mix");
    assert!(e.loaded && !e.paused);
    assert!(e.sh().error.is_none());
}

#[test]
fn discarding_a_render_does_not_restart_the_departing_recording() {
    let mut e = active_render();
    e.stop_audio();
    assert_eq!(e.song_cue, 0.0);
    assert!(e.overlap.is_none() && !e.loaded);
    assert!(e.sh().mix_transition.is_empty());
    assert!(e.sh().error.is_none());
}

#[test]
fn replacing_a_playlist_does_not_pause_on_a_damaged_outgoing_track() {
    let mut e = active_render();
    e.current_buf = Some(Buf::completed_bytes(vec![0; 128]));
    e.cmd(Cmd::PlayList {
        source: Source::List { kind: ListKind::Tracks, id: "list".into(), title: "Next".into() },
        tracks: vec![tests::test_song(9)].into(),
        start: 0,
        selected: true,
        after: After::Loop,
    });
    assert_eq!(e.current.as_ref().unwrap().id, "9");
    assert!(e.overlap.is_none());
    assert!(!e.paused);
    assert!(e.sh().error.is_none());
}

#[test]
fn manual_handoff_uses_the_prepared_original_without_reopening_the_recording() {
    for command in [Cmd::Next, Cmd::Jump(0)] {
        let mut e = active_render();
        e.overlap.as_mut().unwrap().buffer = Buf::completed_bytes(Vec::new());
        e.cmd(command);
        assert!(e.overlap.is_none());
        assert_eq!(e.current.as_ref().unwrap().id, "2");
        assert_eq!(e.pos(), 0.0);
        assert!(e.loaded && !e.paused);
        assert!(e.sh().error.is_none());
    }
}

#[test]
fn failed_seek_keeps_the_playable_render_active() {
    for command in [Cmd::Seek(1.0), Cmd::Speed(1.25)] {
        let mut e = active_render();
        e.current_buf = Some(Buf::completed_bytes(vec![0; 128]));
        e.cmd(command);
        assert!(e.overlap.is_some() && e.audio.is_some());
        assert_eq!(e.pos(), 2.75);
        assert_eq!(e.speed, 1.0);
        assert!(!e.paused);
        assert!(e.sh().error.is_some());
    }
}

#[test]
fn seeks_and_speed_changes_keep_the_next_track_ready_during_a_render() {
    for (command, at, speed) in [
        (Cmd::Seek(1.0), 1.0, 1.0),
        (Cmd::SeekBy(-1.0), 1.75, 1.0),
        (Cmd::Speed(1.25), 2.75, 1.25),
        (Cmd::Prev, 0.0, 1.0),
        (Cmd::Crossfade(0), 2.75, 1.0),
    ] {
        let mut e = active_render();
        e.cmd(command);
        assert!(e.overlap.is_none() && e.sh().mix_transition.is_empty());
        assert_eq!(e.prefetch.as_ref().unwrap().0, "2");
        assert!((e.pos() - at).abs() < 0.01);
        assert_eq!(e.speed, speed);
        assert_eq!(e.health.speed, speed);
        assert!(e.loaded && !e.paused);
        assert!(e.sh().error.is_none());
    }
}
