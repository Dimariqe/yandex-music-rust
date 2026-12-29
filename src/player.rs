//! Аудио-движок: очередь, загрузка и предзагрузка треков, фидбек волне, воспроизведение.
//! Живёт в своём потоке, UI шлёт ему команды и читает `Shared`.

use crate::api::{personal_wave_seeds, Account, Api, Batch, Res, Track, WaveQuery, WaveSession, WAVE};
use crate::config::log;
use crate::eq::{Eq, EqParams};
use crate::stream::{Buf, Load, Pending};
use crate::audio_decoder::Decoder;
use rodio::{OutputStream, Sink, Source as _};
use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone, PartialEq, Default, Debug)]
pub enum Status {
    #[default]
    LoggedOut,
    Ready,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum ListKind {
    Playlist,
    Album,
    Artist,
    Familiar,
    Likes,
    Tracks,
}

/// Что сейчас играет.
#[derive(Clone, PartialEq, Debug, Default)]
pub enum Source {
    #[default]
    Wave,
    /// Волна по станции: `artist:ID`, `track:ID`, `album:ID`, `playlist:UID_KIND`.
    Seed { station: String, header: String, title: String },
    Wheel { seeds: Vec<String>, title: String },
    SharedWave { id: String, seeds: Vec<String>, title: String },
    List { kind: ListKind, id: String, title: String },
}

impl Source {
    pub fn station(&self) -> Option<&str> {
        match self {
            Source::Wave => Some(WAVE),
            Source::Seed { station, .. } => Some(station),
            Source::Wheel { seeds, .. } | Source::SharedWave { seeds, .. } => seeds.first().map(String::as_str),
            Source::List { .. } => None,
        }
    }

    pub fn explicit_seeds(&self) -> Option<&[String]> {
        match self {
            Source::Wheel { seeds, .. } | Source::SharedWave { seeds, .. } => Some(seeds),
            _ => None,
        }
    }

    pub fn private_wave(&self) -> bool {
        matches!(self, Source::SharedWave { .. })
    }

    pub fn personal_wave(&self) -> bool {
        match self {
            Source::Wave => true,
            Source::Wheel { seeds, .. } => personal_wave_seeds(seeds),
            _ => false,
        }
    }
}

/// Что играть, когда список закончится.
#[derive(Clone, Debug)]
pub enum After {
    Loop,
    Wave(Source),
    Trailer,
}

const TRAILER_PART: f32 = 12.5;

#[derive(Clone, Copy, PartialEq, Default, Debug)]
pub enum Repeat {
    #[default]
    Off,
    All,
    One,
}

#[derive(Clone)]
struct LyricClock {
    progress: Arc<output::Progress>,
    cue: f32,
    speed: f32,
    tempo: Option<crate::crossfade::tempo::Tempo>,
    outgoing: Option<(crate::crossfade::Control, f32)>,
}

impl LyricClock {
    fn position(&self) -> f32 {
        let mut elapsed = self.progress.elapsed() * self.speed;
        if let Some((control, skip)) = &self.outgoing {
            elapsed += skip + control.correction();
        }
        self.cue
            + self
                .tempo
                .map_or(elapsed, |tempo| tempo.media_time(elapsed))
    }
}

#[derive(Clone, Default)]
pub struct Shared {
    pub status: Status,
    pub uid: String,
    pub login: String,
    pub has_plus: bool,
    pub track: Option<Track>,
    audio: std::sync::Weak<Buf>,
    pub source: Source,
    pub upcoming: Arc<[Track]>,
    pub(crate) list_origin: Option<std::sync::Weak<[Track]>>,
    pub likes_revision: u64,
    pub library_revision: u64,
    like_notice: Option<(Arc<Track>, bool)>,
    pub playing: bool,
    pub loading: bool,
    pub position: f32,
    lyric_clock: Option<LyricClock>,
    pub completed_seeks: u64,
    pub duration: f32,
    pub volume: f32,
    pub speed: f32,
    pub repeat: Repeat,
    pub shuffle: bool,
    pub mix_transition: String,
    pub error: Option<(String, Instant)>,
}

impl Shared {
    pub fn lyric_position(&self) -> f32 {
        if self.playing && !self.loading {
            if let Some(clock) = &self.lyric_clock {
                return clock.position();
            }
        }
        self.position
    }

    pub fn media_duration(&self) -> f32 {
        if self.duration.is_finite() && self.duration > 0.0 {
            self.duration
        } else {
            self.track.as_ref().map_or(0.0, |t| t.duration_ms as f32 / 1000.0)
        }
    }
}

pub(crate) struct MediaClock {
    pub position: f32,
    pub rate: f32,
    seeks: u64,
    at: Instant,
}

impl MediaClock {
    pub fn new(state: &Shared, at: Instant) -> Self {
        Self {
            position: state.position.max(0.0),
            rate: if state.playing { state.speed } else { 0.0 },
            seeks: state.completed_seeks,
            at,
        }
    }

    pub fn discontinuity(&self, next: &Self, tolerance: f32) -> bool {
        let expected = self.position + next.at.saturating_duration_since(self.at).as_secs_f32() * self.rate;
        self.seeks != next.seeks || (next.position - expected).abs() > tolerance
    }

    #[cfg(any(windows, target_os = "macos", test))]
    pub fn should_sync(&self, next: &Self, interval: Option<Duration>) -> bool {
        self.rate != next.rate || self.discontinuity(next, 0.6)
            || (next.rate > 0.0 && interval.is_some_and(|delay| next.at.saturating_duration_since(self.at) >= delay))
    }
}

#[test]
fn media_clock_tracks_the_audible_speed_and_resyncs_small_seeks_without_idle_polling() {
    let at = Instant::now();
    for speed in SPEEDS {
        let mut state = Shared { playing: true, speed, ..Default::default() };
        let mut sent = MediaClock::new(&state, at);
        let interval = Some(Duration::from_secs(5));
        let mut updates = 0;
        for tick in 1..=240 {
            state.position = tick as f32 * speed / 4.0;
            let next = MediaClock::new(&state, at + Duration::from_millis(tick * 250));
            if sent.should_sync(&next, interval) {
                sent = next;
                updates += 1;
            }
        }
        assert_eq!(updates, 12);
        state.playing = false;
        let paused = MediaClock::new(&state, at + Duration::from_secs(60));
        assert!(sent.should_sync(&paused, interval));
        let later = at + Duration::from_secs(65);
        assert!(!paused.should_sync(&MediaClock::new(&state, later), interval));
        state.completed_seeks += 1;
        state.position += 0.125;
        let moved = MediaClock::new(&state, later);
        assert!(paused.should_sync(&moved, interval));
        assert!(paused.discontinuity(&moved, 2.0));
    }
}

pub const SPEEDS: [f32; 5] = [0.75, 1.0, 1.25, 1.5, 2.0];

pub enum Cmd {
    Login { token: String, account: Account },
    Logout,
    PlayPause,
    Pause,
    /// Снять с паузы (если уже играет — ничего не делать).
    Resume,
    Next,
    Prev,
    Seek(f32),
    SeekTrack { id: String, seconds: f32 },
    SeekBy(f32),
    Volume(f32),
    Speed(f32),
    LikeTrack(Track),
    Dislike(Track),
    Wave(Source),
    TrackWave(Track),
    SetWaveFilters { source: Source, finish: WaveFilterResult },
    WaveRoomLeft(String),
    WaveRoomTitle { id: String, title: String },
    PlayDownloads { tracks: TrackSequence, start: usize },
    PlayList { source: Source, tracks: Arc<[Track]>, start: usize, selected: bool, after: After },
    /// Перейти к треку из очереди (индекс в `upcoming`).
    Jump(usize),
    JumpUpcoming { row: usize, tracks: Arc<[Track]>, source: Source },
    Repeat(Repeat),
    CycleRepeat,
    Crossfade(u8),
    StreamQualityChanged,
    AdvancedAutomix,
    Shuffle(bool),
    ToggleShuffle,
    /// «Играть следующим» (`next`) или «Добавить в конец очереди».
    Enqueue { track: Track, next: bool },
    /// Переключатель «Треки 18+».
    AllowExplicit(bool),
    Anticensor(bool),
    CatalogUpdated,
    Rules(crate::playback_rules::PlaybackRules),
}

enum Msg {
    Shutdown,
    Cmd(Cmd),
    Likes(u64, Res<HashSet<String>>),
    LikeSaved { session: u64, track: Track, liked: bool, result: Res<()> },
    Batch { res: Res<Batch>, feedbacks: Vec<serde_json::Value>, replace: bool, gen: u64 },
    WaveFilters { source: Source, res: Res<Batch>, gen: u64, finish: WaveFilterResult },
    SeekReady { gen:u64, revision:u64, result:Option<(Decoder,f32)> },
    Audio { gen: u64, res: Res<Audio>, cue: f32 },
    TrailerReady { gen: u64, audio: Audio, cue: f32 },
    Prefetch { id: String, revision: u64, res: Res<Audio> },
    DislikeFailed(u64, String),
}

type Notify = Arc<dyn Fn() + Send + Sync>;
type WaveFilterResult = Box<dyn FnOnce(Res<()>) + Send>;
type Job = Box<dyn FnOnce() + Send>;
pub type Likes = Arc<Mutex<Arc<HashSet<String>>>>;

struct PendingLike {
    initial: bool,
    feedback: Option<(String, serde_json::Value)>,
}

#[derive(Clone)]
pub struct Player {
    tx: Sender<Msg>,
    shared: Arc<Mutex<Shared>>,
    likes: Likes,
    pub eq: Arc<EqParams>,
    selection: Arc<std::sync::atomic::AtomicU64>,
}

impl Player {
    #[cfg(test)]
    pub(crate) fn set_snapshot(&self, edit: impl FnOnce(&mut Shared)) {
        edit(&mut self.shared.lock().unwrap());
    }

    #[cfg(test)]
    pub(crate) fn recording() -> (Self, impl Fn() -> Vec<Cmd>) {
        let (tx, rx) = mpsc::channel();
        let player = Self {
            tx, shared: Default::default(), likes: Default::default(), eq: Default::default(), selection: Default::default(),
        };
        (player, move || rx.try_iter().filter_map(|msg| match msg {
            Msg::Cmd(cmd) => Some(cmd),
            _ => None,
        }).collect())
    }

    pub fn spawn(notify: Notify) -> Player {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Mutex::new(Shared { volume: 0.6, speed: 1.0, ..Default::default() }));
        let likes: Likes = Default::default();
        let eq: Arc<EqParams> = Default::default();
        let p = Player { tx: tx.clone(), shared: shared.clone(), likes: likes.clone(), eq: eq.clone(), selection: Default::default() };
        thread::Builder::new()
            .name("audio".into())
            .spawn(move || Engine::new(tx, shared, likes, notify, eq).run(rx))
            .expect("audio thread");
        p
    }

    pub fn select(&self) -> u64 {
        self.selection.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
    }

    pub fn selected(&self, id: u64) -> bool {
        self.selection.load(std::sync::atomic::Ordering::SeqCst) == id
    }

    pub fn send(&self, c: Cmd) {
        if matches!(c, Cmd::PlayList { .. } | Cmd::PlayDownloads { .. } | Cmd::TrackWave(_) | Cmd::Wave(_) | Cmd::Prev | Cmd::Next
            | Cmd::Jump(_) | Cmd::JumpUpcoming { .. } | Cmd::Login { .. } | Cmd::Logout | Cmd::PlayPause | Cmd::Pause | Cmd::SetWaveFilters { .. })
            || matches!(&c, Cmd::Dislike(t) if self.shared.lock().unwrap().track.as_ref().is_some_and(|s| s.id == t.id))
        {
            self.select();
        }
        let _ = self.tx.send(Msg::Cmd(c));
    }

    pub fn shutdown(&self) {
        let _ = self.tx.send(Msg::Shutdown);
    }

    pub fn state(&self) -> Shared {
        self.shared.lock().unwrap().clone()
    }

    pub fn current_audio(&self) -> Option<(String, Arc<Buf>)> {
        let state = self.shared.lock().unwrap();
        if state.loading { return None; }
        Some((state.track.as_ref()?.id.clone(), state.audio.upgrade()?))
    }

    pub fn lyric_position(&self, id: &str) -> Option<f32> {
        let state = self.shared.lock().unwrap();
        state
            .track
            .as_ref()
            .filter(|track| track.id == id)
            .map(|_| state.lyric_position())
    }

    pub fn take_like_notice(&self) -> Option<(Arc<Track>, bool)> {
        self.shared.lock().unwrap().like_notice.take()
    }

    pub fn take_error(&self) -> Option<String> {
        self.shared.lock().unwrap().error.take().map(|(message, _)| message)
    }

    pub fn liked_ids(&self) -> Arc<HashSet<String>> {
        self.likes.lock().unwrap().clone()
    }

    pub fn is_liked(&self, id: &str) -> bool {
        self.likes.lock().unwrap().contains(id)
    }

}

/// Сколько живёт сессия волны без прослушивания: оригинал начинает новую через 9 часов.
const WAVE_SESSION_TTL: u64 = 9 * 3600;

/// `from` «Моей волны» у оригинала, когда её запускают с главной.
const WAVE_FROM: &str = "desktop-wave_landing_screen-my_wave-radio-default";

struct WaveState {
    uid: String,
    session: String,
    /// Последний трек волны: с ним сессия клонируется после перезапуска.
    last: String,
    at: u64,
    seeds: Option<Vec<String>>,
}

fn load_wave_state() -> Option<WaveState> {
    let text = std::fs::read_to_string(crate::config::dir().join("wave.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let str_at = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or_default().to_string();
    Some(WaveState {
        uid: str_at("uid"),
        session: str_at("session"),
        last: str_at("last"),
        at: v.get("at").and_then(|x| x.as_u64()).unwrap_or(0),
        seeds: v.get("seeds").and_then(|seeds| serde_json::from_value(seeds.clone()).ok())
            .filter(|seeds: &Vec<String>| personal_wave_seeds(seeds)),
    })
}

fn choose_personal_session(
    session: WaveSession,
    saved: Option<Vec<String>>,
    load_remote: impl FnOnce() -> Option<Vec<String>>,
) -> (WaveSession, Option<Vec<String>>) {
    if matches!(session, WaveSession::Next(_)) {
        return (session, saved);
    }
    let remote = load_remote();
    let changed = remote.as_ref().zip(saved.as_ref()).is_some_and(|(remote, saved)| {
        remote.len() != saved.len() || remote.iter().any(|seed| !saved.contains(seed))
    });
    let session = if changed && matches!(session, WaveSession::Clone(_)) { WaveSession::New } else { session };
    (session, remote.or(saved))
}

/// Где звучит трек — для `/plays`, в тех же полях, что у оригинала.
#[derive(Clone)]
struct PlayContext {
    from: String,
    context: &'static str,
    item: Option<String>,
    playlist: Option<String>,
    /// Сессия волны; пустая у списков.
    session: String,
}

/// Одно прослушивание трека: сколько его реально слушали, была ли пауза и перемотка.
/// Уходит в `/plays`, когда трек сменился.
struct Listen {
    track: Track,
    ctx: PlayContext,
    play_id: String,
    add_time: String,
    start: String,
    played: f64,
    since: Option<Instant>,
    pause: bool,
    seek: bool,
    repeated: bool,
}

impl Listen {
    fn played(&self) -> f64 {
        self.played + self.since.map(|s| s.elapsed().as_secs_f64()).unwrap_or(0.0)
    }

    fn stop(&mut self) {
        if let Some(s) = self.since.take() {
            self.played += s.elapsed().as_secs_f64();
        }
    }

    fn go(&mut self) {
        self.since.get_or_insert_with(Instant::now);
    }
}

/// Случайные 128 бит без отдельной зависимости: sha256 от времени, счётчика и pid.
fn random_u128() -> u128 {
    use sha2::{Digest, Sha256};
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let h = Sha256::digest(format!("{t}:{n}:{}", std::process::id()));
    u128::from_le_bytes(h[..16].try_into().unwrap())
}

/// uuid v4, как `playId` у оригинала.
fn uuid4() -> String {
    let mut b = random_u128().to_be_bytes();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

/// Трек, который качается, и декодер, уже прочитавший его начало.
type Audio = (Arc<Buf>, Decoder);

fn prime_next((buf, mut decoder): Audio) -> Audio {
    decoder.prime();
    (buf, decoder)
}

struct PreparedMix {
    plan: crate::crossfade::Plan,
    intro: Option<Decoder>,
    style: Option<crate::crossfade::advanced::Style>,
}

#[derive(Default)]
struct PlaybackClock {
    position: AtomicU32,
    paused: AtomicBool,
    ready_at: AtomicU32,
    interrupt: crate::crossfade::models::Interrupt,
}

impl PlaybackClock {
    fn update(&self, position: f32, paused: bool) {
        self.position.store(position.to_bits(), Ordering::Relaxed);
        self.paused.store(paused, Ordering::Relaxed);
    }

    fn read(&self) -> crate::crossfade::advanced::Playback {
        crate::crossfade::advanced::Playback {
            position: f32::from_bits(self.position.load(Ordering::Relaxed)),
            paused: self.paused.load(Ordering::Relaxed),
            ready_at: f32::from_bits(self.ready_at.load(Ordering::Relaxed)),
        }
    }
}

struct MixProbe {
    gen: u64,
    next: String,
    seconds: u8,
    advanced: bool,
    clock: Arc<PlaybackClock>,
    started: Instant,
    pending: Option<Receiver<Option<PreparedMix>>>,
    prepared: Option<PreparedMix>,
}

fn overlap_headroom(
    out: &Arc<Buf>,
    next: &Arc<Buf>,
    plan: &crate::crossfade::Plan,
    intro: Option<&Decoder>,
    active: &impl Fn() -> bool,
) -> Option<[u8; 8]> {
    let length = plan.end - plan.start;
    let slices = (length * 80.0).ceil().max(1.0) as usize;
    let hold = (plan.lead_in * 1000.0).round() as u16;
    let fade = ((length * 1000.0).round() as i32 - i32::from(hold)).max(1);
    let peaks = |buf: &Arc<Buf>, position: f32, direction: i32, preview: Option<&Decoder>| {
        let mut src = Decoder::new(buf.reader()).ok()?;
        if position > 0.0 { src.try_seek(Duration::from_secs_f32(position)).ok()?; }
        if let Some(prepared) = preview { src.preview_intro(prepared); }
        let (rate, ch) = (src.sample_rate(), usize::from(src.channels()));
        let control = crate::crossfade::Control::default();
        control.start(direction * fade, hold, plan.mix);
        let mut audio = Eq::new(src, Default::default(), control);
        let count = (length * rate as f32).round() as usize;
        let mut result = Vec::with_capacity(slices);
        for i in 0..slices {
            if !active() { return None; }
            let frames = (i+1) * count / slices - i * count / slices;
            let peak = audio.by_ref().take(frames * ch).fold(0.0_f32, |p,x| p.max(x.abs()));
            result.push(peak);
        }
        Some(result)
    };
    let a = peaks(out, plan.start, -1, None)?;
    let b = peaks(next, plan.cue, 1, intro)?;
    let mut trim = [0u8; 8];
    for (i, (&a, &b)) in a.iter().zip(&b).enumerate() {
        let required = (1.0 - 0.98 / (a+b).max(0.001)).clamp(0.0, 0.45);
        let slot = i * trim.len() / slices;
        trim[slot] = trim[slot].max((required * 255.0).ceil() as u8);
    }
    let raw = trim;
    for (i, t) in trim.iter_mut().enumerate() {
        *t = raw[i.saturating_sub(1)..=(i+1).min(7)].iter().copied().max().unwrap_or(0);
    }
    Some(trim)
}

struct Horizon{
    next:String,
    after:String,
    revision:u64,
    audio:Receiver<Res<Audio>>,
    _request: Pending,
    loaded:Option<Audio>,
    following:crate::crossfade::advanced::Following,
}

impl Horizon{
    fn compatible(&self,revision:u64,queue:&VecDeque<Track>)->bool{
        revision==self.revision && queue.front().is_some_and(|t|t.id==self.next)
            && queue.get(1).is_some_and(|t|t.id==self.after)
    }
    fn publish(&self) {
        if self.following.get().is_some() {return;}
        if let Some((buf,decoder))=&self.loaded {
            if let Some(duration)=decoder.total_duration() {
                let _=self.following.set((buf.clone(),duration.as_secs_f32()));
            }
        }
    }
}

#[derive(Default)]
struct StudioTiming {
    render_ratio: Option<f32>,
}

impl StudioTiming {
    fn observe(&mut self, seconds: u8, elapsed: Duration) {
        let cost = elapsed.as_secs_f32().min(180.0) / f32::from(seconds.max(1));
        self.render_ratio = Some(self.render_ratio.map_or(cost, |old| cost.max(old * 0.8)));
    }

    fn lead(&self, duration: f32, seconds: u8) -> f32 {
        let span = f32::from(seconds);
        let render = span * self.render_ratio.unwrap_or(5.0);
        let margin = span + crate::crossfade::analysis::EDGE_SECONDS;
        (render + margin).clamp(105.0, 180.0).max(duration * 0.40)
    }
}

struct MixContext {
    following:Option<crate::crossfade::advanced::Following>,
    duration: f32,
    next_duration: f32,
    position: f32,
}

impl MixProbe {
    fn start(gen: u64, next: String, seconds: u8, current: Arc<Buf>, upcoming: Arc<Buf>, context: MixContext) -> Self {
        let MixContext { duration, next_duration, position,following } = context;
        use crate::crossfade::analysis::{self, Edge, EDGE_SECONDS};
        let advanced = crate::crossfade::models::ready();
        let clock = Arc::new(PlaybackClock::default());
        clock.update(position, false);
        let alive = Arc::downgrade(&clock);
        let (send, receive) = mpsc::channel();
        thread::spawn(move || {
            let active = || alive.strong_count() > 0;
            let edge = |buf: &Arc<Buf>, start: f32| {
                if !active() { return None; }
                let mut decoder = Decoder::new(buf.reader()).ok()?;
                if start > 0.0 { decoder.try_seek(Duration::from_secs_f32(start)).ok()?; }
                let rate = decoder.sample_rate();
                let channels = decoder.channels();
                Edge::analyze(decoder, rate, channels, start, false, &active)
            };
            let plan = edge(&current, (duration - EDGE_SECONDS).max(0.0)).and_then(|out| {
                let incoming = edge(&upcoming, 0.0)?;
                if !active() { return None; }
                let plan_for = if advanced {analysis::reserve} else {analysis::plan};
                let mut plan = plan_for(&out, &incoming, duration, next_duration, seconds)?;
                let prepare = || {
                    let mut source = Decoder::new(upcoming.reader()).ok()?;
                    if plan.cue > 0.0 { source.try_seek(Duration::from_secs_f32(plan.cue)).ok()?; }
                    if let Some(tempo) = plan.tempo { source.match_tempo(tempo) } else { Some(source) }
                };
                if !active() { return None; }
                let edited = plan.cue > 0.0 || plan.tempo.is_some();
                let mut intro = if edited { prepare() } else { None };
                if edited && intro.is_none() {
                    plan = crate::crossfade::Plan::basic(seconds, duration, next_duration);
                }
                if let Some(trim) = overlap_headroom(&current, &upcoming, &plan, intro.as_ref(), &active) {
                    plan.mix.trim = trim;
                }
                if !active() { return None; }
                if let Some(decoder) = &mut intro { decoder.prime(); }
                Some(PreparedMix { plan, intro, style: None })
            });
            if send.send(plan).is_err() || alive.strong_count()==0 {return;}
            if advanced {
                let Some(inference) = alive.upgrade().map(|clock| clock.interrupt.begin()) else { return };
                let route = crate::crossfade::advanced::Route {
                    current: &current,
                    next: &upcoming,
                    following,
                    inference: inference.as_deref(),
                };
                let result = crate::crossfade::advanced::render_route(
                    route, duration, next_duration,
                    || alive.upgrade().map(|clock| clock.read()), seconds,
                    active,
                    |mix| {
                        let _ = send.send(Some(PreparedMix { plan: mix.plan, intro: Some(mix.intro), style: Some(mix.style) }));
                    },
                );
                if let Err(error) = result {
                    if alive.strong_count() > 0 {
                        log(format!("расширенный автомикс, обычный переход: {error}"));
                    }
                }
            }
        });
        Self { gen, next, seconds, advanced, clock, started: Instant::now(), pending: Some(receive), prepared: None }
    }

    fn poll(&mut self, position: f32, paused: bool) {
        self.clock.update(position, paused);
        while let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(Some(mix)) => {
                    let rendered = mix.style.is_some();
                    if !rendered || position <= mix.plan.start + 0.075 {
                        self.clock.ready_at.store(mix.plan.start.to_bits(), Ordering::Relaxed);
                        self.prepared = Some(mix);
                    }
                    if !self.advanced { self.pending = None; }
                }
                Ok(None) if self.advanced => {}
                Err(mpsc::TryRecvError::Empty) => break,
                _ => self.pending = None,
            }
        }
    }
}

/// Имя выхода Windows по умолчанию. На Linux звук идёт в «default», и за сменой устройства
/// там следит PipeWire или PulseAudio.
#[cfg(windows)]
fn default_output_name() -> Option<String> {
    use rodio::cpal::traits::HostTrait;
    use rodio::DeviceTrait;
    rodio::cpal::default_host().default_output_device()?.name().ok()
}

/// Многоканальные выходы Windows (виртуальные 7.1 у гарнитур) искажают f32, а i32 играют чисто: cpal#892.
#[cfg(windows)]
fn open_surround() -> Option<(OutputStream, rodio::OutputStreamHandle, u16)> {
    use rodio::cpal::traits::HostTrait;
    use rodio::cpal::SampleFormat;
    use rodio::DeviceTrait;
    let dev = rodio::cpal::default_host().default_output_device()?;
    let def = dev.default_output_config().ok()?;
    if def.channels() <= 2 || def.sample_format() == SampleFormat::I32 {
        return None;
    }
    let rate = def.sample_rate();
    let cfg = dev
        .supported_output_configs()
        .ok()?
        .find(|c| c.sample_format() == SampleFormat::I32 && c.channels() == def.channels() && c.min_sample_rate() <= rate && rate <= c.max_sample_rate())?
        .with_sample_rate(rate);
    let out = OutputStream::try_from_device_config(&dev, cfg).ok()?;
    log(format!("аудиовыход: {} каналов, i32", def.channels()));
    Some((out.0, out.1, def.channels()))
}

fn open_output() -> Result<(OutputStream, rodio::OutputStreamHandle, u16),rodio::StreamError> {
    use rodio::cpal::traits::HostTrait;
    use rodio::DeviceTrait;

    #[cfg(windows)]
    if let Some(out) = open_surround() {
        return Ok(out);
    }
    let host = rodio::cpal::default_host();
    let open = |device: rodio::cpal::Device| {
        let config = device.default_output_config().map_err(rodio::StreamError::DefaultStreamConfigError)?;
        let channels = config.channels();
        let (stream, handle) = OutputStream::try_from_device_config(&device, config)?;
        Ok((stream, handle, channels))
    };
    let default = host.default_output_device().ok_or(rodio::StreamError::NoDevice)?;
    open(default).or_else(|error| {
        host.output_devices().ok().and_then(|mut devices| devices.find_map(|dev| open(dev).ok())).ok_or(error)
    })
}

fn load_media(api: Option<&Api>, t: &Track, enabled: bool, budget: Duration, load: &Load) -> Res<Audio> {
    if load.cancelled() { return Err("Загрузка отменена".into()); }
    if let Some(path) = &t.local {
        let buf = Buf::local(path).map_err(|e| format!("Файл недоступен: {e}"))?;
        let mut dec = Decoder::new(buf.reader()).map_err(|e| format!("Не удалось открыть запись: {e}"))?;
        dec.use_duration_hint(t.duration_ms);
        return Ok((buf, dec));
    }
    let api = api.ok_or("Для этого трека нужен вход")?;
    crate::anticensor::resolve(&t.id, enabled && crate::api::allow_explicit(), budget, || load_original(api, t, load))
}

#[cfg(test)]
fn load_track(api: &Api, t: &Track, enabled: bool, budget: Duration) -> Res<Audio> {
    load_media(Some(api), t, enabled, budget, &Load::default())
}

fn load_original(api: &Api, t: &Track, load: &Load) -> Res<Audio> {
    if load.cancelled() { return Err("Загрузка отменена".into()); }
    if t.catalog_only { return Err("Запись недоступна в каталоге".into()); }
    let url = api.stream_url(&t.id, load)?;
    let buf = load.open(&url)?;
    let mut dec = Decoder::streaming(buf.reader()).map_err(|e| format!("не удалось декодировать: {e}"))?;
    dec.use_duration_hint(t.duration_ms);
    Ok((buf, dec))
}

/// Перемешивание без лишних зависимостей (xorshift от времени).
pub fn shuffle<T>(v: &mut [T]) {
    let mut x = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1)
        | 1;
    for i in (1..v.len()).rev() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        v.swap(i, (x % (i as u64 + 1)) as usize);
    }
}

enum End {
    Finished,
    Skip,
    Dislike,
    /// Волну запустили заново: пропуск, но очередь уже свежая.
    Restart,
}

struct ListPlay {
    cursor: usize,
    deferred: VecDeque<Track>,
    all: TrackSequence,
    after: After,
}

enum OverlapExit {
    Resume,
    KeepNext,
    Discard,
}

struct Overlap {
    after: Option<output::StartAfter>,
    track_id: String,
    standby: Option<Decoder>,
    health: output::Health,
    sink: Sink,
    control: crate::crossfade::Control,
    tempo: Option<crate::crossfade::tempo::Tempo>,
    outgoing: Option<(f32,crate::crossfade::tempo::Tempo,f32)>,
    cue: f32,
    buffer: Arc<Buf>,
    duration: Duration,
    media_seconds: f32,
    rendered: bool,
}

impl Overlap {
    fn elapsed(&self) -> f32 {
        (self.sink.get_pos().as_secs_f32() - self.health.gap()).max(0.0)
    }

    fn finished(&self) -> bool {
        self.after.is_none() && ((self.rendered && self.sink.empty())
            || self.elapsed() + self.control.correction() >= self.duration.as_secs_f32())
    }
}

enum PlaybackOutput {
    Device { _stream: OutputStream, handle: rodio::OutputStreamHandle, channels: u16 },
    #[cfg(test)]
    Mixer(Arc<rodio::dynamic_mixer::DynamicMixerController<f32>>),
}

mod downmix;
mod output;
mod sequence;
pub(crate) use sequence::TrackSequence;

impl PlaybackOutput {
    #[cfg(test)]
    fn connect(&self, format: &impl rodio::Source<Item=f32>) -> Result<Sink,rodio::PlayError> {
        self.connect_source(format, None, None)
    }

    fn connect_after(&self, decoder: &Decoder, after: &output::StartAfter) -> Result<Sink,rodio::PlayError> {
        self.connect_source(decoder, decoder.layout(), Some(after))
    }

    fn connect_source(&self, format: &impl rodio::Source<Item=f32>, layout: Option<symphonia::core::audio::Channels>, after: Option<&output::StartAfter>) -> Result<Sink,rodio::PlayError> {
        let (sink, queue) = Sink::new_idle();
        let source = output::Stream::new(queue, format, after);
        let channels = match self {
            Self::Device { channels, .. } => *channels,
            #[cfg(test)]
            Self::Mixer(_) => 2,
        };
        match downmix::Downmix::new(source, layout, channels) {
            Ok(mixed) => self.play(mixed)?,
            Err(original) => self.play(original)?,
        }
        Ok(sink)
    }

    fn play(&self, source: impl rodio::Source<Item=f32> + Send + 'static) -> Result<(),rodio::PlayError> {
        match self {
            Self::Device { handle, .. } => handle.play_raw(source)?,
            #[cfg(test)]
            Self::Mixer(input) => input.add(source),
        }
        Ok(())
    }
}

enum PausedOutput {
    Since(Instant),
    Preparing {
        gen: u64,
        position: f32,
        ready: Receiver<Decoder>,
    },
    Keep,
}

struct PendingSeek {
    target: f32,
    cancel: crate::stream::ReadCancel,
}

#[derive(Clone, Copy)]
struct WaveRetry {
    at: Instant,
    replace: bool,
}

#[derive(Default)]
struct PlayReports {
    waiting: Mutex<Option<VecDeque<serde_json::Value>>>,
    load: Load,
}

impl PlayReports {
    fn submit(self: &Arc<Self>, api: Api, uid: String, mut play: serde_json::Value) {
        {
            let mut waiting = self.waiting.lock().unwrap();
            if let Some(queue) = waiting.as_mut() {
                queue.push_back(play);
                return;
            }
            *waiting = Some(VecDeque::new());
        }
        let reports = self.clone();
        crate::net::background(move || loop {
            if let Err(e) = api.plays(&uid, &play, &reports.load) {
                if reports.load.cancelled() {
                    return;
                }
                log(format!("plays: {e}"));
            }
            let mut waiting = reports.waiting.lock().unwrap();
            let Some(next) = waiting.as_mut().and_then(VecDeque::pop_front) else {
                *waiting = None;
                return;
            };
            play = next;
        });
    }

    fn cancel(&self) {
        self.load.cancel();
        *self.waiting.lock().unwrap() = None;
    }
}

struct Engine {
    tx: Sender<Msg>,
    bg: Sender<Job>,
    reports: Arc<PlayReports>,
    shared: Arc<Mutex<Shared>>,
    likes: Likes,
    account_generation: u64,
    removed_likes: HashSet<String>,
    pending_likes: std::collections::HashMap<String, PendingLike>,
    notify: Notify,
    eq: Arc<EqParams>,
    audio: Option<(PlaybackOutput, Sink)>,
    fade: crate::crossfade::Control,
    speed: f32,
    crossfade_seconds: u8,
    studio_started: bool,
    song_tempo: Option<crate::crossfade::tempo::Tempo>,
    song_cue: f32,
    trailer_end: Option<f32>,
    media_seconds: f32,
    overlap: Option<Overlap>,
    mix_probe: Option<MixProbe>,
    studio_timing: StudioTiming,
    next_tick: Duration,
    paused_output: Option<PausedOutput>,
    /// Выход Windows по умолчанию, на котором открыт звук, и когда его последний раз сверяли.
    #[cfg(windows)]
    out_name: Option<String>,
    #[cfg(windows)]
    out_checked: Instant,
    /// Выход пропал посреди трека: с этого места трек продолжится по Play.
    held_pos: Option<f32>,
    api: Option<Api>,
    uid: String,
    source: Source,
    list: Option<ListPlay>,
    queue: VecDeque<Track>,
    history: Vec<Track>,
    current: Option<Track>,
    current_buf: Option<Arc<Buf>>,
    cued: Option<Decoder>,
    batch_id: String,
    /// Сессия ротора текущей волны; radioStarted уходит в неё, когда она появится.
    session: String,
    radio_started_pending: bool,
    /// Пропуски и дослушанные треки, которые уйдут со следующим запросом треков волны.
    deferred: Vec<serde_json::Value>,
    /// Станция, для которой уже проверена сохранённая сессия «Моей волны».
    played_station: String,
    /// Сессия «Моей волны» с прошлого запуска уже подхвачена (или не нашлась).
    wave_restored: bool,
    personal_seeds: Option<Vec<String>>,
    /// Сессия с прошлого запуска: первый пакет берётся её клоном, как у оригинала.
    clone_pending: bool,
    /// Последний трек волны с прошлого запуска — queue для клона.
    restore_last: Option<String>,
    /// Текущее прослушивание для `/plays`.
    listen: Option<Listen>,
    fetching: bool,
    batch_gen: u64,
    retry_at: Option<WaveRetry>,
    refresh_pending: bool,
    likes_request: Pending,
    batch_request: Pending,
    filter_request: Pending,
    last_wave_choice: Option<Instant>,
    rules: crate::playback_rules::PlaybackRules,
    wave_history: crate::playback_rules::WaveHistory,
    recorded_current: bool,
    empty_batches: u8,
    filtered_cursor: Option<String>,
    gen: u64,
    loaded: bool,
    paused: bool,
    volume: f32,
    repeat: Repeat,
    shuffle: bool,
    prefetch: Option<(String, Audio)>,
    prefetching: Option<String>,
    prefetch_revision: u64,
    prefetch_failure: Option<(String, Instant, u8)>,
    horizon:Option<Horizon>,
    anticensor: bool,
    errors_in_row: u32,
    download_ticket: Pending,
    prefetch_ticket: Pending,
    health: output::Health,
    recoveries: u8,
    seek_revision: u64,
    pending_seek: Option<PendingSeek>,
    tail_indices: VecDeque<usize>,
    appended: VecDeque<Track>,
    horizon_retry: Option<(String,Instant,u8)>,
    retry_current: bool,
    was_playing: bool,
}

impl Engine {
    fn new(tx: Sender<Msg>, shared: Arc<Mutex<Shared>>, likes: Likes, notify: Notify, eq: Arc<EqParams>) -> Self {
        let (bg, bg_rx) = mpsc::channel::<Job>();
        thread::Builder::new()
            .name("bg".into())
            .spawn(move || {
                for job in bg_rx {
                    job();
                }
            })
            .expect("bg thread");
        Engine {
            tx,
            bg,
            reports: Arc::default(),
            shared,
            likes,
            account_generation: 0,
            removed_likes: Default::default(),
            pending_likes: Default::default(),
            notify,
            eq,
            audio: None,
            fade: Default::default(),
            speed: 1.0,
            crossfade_seconds: 0,
            studio_started: false,
            song_tempo: None,
            song_cue: 0.0,
            trailer_end: None,
            media_seconds: 0.0,
            overlap: None,
            mix_probe: None,
            studio_timing: StudioTiming::default(),
            next_tick: Duration::from_millis(200),
            paused_output: None,
            #[cfg(windows)]
            out_name: None,
            #[cfg(windows)]
            out_checked: Instant::now(),
            held_pos: None,
            api: None,
            uid: String::new(),
            source: Source::Wave,
            list: None,
            queue: VecDeque::new(),
            history: Vec::new(),
            current: None,
            current_buf: None,
            cued: None,
            batch_id: String::new(),
            session: String::new(),
            radio_started_pending: false,
            deferred: Vec::new(),
            played_station: String::new(),
            wave_restored: false,
            personal_seeds: None,
            clone_pending: false,
            restore_last: None,
            listen: None,
            fetching: false,
            batch_gen: 0,
            retry_at: None,
            refresh_pending: false,
            likes_request: Pending::default(),
            batch_request: Pending::default(),
            filter_request: Pending::default(),
            last_wave_choice: None,
            rules: Default::default(),
            wave_history: Default::default(),
            recorded_current: false,
            empty_batches: 0,
            filtered_cursor: None,
            gen: 0,
            loaded: false,
            paused: true,
            volume: 0.6,
            repeat: Repeat::Off,
            shuffle: false,
            prefetch: None,
            prefetching: None,
            prefetch_revision: 0,
            prefetch_failure: None,
            horizon:None,
            anticensor: true,
            errors_in_row: 0,
            download_ticket: Default::default(),
            prefetch_ticket: Default::default(),
            health: Default::default(),
            recoveries: 0,
            seek_revision: 0,
            pending_seek: None,
            tail_indices: Default::default(),
            appended: Default::default(),
            horizon_retry: None,
            retry_current: false,
            was_playing: false,
        }
    }

    fn wake_after(&self) -> Option<Duration> {
        if self.paused
            && self.audio.is_none()
            && self.overlap.is_none()
            && self.mix_probe.as_ref().is_none_or(|p| p.pending.is_none())
        {
            self.retry_at.map(|retry| retry.at.saturating_duration_since(Instant::now()))
        } else {
            Some(self.next_tick)
        }
    }

    fn run(mut self, rx: Receiver<Msg>) {
        loop {
            let message = match self.wake_after() {
                Some(delay) => rx.recv_timeout(delay),
                None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match message {
                Ok(msg) => {
                    let shutdown = matches!(msg, Msg::Shutdown);
                    if matches!(&msg, Msg::Cmd(_)) && self.joining() && self.sink().is_some_and(Sink::empty) {
                        self.tick();
                    }
                    self.handle(msg);
                    self.sync();
                    if shutdown { break; }
                    (self.notify)();
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            self.tick();
        }
    }

    // ---------- вспомогательное ----------

    fn sh(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().unwrap()
    }

    fn sink(&self) -> Option<&Sink> {
        self.audio.as_ref().map(|(_, s)| s)
    }

    fn ensure_audio(&mut self) -> bool {
        if self.audio.is_none() {
            match open_output() {
                Ok((stream, handle, channels)) => match Sink::try_new(&handle) {
                    Ok(sink) => {
                        self.audio = Some((PlaybackOutput::Device { _stream:stream, handle, channels }, sink));
                        #[cfg(windows)]
                        {
                            self.out_name = default_output_name();
                        }
                    }
                    Err(e) => log(format!("sink: {e}")),
                },
                Err(e) => log(format!("audio device: {e}")),
            }
        }
        self.audio.is_some()
    }

    fn lyric_clock(&self) -> LyricClock {
        if let Some(overlap) = &self.overlap {
            if let Some((cue, tempo, skip)) = overlap.outgoing {
                return LyricClock {
                    progress: overlap.health.progress.clone(),
                    cue,
                    speed: 1.0,
                    tempo: Some(tempo),
                    outgoing: Some((overlap.control.clone(), skip)),
                };
            }
        }
        LyricClock {
            progress: self.health.progress.clone(),
            cue: self.song_cue,
            speed: self.health.speed,
            tempo: self.song_tempo,
            outgoing: None,
        }
    }

    fn pos(&self) -> f32 {
        if let Some(overlap) = &self.overlap {
            if let Some((start,tempo,skip)) = overlap.outgoing {
                return start+tempo.media_time(skip+overlap.control.correction()+overlap.elapsed());
            }
        }
        match self.sink() {
            Some(s) => {
                let output = (s.get_pos().as_secs_f32()-self.health.gap()).max(0.0) * if self.health.speed > 0.0 { self.health.speed } else { 1.0 };
                self.song_cue + self.song_tempo.map_or(output, |tempo| tempo.media_time(output))
            }
            None => self.held_pos.unwrap_or(0.0),
        }
    }

    /// Звук открыт на одном устройстве и сам за выходом Windows не переходит. Раз в секунду
    /// сверяем выход по умолчанию: сменился или пропал — переоткрываем.
    #[cfg(windows)]
    fn check_output(&mut self) {
        #[cfg(test)]
        if matches!(&self.audio,Some((PlaybackOutput::Mixer(_),_))) {return;}
        if self.audio.is_none() || self.out_checked.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.out_checked = Instant::now();
        let now = default_output_name();
        if now == self.out_name {
            return;
        }
        log(format!("аудиовыход: {} → {}", self.out_name.as_deref().unwrap_or("нет"), now.as_deref().unwrap_or("нет")));
        self.switch_output(now.is_some());
    }

    #[cfg(any(windows, test))]
    fn switch_output(&mut self, available: bool) {
        let pos = self.seek_position();
        self.cancel_overlap(OverlapExit::KeepNext);
        self.health.cancel();
        self.audio = None;
        #[cfg(windows)]
        {
            self.out_name = None;
        }
        if !self.loaded {
            return;
        }
        self.held_pos = Some(pos);
        if let Some(listen) = &mut self.listen {
            listen.stop();
        }
        if !available {
            self.cmd(Cmd::Pause);
        } else if !self.paused {
            self.resume();
        }
        (self.notify)();
    }

    /// Открыть выход заново и продолжить текущий трек из скачанного буфера с места `pos`.
    fn restore_at(&mut self, pos: f32) -> bool {
        let Some(buf) = self.current_buf.clone() else { return false };
        let Some((decoder,at))=Self::prepare_seek(buf.reader(),pos) else {return false;};
        self.apply_seek(decoder,at)
    }

    fn prepare_seek(reader: crate::stream::Reader, pos: f32) -> Option<(Decoder, f32)> {
        let mut decoder = Decoder::streaming(reader).ok()?;
        let mut at=Duration::try_from_secs_f32(pos.max(0.0)).ok()?;
        if let Some(duration)=decoder.total_duration(){at=at.min(duration.saturating_sub(Duration::from_millis(1)));}
        if !at.is_zero(){decoder.seek_from_start(at).ok()?;}
        Some((decoder,at.as_secs_f32()))
    }

    fn apply_seek(&mut self,decoder:Decoder,at:f32)->bool{
        if self.held_pos.is_some() {
            self.cued = Some(decoder);
            self.song_cue = at;
            self.song_tempo = None;
            self.held_pos = Some(at);
            return true;
        }
        let limit = self.trailer_limit(at);
        let Some((output,current)) = &mut self.audio else { return false };
        let start = self.health.after();
        let Ok(sink) = output.connect_after(&decoder, &start) else { return false };
        sink.pause();
        sink.set_volume(self.volume * self.volume);
        self.fade = Default::default();
        self.trailer_end = limit.map(|s| at + s);
        sink.append(Eq::new(
            output::Buffered::bounded(decoder, &mut self.health, self.speed, limit),
            self.eq.clone(),
            self.fade.clone(),
        ));
        *current = sink;
        if !self.paused {
            current.play();
        }
        start.release();
        self.song_cue = at;
        self.song_tempo = None;
        self.held_pos = None;
        true
    }

    fn seek_position(&self) -> f32 {
        self.pending_seek.as_ref().map_or_else(|| self.pos(), |job| job.target)
    }

    fn cancel_seek(&mut self) {
        if let Some(job) = self.pending_seek.take() {
            job.cancel.cancel();
        }
    }

    fn seek_track(&mut self, pos: f32) {
        if !self.loaded || !pos.is_finite() { return; }
        let pos = if self.media_seconds > 0.0 {
            pos.clamp(0.0, (self.media_seconds - 0.001).max(0.0))
        } else {
            pos.max(0.0)
        };
        if self.audio.is_none() && self.cued.is_none() && self.paused {
            if self.held_pos.is_none() { return; }
            self.cancel_seek();
            self.held_pos = Some(pos);
            self.after_seek();
            return;
        }
        if let Some(buf) = self.current_buf.as_ref().filter(|b| !b.complete()).cloned() {
            if self.overlap.is_some() {
                self.cancel_overlap(OverlapExit::KeepNext);
            }
            if let Some(job) = &mut self.pending_seek {
                if job.target != pos {
                    job.target = pos;
                    job.cancel.cancel();
                }
                return;
            }
            self.seek_revision = self.seek_revision.wrapping_add(1);
            let (gen, revision, tx) = (self.gen, self.seek_revision, self.tx.clone());
            let (reader, cancel) = buf.interruptible();
            self.pending_seek = Some(PendingSeek { target: pos, cancel });
            crate::net::playback(move || {
                let result = Self::prepare_seek(reader, pos);
                let _ = tx.send(Msg::SeekReady { gen, revision, result });
            });
            return;
        }
        self.cancel_seek();
        if !self.restore_at(pos) {
            self.seek_failed();
            return;
        }
        self.after_seek();
    }

    fn seek_failed(&mut self) {
        if self.held_pos.is_some() {
            self.paused = true;
            if self.current_buf.as_ref().is_some_and(|buf| buf.failed()) {
                self.retry_current = true;
                self.error("Загрузка прервалась. Нажмите воспроизведение, чтобы повторить");
                return;
            }
        } else {
            self.speed = if self.health.speed > 0.0 { self.health.speed } else { 1.0 };
        }
        self.error("Не удалось перемотать трек");
    }

    fn after_seek(&mut self){
        self.paused_output = None;
        if self.overlap.is_some() {
            self.cancel_overlap(OverlapExit::KeepNext);
        }
        let at = self.pos();
        if !self.paused && self.cued.is_some() {
            self.resume_ready();
        }
        {
            let mut s = self.sh();
            s.completed_seeks = s.completed_seeks.wrapping_add(1);
            s.position = at;
            s.lyric_clock = None;
        }
        if let Some(probe) = self.mix_probe.as_ref().filter(|p| p.advanced) {
            let rendered = probe.prepared.as_ref().filter(|m| m.style.is_some());
            let rewind = at < probe.clock.read().position;
            if rendered.is_some_and(|m| at > m.plan.start) || (rewind && rendered.is_none()) {
                self.mix_probe = None;
            } else {
                probe.clock.update(at, self.paused);
            }
        }
    }

    fn error(&self, e: impl Into<String>) {
        let e = e.into();
        log(format!("error: {e}"));
        self.sh().error = Some((e, Instant::now()));
        (self.notify)();
    }

    fn feedback(&mut self, kind: &'static str, track: Option<&Track>, played: Option<f64>) {
        self.send_feedback(kind, track, played, true);
    }

    /// `from` волны, как у оригинала: «Моя волна» с главной или волна по исполнителю, альбому…
    fn rotor_from(station: &str) -> String {
        if station == WAVE {
            WAVE_FROM.to_string()
        } else {
            format!("desktop-radio-{}-default", station.replace(':', "-"))
        }
    }

    fn active_wave_track(&self, track: &Track) -> bool {
        track
            .wave_batch
            .as_deref()
            .is_some_and(|origin| origin.session == self.session)
    }

    /// Фидбек волне. Пропуск, дизлайк и «дослушал» при `defer` ждут следующего запроса треков
    /// и уходят вместе с ним, как у оригинала; «назад» он отправляет сразу.
    fn send_feedback(
        &mut self,
        kind: &'static str,
        track: Option<&Track>,
        played: Option<f64>,
        defer: bool,
    ) {
        if track.is_some_and(|t| t.local.is_some()) {
            return;
        }
        let Some(station) = self.source.station() else {
            return;
        };
        let Some(api) = self.api.clone() else { return };
        if self.session.is_empty() && kind == "radioStarted" {
            self.radio_started_pending = true;
            return;
        }
        // Фидбек идёт с пакетом самого трека: следующий пакет часто приходит, пока доигрывает прошлый.
        let origin = track.and_then(|t| t.wave_batch.as_deref());
        let station = origin.map_or(station, |origin| &origin.station);
        let session = origin
            .map_or(&self.session, |origin| &origin.session)
            .clone();
        let batch = origin.map_or(&self.batch_id, |origin| &origin.id);
        let length = track
            .filter(|t| kind == "trackFinished" && t.duration_ms > 0)
            .map(|t| t.duration_ms as f64 / 1000.0);
        let track = track.map(|t| t.full_id());
        let from = Self::rotor_from(station);
        if session.is_empty() {
            let station = station.to_owned();
            let batch = batch.clone();
            if self.source.private_wave() {
                return;
            }
            let _ = self.bg.send(Box::new(move || {
                if let Err(e) = api.feedback(&station, kind, track.as_deref(), played, &batch, &from) {
                    log(format!("feedback {kind}: {e}"));
                }
            }));
            return;
        }
        let body = crate::api::session_event(kind, track.as_deref(), played, length, batch, &from);
        if defer && session == self.session && matches!(kind, "skip" | "dislike" | "trackFinished")
        {
            self.deferred.push(body);
            return;
        }
        let _ = self.bg.send(Box::new(move || {
            if let Err(e) = api.session_feedback(&session, &body) {
                log(format!("feedback {kind}: {e}"));
            }
        }));
    }

    /// Отложенные фидбеки, которые не ушли с запросом треков, отправляются отдельно.
    fn flush_feedback(&mut self) {
        if self.deferred.is_empty() {
            return;
        }
        let list = std::mem::take(&mut self.deferred);
        let (Some(api), false) = (self.api.clone(), self.session.is_empty()) else { return };
        let session = self.session.clone();
        let _ = self.bg.send(Box::new(move || {
            for body in list {
                if let Err(e) = api.session_feedback(&session, &body) {
                    log(format!("feedback: {e}"));
                }
            }
        }));
    }

    /// Контекст `/plays` для трека, который сейчас заиграл.
    fn play_context(&self, track: &Track) -> PlayContext {
        let radio = |item: &str| {
            let origin = track.wave_batch.as_deref();
            let station = origin.map_or(item, |batch| &batch.station);
            PlayContext {
                from: Self::rotor_from(station),
                context: "radio",
                item: Some(station.to_owned()),
                playlist: None,
                session: origin.map_or(&self.session, |batch| &batch.session).clone(),
            }
        };
        let list = |from: &str, context: &'static str, item: Option<String>, playlist: Option<String>| PlayContext {
            from: from.to_string(),
            context,
            item,
            playlist,
            session: String::new(),
        };
        match &self.source {
            Source::Wave
            | Source::Seed { .. }
            | Source::Wheel { .. }
            | Source::SharedWave { .. } => radio(self.source.station().unwrap_or(WAVE)),
            Source::List { kind, id, .. } => match kind {
                ListKind::Album => list("desktop-album-album-default", "album", Some(id.clone()), None),
                ListKind::Artist | ListKind::Familiar => list("desktop-artist-artist-default", "artist", Some(id.clone()), None),
                ListKind::Playlist => list("desktop-playlist-playlist-default", "playlist", Some(id.clone()), Some(id.clone())),
                ListKind::Likes => {
                    let likes = format!("{}:3", self.uid);
                    list("desktop-playlist-playlist-default", "playlist", Some(likes.clone()), Some(likes))
                }
                ListKind::Tracks if id == "search" => list("desktop-search-search-default", "search", None, None),
                ListKind::Tracks => list("desktop-other-other-default", "other", None, None),
            },
        }
    }

    /// Трек стал текущим: новое прослушивание. Время слушания идёт, только когда трек звучит.
    fn begin_listen(&mut self, track: &Track, repeated: bool) {
        if track.local.is_some() { self.listen = None; return; }
        let ctx = self.play_context(track);
        let radio = ctx.context == "radio";
        let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
        self.listen = Some(Listen {
            track: track.clone(),
            ctx,
            play_id: uuid4(),
            add_time: format!("{:016}-{}", random_u128() % 10_000_000_000_000_000, ms.div_ceil(1000)),
            start: crate::api::iso_now(),
            played: 0.0,
            since: (self.loaded && !self.paused).then(Instant::now),
            pause: false,
            // В волне оригинал всегда шлёт seek: при старте трека плеер ставит его на начало.
            seek: radio,
            repeated,
        });
    }

    /// Трек сменился: фидбек волне (если нужен) и запись в `/plays`, как у оригинала.
    /// Второй раз для того же прослушивания ничего не шлёт.
    fn end_current(&mut self, fb: Option<&'static str>, defer: bool, reason: &'static str) {
        let Some(mut l) = self.listen.take() else { return };
        l.stop();
        let len = l.track.duration_ms as f64 / 1000.0;
        let near = |x: f64| if (len - x).abs() < 0.5 { len } else { round3(x) };
        let played = near(l.played());
        let end = if reason == "finish" { len } else { near(self.pos() as f64) };
        if let Some(kind) = fb {
            let t = l.track.clone();
            self.send_feedback(kind, Some(&t), Some(played), defer);
        }
        if self.source.private_wave() {
            return;
        }
        let (Some(api), false) = (self.api.clone(), self.uid.is_empty()) else { return };
        let t = &l.track;
        let mut play = serde_json::json!({
            "playId": l.play_id,
            "from": l.ctx.from,
            "totalPlayedSeconds": played,
            "endPositionSeconds": end,
            "trackLengthSeconds": len,
            "timestamp": crate::api::iso_now(),
            "context": l.ctx.context,
            "contextItem": l.ctx.item,
            "addTracksToPlayerTime": l.add_time,
            "fromCache": false,
            "isRestored": false,
            "audioAuto": "none",
            "audioOutputName": "Динамик",
            "audioOutputType": "Speaker",
            "trackId": t.id,
            "seek": l.seek,
            "pause": l.pause,
            "startTimestamp": l.start,
            "maxPlayerStage": "play",
            "isRepeated": l.repeated,
            "changeReason": reason,
            "isLivePlayableIndex": l.ctx.context == "radio",
        });
        if let Some(a) = &t.album_id {
            play["albumId"] = a.clone().into();
        }
        if let Some(p) = &l.ctx.playlist {
            play["playlistId"] = p.clone().into();
        }
        if l.ctx.context == "radio" {
            let batch = t
                .wave_batch
                .as_deref()
                .map_or(&self.batch_id, |origin| &origin.id)
                .clone();
            play["radioSessionId"] = l.ctx.session.clone().into();
            play["batchId"] = batch.into();
            play["isFromAutoflow"] = false.into();
            play["isFromPumpkin"] = false.into();
        }
        self.reports.submit(api, self.uid.clone(), play);
    }

    /// queue для следующего пакета, как у оригинала: трек, на котором сменился трек, и тот,
    /// что заиграл после него. Всю историю оригинал туда не кладёт.
    fn rotor_queue(&self) -> Vec<String> {
        let mut q: Vec<String> = self
            .history
            .last()
            .filter(|t| self.active_wave_track(t))
            .map(|t| t.full_id())
            .into_iter()
            .collect();
        if let Some(c) = self
            .current
            .as_ref()
            .filter(|t| t.local.is_none() && (t.wave_batch.is_none() || self.active_wave_track(t)))
        {
            q.push(c.full_id());
        }
        if let Some(cursor) = &self.filtered_cursor {
            if !q.contains(cursor) {
                q.push(cursor.clone());
            }
        }
        q
    }

    fn stop_audio(&mut self) {
        self.paused_output = None;
        self.download_ticket.cancel();
        self.health.cancel();
        self.cancel_seek();
        self.trailer_end = None;
        self.cued = None;
        self.retry_current = false;
        self.mix_probe=None;
        self.song_cue = 0.0; self.song_tempo = None;
        self.cancel_overlap(OverlapExit::Discard);
        if let Some(s) = self.sink() {
            s.stop();
        }
        self.loaded = false;
        self.held_pos = None;
    }

    fn clear_queue(&mut self) {
        self.cancel_overlap(OverlapExit::Discard);
        self.flush_feedback();
        self.queue.clear();
        for t in self.current.iter_mut().chain(&mut self.history) {
            t.queue_index = None;
        }
        self.tail_indices=VecDeque::new();
        self.appended = VecDeque::new();
        self.clear_preparation();
        self.invalidate_wave();
    }

    fn invalidate_wave(&mut self) {
        self.batch_request.cancel();
        self.filter_request.cancel();
        self.clone_pending = false;
        self.restore_last = None;
        self.radio_started_pending = false;
        self.fetching = false;
        self.batch_gen += 1;
        self.retry_at = None;
        self.refresh_pending = false;
        self.empty_batches = 0;
        self.filtered_cursor = None;
        self.batch_id.clear();
        self.session.clear();
    }

    fn reset_account(&mut self) {
        self.reset();
        self.account_generation += 1;
        std::mem::take(&mut self.reports).cancel();
        self.likes_request.cancel();
        self.removed_likes = Default::default();
        self.pending_likes = Default::default();
        self.sh().like_notice = None;
        *self.likes.lock().unwrap() = Default::default();
        self.sh().likes_revision += 1;
    }

    fn reset(&mut self) {
        self.stop_audio();
        self.audio = None;
        self.gen += 1;
        self.paused = true;
        self.errors_in_row = 0;
        self.clear_queue();
        self.history.clear();
        self.listen = None;
        self.played_station.clear();
        self.last_wave_choice = None;
        self.wave_restored = false;
        self.personal_seeds = None;
        self.current = None;
        self.current_buf = None;
        self.list = None;
        self.source = Source::Wave;
        let mut s = self.sh();
        s.track = None;
        s.source = Source::Wave;
        s.list_origin = None;
        s.audio = Default::default();
        s.loading = false;
        s.playing = false;
        s.duration = 0.0;
        s.position = 0.0;
        s.lyric_clock = None;
        s.upcoming = Arc::default();
        s.mix_transition.clear();
    }

    fn set_source(&mut self, src: Source) {
        if src.private_wave() || self.source.private_wave() {
            self.history.clear();
            self.played_station.clear();
            self.gen += 1;
            self.stop_audio();
            self.current = None;
            self.current_buf = None;
            self.sh().track = None;
        }
        self.source = src.clone();
        let mut s = self.sh();
        s.list_origin = self.list.as_ref().map(|l| Arc::downgrade(&l.all.source));
        s.source = src;
    }

    /// Состояние движка → Shared для UI.
    fn sync(&mut self) {
        let playing =
            self.loaded && !self.paused && self.sink().map(|s| !s.is_paused()).unwrap_or(false);
        if playing
            && self.crossfade_seconds > 0
            && self.repeat != Repeat::One
            && self.speed == 1.0
            && !self.trailer_list()
        {
            if !self.studio_started {
                crate::crossfade::models::playback_started();
                self.studio_started = true;
            }
            crate::crossfade::models::mark_playback();
        }
        let pos = if self.loaded { self.pos() } else { 0.0 };
        let upcoming = self.queue.iter().take(30);
        let mut s = self.shared.lock().unwrap();
        s.playing = playing;
        if self.loaded {
            s.loading = self.held_pos.is_some() && self.pending_seek.is_some() && !self.paused;
        }
        s.position = pos;
        s.lyric_clock = playing.then(|| self.lyric_clock());
        s.volume = self.volume;
        s.speed = self.speed;
        s.repeat = self.repeat;
        s.shuffle = self.shuffle;
        if !upcoming.clone().eq(s.upcoming.iter()) {
            s.upcoming = upcoming.cloned().collect();
        }
    }

    // ---------- главный цикл ----------

    fn release_paused_output(&mut self, now: Instant) {
        if !self.paused || self.audio.is_none() || self.overlap.is_some() {
            self.paused_output = None;
            return;
        }
        if !self.loaded && self.current.is_none() {
            self.paused_output = None;
            self.audio = None;
            return;
        }
        if !self.loaded
            || self.pending_seek.is_some()
            || self.song_tempo.is_some()
            || self.trailer_end.is_some()
            || self.speed != 1.0
            || self.health.failed()
            || self.retry_current
            || self.held_pos.is_some()
            || !self.sink().is_some_and(|s| s.is_paused() && !s.empty())
        {
            self.paused_output = None;
            return;
        }
        self.next_tick = if self.paused_output.is_none() {
            Duration::from_millis(100)
        } else {
            Duration::from_secs(1)
        };
        let state = self.paused_output.get_or_insert(PausedOutput::Since(now));
        match state {
            PausedOutput::Since(since)
                if now.saturating_duration_since(*since) >= Duration::from_secs(60) =>
            {
                let Some(buf) = self.current_buf.as_ref().filter(|b| b.complete()).cloned() else {
                    return;
                };
                let position = self.pos();
                let (send, ready) = mpsc::channel();
                self.paused_output = Some(PausedOutput::Preparing {
                    gen: self.gen,
                    position,
                    ready,
                });
                crate::net::playback(move || {
                    if let Some((decoder, at)) = Self::prepare_seek(buf.reader(), position) {
                        if at == position {
                            let _ = send.send(decoder);
                        }
                    }
                });
            }
            PausedOutput::Preparing {
                gen,
                position,
                ready,
            } => match ready.try_recv() {
                Ok(decoder) => {
                    let (gen, position) = (*gen, *position);
                    self.paused_output = None;
                    if gen == self.gen && self.pos() == position {
                        self.health.cancel();
                        self.audio = None;
                        self.held_pos = Some(position);
                        self.cued = Some(decoder);
                        self.song_cue = position;
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.paused_output = Some(PausedOutput::Keep)
                }
                Err(mpsc::TryRecvError::Empty) => {}
            },
            _ => {}
        }
    }

    fn tick(&mut self) {
        self.next_tick = Duration::from_millis(200);
        self.release_paused_output(Instant::now());
        let head = self.prefetch_target().map(|t| t.id.as_str());
        let stale = self.prefetch.as_ref().is_some_and(|(id, _)| Some(id.as_str()) != head);
        if self.prefetching.as_deref().is_some_and(|id| {
            head != Some(id) && (self.loaded || self.current.as_ref().is_none_or(|t| t.id != id))
        }) {
            self.prefetch_ticket.cancel();
            self.prefetching = None;
            self.prefetch_revision += 1;
        }
        if stale {
            self.prefetch = None;
        }
        if self.horizon.as_ref().is_some_and(|h| !h.compatible(self.prefetch_revision, &self.queue)) {
            self.horizon = None;
        }
        let position = self.mix_probe.as_ref().map(|_| self.pos());
        if let (Some(probe), Some(position)) = (&mut self.mix_probe,position) {
            let measuring = probe.advanced && probe.pending.is_some();
            probe.poll(position, self.paused);
            if measuring && probe.pending.is_none() && probe.prepared.as_ref().is_some_and(|mix| mix.style.is_some()) {
                self.studio_timing.observe(probe.seconds, probe.started.elapsed());
            }
            if probe.gen != self.gen || probe.seconds != self.crossfade_seconds || probe.advanced != crate::crossfade::models::ready()
                || self.queue.front().is_none_or(|track| track.id != probe.next) {
                self.mix_probe = None;
            }
        }
        #[cfg(windows)]
        self.check_output();
        if let Some(retry) = self.retry_at {
            let remaining = retry.at.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.retry_at = None;
                self.fetch_batch_with(retry.replace);
            } else {
                self.next_tick = self.next_tick.min(remaining);
            }
        }
        if self.overlap.as_ref().is_some_and(|overlap| self.prefetch_target().is_none_or(|t| t.id != overlap.track_id)) {
            self.cancel_overlap(OverlapExit::Resume);
        }
        if self.pending_seek.is_none() && self.loaded && !self.paused && (self.sink().is_some_and(Sink::empty) && !self.overlap.as_ref().is_some_and(|o| o.rendered)
            || self.overlap.as_ref().is_some_and(Overlap::finished)) {
            if self.health.failed() || self.current_buf.as_ref().is_some_and(|b|b.failed()) {
                let position=self.sh().position;
                if self.joining() {
                    self.cancel_overlap(OverlapExit::KeepNext);
                }
                if self.overlap.is_some() {
                    self.advance(End::Skip);
                } else if self.recoveries<2 && self.api.is_some() {
                    self.recoveries+=1;
                    self.restart_original(position);
                } else {
                    self.stop_audio();
                    self.current_buf=None;
                    if let Some(l)=&mut self.listen {l.stop();}
                    self.paused=true;
                    self.retry_current=true;
                    self.sh().loading=false;
                    self.error("Загрузка прервалась. Нажмите воспроизведение, чтобы повторить");
                }
                self.sync();
                (self.notify)();
                return;
            }
            if let Some(end) = self.trailer_end.take() {
                self.finish_trailer_part(end);
                self.sync();
                (self.notify)();
                return;
            }
            if self.repeat == Repeat::One && self.current_buf.is_some() {
                if let Some(l) = &mut self.listen {
                    l.repeated = true;
                }
                self.end_current(None, true, "finish");
                if self.replay() {
                    if let Some(t) = self.current.clone() {
                        self.begin_listen(&t, false);
                    }
                    self.sync();
                    self.prefetch_next();
                    (self.notify)();
                    return;
                }
            }
            self.advance(End::Finished);
            self.sync();
            if self.loaded { self.prefetch_next(); }
            (self.notify)();
            return;
        }
        if self.pending_seek.is_none() && self.loaded && !self.paused {
            if let Some(end) = self.trailer_end {
                self.next_tick =
                    Duration::from_secs_f32(((end - self.pos()) / self.speed).clamp(0.010, 0.200));
            } else if self.overlap.is_none() && !self.trailer_list() {
                if self.repeat != Repeat::One && self.speed == 1.0 && self.crossfade_seconds > 0 && !self.queue.is_empty() {
                    self.plan_ahead();
                    self.begin_overlap();
                } else {
                    self.prepare_continuation();
                }
            }
            if self.joining() {
                let left = (self.media_seconds - self.pos()) / self.speed;
                self.next_tick = Duration::from_secs_f32(if self.health.draining() {
                    left.clamp(0.010, 0.050)
                } else {
                    left.clamp(0.050, 0.200)
                });
            }
        }
        self.sync();
        if self.loaded && self.prefetch.is_none() && self.prefetching.is_none() {
            self.prefetch_next();
        }
        let playing = self.sh().playing;
        if playing != self.was_playing {
            self.was_playing = playing;
            (self.notify)();
        }
    }

    fn replay(&mut self) -> bool {
        let Some(buf) = &self.current_buf else { return false };
        if let Some(next) = self.overlap.take().filter(|o| o.after.is_some() && Arc::ptr_eq(buf, &o.buffer)) {
            let Some((_, current)) = &mut self.audio else { return false };
            if let Some(after) = next.after { after.release(); }
            *current = next.sink;
            self.health = next.health;
            self.fade = next.control;
            self.held_pos = None;
            self.song_cue = 0.0;
            self.song_tempo = None;
            return true;
        }
        self.restore_at(0.0)
    }

    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Shutdown => {
                self.paused = true;
                self.overlap = None;
                self.stop_audio();
                self.audio = None;
                self.sh().loading = false;
            }
            Msg::Cmd(c) => self.cmd(c),
            Msg::Likes(session, res) => {
                if session != self.account_generation { return; }
                match res {
                    Ok(ids) => self.install_likes(ids),
                    Err(e) => log(format!("likes: {e}")),
                }
            }
            Msg::LikeSaved { session, track, liked, result } => {
                if session == self.account_generation {
                    self.finish_like(track, liked, result);
                }
            }
            Msg::Batch { res, mut feedbacks, replace, gen } => {
                if gen != self.batch_gen {
                    return;
                }
                self.fetching = false;
                match res {
                    Ok(b) => {
                        let refresh = std::mem::take(&mut self.refresh_pending);
                        self.on_batch(b, replace);
                        if refresh && !self.fetching {
                            self.refresh_wave();
                        }
                    }
                    Err(e) => {
                        feedbacks.append(&mut self.deferred);
                        self.deferred = feedbacks;
                        self.error(format!("Не удалось получить треки волны: {e}"));
                        self.retry_at = Some(WaveRetry {
                            at: Instant::now() + Duration::from_secs(5),
                            replace,
                        });
                    }
                }
            }
            Msg::WaveFilters { source, res, gen, finish } => {
                if gen != self.batch_gen {
                    finish(Err("Текущая волна изменилась".into()));
                    return;
                }
                finish(res.map(|batch| {
                    self.start_wave(source, false);
                    self.on_batch(batch, true);
                }));
            }
            Msg::SeekReady{gen,revision,result}=>{
                if gen != self.gen || revision != self.seek_revision || !self.loaded { return; }
                let Some(job) = self.pending_seek.take() else { return };
                if job.cancel.cancelled() {
                    self.seek_track(job.target);
                    return;
                }
                if result.is_some_and(|(decoder,at)|self.apply_seek(decoder,at)) {
                    self.after_seek();
                } else {self.seek_failed();}
            }
            Msg::Audio { gen, res, cue } => {
                if gen == self.gen {
                    match res {
                        Ok(b) => {
                            self.song_cue = cue;
                            self.play_loaded(b);
                        }
                        Err(e) => self.on_load_error(e),
                    }
                }
            }
            Msg::TrailerReady { gen, audio, cue } => {
                if gen != self.gen || self.pending_seek.take().is_none() || !self.trailer_slot() {
                    return;
                }
                self.song_cue = cue;
                self.start_audio(audio);
            }
            Msg::Prefetch { id, revision, res } => {
                if revision != self.prefetch_revision || self.prefetching.as_deref() != Some(id.as_str()) { return; }
                self.prefetching = None;
                let waiting = !self.loaded && self.current.as_ref().map(|t| t.id == id).unwrap_or(false);
                if res.is_ok() {
                    self.prefetch_failure = None;
                }
                match res {
                    Ok(b) if waiting => self.play_loaded(b),
                    Ok((buf, _)) if buf.replacement && !(self.anticensor && crate::api::allow_explicit()) => {}
                    Ok(b) if self.prefetch_target().is_some_and(|t| t.id == id) => self.prefetch = Some((id, b)),
                    Ok(_) => {}
                    Err(e) => {
                        log(format!("prefetch {id}: {e}"));
                        if waiting {
                            self.download_current(None);
                        } else if self.prefetch_target().is_some_and(|t| t.id == id) {
                            let attempts = self.prefetch_failure.as_ref().filter(|(key, _, _)| key == &id)
                                .map_or(1, |(_, _, n)| n.saturating_add(1));
                            self.prefetch_failure = Some((id, Instant::now() + Duration::from_secs(2 << attempts.min(4)), attempts));
                        }
                    }
                }
            }
            Msg::DislikeFailed(session, e) => {
                if session == self.account_generation {
                    self.error(format!("Дизлайк не сохранился: {e}"));
                }
            }
        }
    }

    fn play_list(&mut self, source: Source, tracks: TrackSequence, start: usize, selected: bool, after: After) -> bool {
        if tracks.is_empty() { return false; }
        let allow = crate::api::allow_explicit();
        if !allow && tracks.iter().all(|t| t.explicit) {
            self.error("Здесь только треки 18+. Их можно включить в меню профиля");
            return false;
        }
        if !selected && tracks.iter().all(|t| self.rules.blocked_artist(t) || (!allow && t.explicit)) {
            self.error("Все треки в этом списке скрыты фильтрами");
            return false;
        }
        self.end_current(Some("skip"), true, "other_track");
        self.clear_queue();
        let start = start.min(tracks.len() - 1);
        self.errors_in_row = 0;
        let wrap = !self.rules.stop_at_end || self.shuffle || self.repeat == Repeat::All;
        self.tail_indices.extend(start..tracks.len());
        if wrap {self.tail_indices.extend(0..start);}
        if self.shuffle {shuffle(&mut self.tail_indices.make_contiguous()[1..]);}
        self.list = Some(ListPlay { cursor: 0, deferred: VecDeque::new(), all: tracks, after });
        self.fill_window(1,true);
        self.queue[0].user_requested = selected;
        self.set_source(source);
        self.advance(End::Skip);
        self.current.is_some()
    }

    fn cmd(&mut self, c: Cmd) {
        match c {
            Cmd::Login { token, account } => {
                let offline = self.api.is_none() && self.current.as_ref().is_some_and(|t|t.local.is_some());
                if offline { self.account_generation += 1; } else { self.reset_account(); }
                let api = Api::new(&token);
                self.api = Some(api.clone());
                self.uid = account.uid.clone();
                self.wave_history = crate::playback_rules::WaveHistory::load(&crate::config::dir(), &self.uid, crate::config::now_secs());
                {
                    let mut s = self.sh();
                    s.status = Status::Ready;
                    s.uid = account.uid.clone();
                    s.login = account.login;
                    s.has_plus = account.has_plus;
                    s.error = None;
                }
                if !offline {
                    self.feedback("radioStarted", None, None);
                    self.fetch_batch();
                }
                self.load_likes(api);
            }
            Cmd::Logout => {
                self.reset_account();
                self.api = None;
                self.uid.clear();
                let mut s = self.sh();
                s.status = Status::LoggedOut;
                s.login.clear();
                s.uid.clear();
                s.has_plus = false;
                s.error = None;
            }
            Cmd::Resume => self.resume(),
            Cmd::PlayPause if self.paused => self.resume(),
            Cmd::Pause if self.paused => {}
            Cmd::PlayPause | Cmd::Pause => {
                self.paused = true;
                if let Some(l) = &mut self.listen {
                    l.stop();
                    l.pause = true;
                }
                if let Some(sink) = self.sink() { sink.pause(); }
                if let Some(overlap) = &self.overlap { overlap.sink.pause(); }
            }
            Cmd::Next => {
                self.errors_in_row = 0;
                if self.current.is_some() {
                    self.advance(End::Skip);
                }
            }
            Cmd::Prev => self.prev(),
            Cmd::SeekTrack { id, seconds } => {
                if self.current.as_ref().is_some_and(|t| t.id == id) && seconds >= 0.0
                    && (self.media_seconds <= 0.0 || seconds <= self.media_seconds) {
                    self.cmd(Cmd::Seek(seconds));
                }
            }
            Cmd::Seek(sec) | Cmd::SeekBy(sec) => {
                if !self.loaded || !sec.is_finite() { return; }
                let sec = if matches!(c, Cmd::SeekBy(_)) { self.seek_position() + sec } else { sec };
                if let Some(l) = &mut self.listen {
                    l.seek = true;
                }
                self.seek_track(sec);
            }
            Cmd::Speed(speed) => {
                if !SPEEDS.contains(&speed) || speed == self.speed { return; }
                let pos = self.seek_position();
                self.mix_probe = None;
                self.horizon = None;
                self.speed = speed;
                if self.loaded && self.cued.is_none() { self.seek_track(pos); }
            }
            Cmd::Volume(v) => {
                if !v.is_finite() { return; }
                self.volume = v.clamp(0.0, 1.0);
                let gain = self.volume * self.volume;
                if let Some(overlap) = &self.overlap { overlap.sink.set_volume(gain); }
                if let Some(sink) = self.sink() {
                    let outgoing = self.overlap.as_ref().filter(|o| o.rendered);
                    let level = match outgoing {
                        Some(o) if o.sink.get_pos() >= Duration::from_millis(10) => 0.0,
                        Some(_) => sink.volume().min(gain),
                        None => gain,
                    };
                    sink.set_volume(level);
                }
            }
            Cmd::LikeTrack(t) => if t.local.is_none() { self.toggle_like(t) },
            Cmd::Dislike(t) => {
                if t.local.is_some() { return; }
                if let Some(api) = self.api.clone() {
                    let id = t.full_id();
                    let uid = self.uid.clone();
                    let tx = self.tx.clone();
                    let session = self.account_generation;
                    crate::net::library(move || {
                        if let Err(e) = api.dislike(&uid, &id) {
                            let _ = tx.send(Msg::DislikeFailed(session, e));
                        }
                    });
                }
                if self.current.as_ref().is_some_and(|current| current.id == t.id && current.local.is_none()) {
                    self.advance(End::Dislike);
                }
            }
            Cmd::Wave(src) => self.start_wave(src, true),
            Cmd::TrackWave(mut track) => {
                if !crate::api::allow_explicit() && track.explicit {
                    self.error("Треки 18+ можно включить в меню профиля");
                    return;
                }
                self.start_wave(Source::Seed {
                    station: format!("track:{}", track.id),
                    header: "Моя волна по треку".into(),
                    title: track.title.clone(),
                }, false);
                if let Some(previous) = self.current.take() {
                    self.history.push(previous);
                    self.trim_history();
                }
                self.stop_audio();
                track.user_requested = true;
                track.wave_batch = None;
                track.queue_index = None;
                self.current = Some(track);
                self.start_current();
                self.fetch_batch();
                self.resume();
            }
            Cmd::SetWaveFilters { source, finish } => self.request_wave_filters(source, finish),
            Cmd::WaveRoomTitle { id, title } => {
                if let Source::SharedWave { id: current, title: name, .. } = &mut self.source {
                    if current == &id {
                        *name = title;
                        self.sh().source = self.source.clone();
                    }
                }
            }
            Cmd::WaveRoomLeft(id) => {
                if matches!(&self.source, Source::SharedWave { id: current, .. } if current == &id) {
                    self.reset();
                    self.paused = true;
                }
            }
            Cmd::PlayList { source, tracks, start, selected, after } => {
                let Some(first) = tracks.get(start) else { return };
                if selected && !crate::api::allow_explicit() && first.explicit {
                    self.error("Треки 18+ можно включить в меню профиля");
                    return;
                }
                if self.play_list(source, tracks.into(), start, selected, after) {
                    self.resume();
                }
            }
            Cmd::PlayDownloads { tracks, start } => {
                let source = Source::List { kind: ListKind::Tracks, id: "local".into(), title: "Скачанное".into() };
                self.play_list(source, tracks.for_playback(), start, true, After::Loop);
            }
            Cmd::JumpUpcoming { row, tracks, source } => {
                if self.source != source { return; }
                let Some(track) = tracks.get(row) else { return };
                let index = if self.queue.get(row) == Some(track) {
                    row
                } else {
                    let mut matches = self.queue.iter().enumerate().filter(|(_, t)| *t == track);
                    let Some((index, _)) = matches.next() else { return };
                    if matches.next().is_some() || tracks.iter().filter(|t| *t == track).count() != 1 { return; }
                    index
                };
                self.cmd(Cmd::Jump(index));
            }
            Cmd::Jump(i) => {
                if i >= self.queue.len() && !self.blocked_list() && i < self.queue.len() + self.tail_indices.len() + self.appended.len() {
                    self.fill_window(i + 1, false);
                }
                if i >= self.queue.len() {
                    return;
                }
                let skipped: Vec<Track> = self.queue.drain(..i).collect();
                if let Some(track) = self.queue.front_mut() { track.user_requested = true; }
                self.end_current(Some("skip"), true, "other_track");
                if let Some(cur) = self.current.take() {
                    self.history.push(cur);
                }
                self.history.extend(skipped);
                self.trim_history();
                if self.overlap.is_some() {
                    self.cancel_overlap(OverlapExit::KeepNext);
                }
                self.stop_audio();
                self.play_from_queue();
                self.refresh_wave();
                self.flush_feedback();
            }
            Cmd::CycleRepeat => self.cmd(Cmd::Repeat(match self.repeat {
                Repeat::Off => Repeat::All,
                Repeat::All => Repeat::One,
                Repeat::One => Repeat::Off,
            })),
            Cmd::Repeat(r) => {
                let was_one = self.repeat == Repeat::One;
                self.repeat = r;
                if was_one != (r == Repeat::One) {
                    self.mix_probe = None;
                    self.horizon = None;
                    self.cancel_overlap(OverlapExit::Resume);
                }
            }
            Cmd::StreamQualityChanged => self.stream_quality_changed(),
            Cmd::Crossfade(seconds) => {
                let seconds = seconds.min(24);
                if seconds != 0 && seconds == self.crossfade_seconds {
                    return;
                }
                self.crossfade_seconds = seconds;
                self.mix_probe = None;
                if seconds == 0 {
                    self.horizon = None;
                    if !self.joining() { self.cancel_overlap(OverlapExit::Resume); }
                }
            }
            Cmd::AdvancedAutomix => {
                self.horizon=None;
                self.mix_probe = None;
                self.cancel_overlap(OverlapExit::Resume);
            }
            Cmd::Enqueue { mut track, next } => {
                if !crate::api::allow_explicit() && track.explicit {
                    self.error("Треки 18+ можно включить в меню профиля");
                    return;
                }
                track.user_requested = true;
                track.wave_batch = None;
                track.queue_index = None;
                if next {
                    self.queue.push_front(track);
                    self.prefetch = None;
                    if self.loaded {
                        self.prefetch_next();
                    }
                } else if self.tail_indices.is_empty() && self.appended.is_empty() {
                    self.queue.push_back(track);
                } else {
                    self.appended.push_back(track);
                }
            }
            Cmd::Rules(rules) => {
                let skip = self.current.as_ref().is_some_and(|t| rules.blocked_artist(t) && !self.rules.blocked_artist(t));
                self.rules = rules;
                self.filter_queue();
                if self.empty_batches >= 4 && self.list.is_none() {
                    self.empty_batches = 0;
                    self.retry_at = None;
                    self.fetch_batch();
                }
                if skip { self.advance(End::Skip); }
            }
            Cmd::Anticensor(enabled) => {
                if self.anticensor != enabled {
                    self.anticensor = enabled;
                    self.reset_replacements(false);
                }
            }
            Cmd::CatalogUpdated => {
                if self.loaded && self.overlap.is_none() {
                    self.clear_preparation();
                }
            }
            Cmd::AllowExplicit(allow) => self.set_allow_explicit(allow),
            Cmd::ToggleShuffle => self.cmd(Cmd::Shuffle(!self.shuffle)),
            Cmd::Shuffle(on) => {
                if self.shuffle == on {
                    return;
                }
                self.shuffle = on;
                if self.list.is_some() {
                    self.filter_queue();
                    if !crate::api::allow_explicit() {
                        self.queue.retain(|t| !t.explicit);
                    }
                    let mut manual = VecDeque::new();
                    let mut automatic=Vec::with_capacity(self.queue.len()+self.tail_indices.len());
                    for (i, track) in self.queue.drain(..).enumerate() {
                        match track.queue_index {
                            Some(index) if !track.user_requested && !track.revisiting=>automatic.push(index),
                            _=>manual.push_back((i,track)),
                        }
                    }
                    automatic.extend(self.tail_indices.drain(..));
                    if on {
                        shuffle(&mut automatic);
                    } else if let Some(list) = &self.list {
                        automatic.sort_unstable();
                        let offset = automatic.partition_point(|&i| i < list.cursor);
                        automatic.rotate_left(offset);
                    }
                    self.tail_indices=automatic.into();
                    for (at,track) in manual {
                        self.fill_window(at,false);
                        self.queue.push_back(track);
                    }
                    self.fill_window(128,false);
                }
            }
        }
    }

    fn load_likes(&mut self, api: Api) {
        let tx = self.tx.clone();
        let session = self.account_generation;
        let load = self.likes_request.begin();
        let uid = self.uid.clone();
        thread::spawn(move || {
            let result = api
                .liked_ids(&uid, &load)
                .map(|ids| ids.into_iter().collect());
            if !load.cancelled() {
                let _ = tx.send(Msg::Likes(session, result));
            }
        });
    }

    fn install_likes(&self, mut ids: HashSet<String>) {
        for id in self.removed_likes.iter().chain(self.pending_likes.keys()) {
            ids.remove(id);
        }
        let current = self.likes.lock().unwrap().clone();
        if ids.is_subset(&current) {
            return;
        }
        ids.extend(current.iter().cloned());
        *self.likes.lock().unwrap() = Arc::new(ids);
        self.sh().likes_revision += 1;
    }

    fn merge_likes(&self, ids: Vec<String>) {
        if ids.is_empty() { return; }
        let mut likes = self.likes.lock().unwrap();
        let mut incoming = ids
            .into_iter()
            .filter(|id| !self.pending_likes.contains_key(id) && !self.removed_likes.contains(id));
        let Some(first) = incoming.find(|id| !likes.contains(id)) else {
            return;
        };
        Arc::make_mut(&mut likes).extend(std::iter::once(first).chain(incoming));
        drop(likes);
        self.sh().likes_revision += 1;
    }

    fn set_liked(&self, id: &str, liked: bool) {
        let mut likes = self.likes.lock().unwrap();
        if likes.contains(id) == liked { return; }
        let ids = Arc::make_mut(&mut likes);
        if liked { ids.insert(id.to_owned()); } else { ids.remove(id); }
        drop(likes);
        self.sh().likes_revision += 1;
    }

    fn toggle_like(&mut self, t: Track) {
        let Some(api) = self.api.clone() else { return };
        let initial = self.likes.lock().unwrap().contains(&t.id);
        self.set_liked(&t.id, !initial);
        if self.pending_likes.contains_key(&t.id) { return; }
        let feedback = self.like_feedback(&t, !initial);
        self.pending_likes.insert(t.id.clone(), PendingLike { initial, feedback });
        self.save_like(api, t, !initial);
    }

    fn like_feedback(&self, target: &Track, liked: bool) -> Option<(String, serde_json::Value)> {
        if self.session.is_empty() {
            return None;
        }
        let track = self
            .current
            .iter()
            .chain(&self.queue)
            .chain(self.history.iter().rev())
            .find(|t| {
                t.id == target.id
                    && t.wave_batch.is_some()
                    && (target.wave_batch.is_none() || target.wave_batch == t.wave_batch)
            })?;
        let origin = track.wave_batch.as_deref()?;
        if origin.session.is_empty() {
            return None;
        }
        let kind = if liked { "like" } else { "unlike" };
        let body = crate::api::session_event(
            kind,
            Some(&track.full_id()),
            None,
            None,
            &origin.id,
            &Self::rotor_from(&origin.station),
        );
        Some((origin.session.clone(), body))
    }

    fn save_like(&self, api: Api, track: Track, liked: bool) {
        let uid = self.uid.clone();
        let tx = self.tx.clone();
        let session = self.account_generation;
        crate::net::library(move || {
            let result = api.like(&uid, &track.full_id(), !liked);
            let _ = tx.send(Msg::LikeSaved { session, track, liked, result });
        });
    }

    fn finish_like(&mut self, track: Track, liked: bool, result: Res<()>) {
        let desired = self.likes.lock().unwrap().contains(&track.id);
        let Some(change) = self.pending_likes.remove(&track.id) else { return };
        if result.is_ok() && liked != desired {
            if let Some(api) = self.api.clone() {
                self.pending_likes.insert(track.id.clone(), change);
                self.save_like(api, track, desired);
                return;
            }
        }
        let actual = if result.is_ok() { liked } else { !liked };
        if actual != desired { self.set_liked(&track.id, actual); }
        if let Err(e) = &result {
            if actual != desired {
                self.error(format!("Лайк не сохранился: {e}"));
            } else {
                log(format!("like: {e}"));
            }
        }
        if result.is_ok() || change.initial != actual {
            if actual {
                self.removed_likes.remove(&track.id);
            } else {
                self.removed_likes.insert(track.id.clone());
            }
        }
        if change.initial == actual { return; }
        if let (Some((session, body)), Some(api)) = (change.feedback, self.api.clone()) {
            let _ = self.bg.send(Box::new(move || {
                if let Err(e) = api.session_feedback(&session, &body) {
                    log(format!("feedback: {e}"));
                }
            }));
        }
        let mut state = self.sh();
        state.library_revision += 1;
        if result.is_ok() { state.like_notice = Some((Arc::new(track), actual)); }
    }

    // ---------- очередь ----------

    fn start_wave(&mut self, src: Source, fetch: bool) {
        // Пропуск уходит ещё в старую волну: clear_queue отправит его туда.
        self.end_current(Some("skip"), true, "other_track");
        if fetch && self.trailer_slot() && !self.loaded {
            self.stop_audio();
            self.gen += 1;
            self.current = None;
            self.sh().track = None;
        }
        if fetch && !src.private_wave() && !self.source.private_wave() {
            self.cancel_overlap(OverlapExit::Resume);
        }
        self.clear_queue();
        self.list = None;
        self.set_source(src);
        self.feedback("radioStarted", None, None);
        if fetch {
            let delay = Duration::from_millis(55);
            let now = Instant::now();
            let rapid = self.last_wave_choice.replace(now).is_some_and(|last| now.duration_since(last) < delay);
            if rapid && self.api.is_some() {
                self.retry_at = Some(WaveRetry { at: now + delay, replace: true });
            } else {
                self.fetch_batch_with(true);
            }
        }
    }

    fn fetch_batch(&mut self) {
        self.fetch_batch_with(false);
    }

    fn request_wave_filters(&mut self, source: Source, finish: WaveFilterResult) {
        let (Some(api), Some(station)) = (self.api.clone(), source.station().map(str::to_owned)) else {
            finish(Err("Нет подключения к Яндекс Музыке".into()));
            return;
        };
        let seeds = source.explicit_seeds().map(<[String]>::to_vec);
        let queue = if self.source.private_wave() { Vec::new() } else { self.rotor_queue() };
        let gen = self.batch_gen;
        let tx = self.tx.clone();
        let load = self.filter_request.begin();
        crate::net::playback(move || {
            let query = WaveQuery {
                station: &station,
                selected_seeds: seeds,
                session: WaveSession::New,
                queue: &queue,
                feedbacks: &[],
                incognito: false,
            };
            let res = api.wave_session(query, &load);
            let _ = tx.send(Msg::WaveFilters { source, res, gen, finish });
        });
    }

    fn fetch_batch_with(&mut self, replace: bool) {
        if self.fetching || self.list.is_some() || self.empty_batches >= 4 || self.retry_at.is_some() {
            return;
        }
        let Some(station) = self.source.station().map(String::from) else { return };
        let Some(api) = self.api.clone() else { return };
        self.fetching = true;
        self.retry_at = None;
        self.refresh_pending = false;
        if self.played_station != station {
            self.played_station = station.clone();
            if matches!(self.source, Source::Wave) {
                self.restore_wave();
            }
        }
        let (session, queue) = if self.session.is_empty() {
            (WaveSession::New, if replace { Vec::new() } else { self.rotor_queue() })
        } else if self.clone_pending {
            (WaveSession::Clone(self.session.clone()), self.restore_last.clone().into_iter().collect())
        } else {
            (WaveSession::Next(self.session.clone()), self.rotor_queue())
        };
        let feedbacks = std::mem::take(&mut self.deferred);
        let load = if feedbacks.is_empty() { self.batch_request.begin() } else { Arc::default() };
        let tx = self.tx.clone();
        let gen = self.batch_gen;
        let seeds = self.source.explicit_seeds().map(<[String]>::to_vec);
        let saved_seeds = self.personal_seeds.clone();
        let incognito = self.source.private_wave();
        let continuation = matches!(session, WaveSession::Next(_));
        let fetch = move || {
            if load.cancelled() { return; }
            let (session, selected_seeds) = if seeds.is_none() && station == WAVE {
                choose_personal_session(session, saved_seeds, || api.wave_settings(&load))
            } else {
                (session, seeds)
            };
            let query = WaveQuery {
                station: &station,
                selected_seeds,
                session,
                queue: &queue,
                feedbacks: &feedbacks,
                incognito,
            };
            let res = api.wave_session(query, &load);
            let _ = tx.send(Msg::Batch { res, feedbacks, replace, gen });
        };
        if continuation {
            let _ = self.bg.send(Box::new(fetch));
        } else {
            crate::net::playback(fetch);
        }
    }

    fn on_batch(&mut self, b: Batch, replace: bool) {
        self.batch_id = b.batch_id;
        self.clone_pending = false;
        self.restore_last = None;
        if self.source.personal_wave() {
            if let Some(seeds) = b.seeds.filter(|seeds| personal_wave_seeds(seeds)) {
                self.personal_seeds = Some(seeds);
            }
        }
        if !b.session.is_empty() {
            // Сессия могла подхватиться с прошлого запуска — radioStarted нужен и ей.
            let changed = b.session != self.session;
            self.session = b.session;
            if std::mem::take(&mut self.radio_started_pending) {
                self.feedback("radioStarted", None, None);
            }
            if changed {
                self.save_wave();
            }
        }
        self.merge_likes(b.liked);
        if replace {
            self.queue
                .retain(|t| t.user_requested && t.wave_batch.is_none());
            self.prefetch = None;
        }
        let cursor = b
            .unavailable_tail
            .or_else(|| b.tracks.last().map(Track::full_id));
        let before = self.queue.len();
        if !b.tracks.is_empty() {
            let now = crate::config::now_secs();
            let daily = self.rules.unique_wave && !self.source.private_wave();
            let allow_explicit = crate::api::allow_explicit();
            let mut queued = HashSet::with_capacity(before + b.tracks.len() + 1);
            queued.extend(
                self.queue
                    .iter()
                    .chain(&self.current)
                    .map(|t| t.id.as_str()),
            );
            let accepted = b
                .tracks
                .iter()
                .map(|t| {
                    (allow_explicit || !t.explicit)
                        && self.rules.allows(t, true)
                        && !(daily && self.wave_history.contains(&t.id, now))
                        && queued.insert(t.id.as_str())
                })
                .collect::<Vec<_>>();
            self.queue.extend(
                b.tracks
                    .into_iter()
                    .zip(accepted)
                    .filter_map(|(t, keep)| keep.then_some(t)),
            );
        }
        if self.queue.len() == before {
            self.filtered_cursor = cursor;
            self.empty_batches += 1;
            if self.empty_batches < 4 {
                self.retry_at = Some(WaveRetry {
                    at: Instant::now() + Duration::from_millis(450),
                    replace: false,
                });
            } else {
                self.error("Волна пока не нашла треков с этими фильтрами");
            }
        } else {
            self.empty_batches = 0;
            self.filtered_cursor = None;
            if replace && before > 0 {
                self.queue.make_contiguous()[..=before].rotate_right(1);
            }
        }
        if replace {
            self.advance(End::Restart);
        } else if self.current.is_none() {
            self.play_from_queue();
        } else if self.loaded {
            self.prefetch_next();
        }
    }

    fn trim_history(&mut self) {
        if self.history.len() > 50 {
            let n = self.history.len() - 50;
            self.history.drain(..n);
        }
    }

    /// Смена трека. Фидбек «дослушал» и «пропуск» ждёт следующего запроса треков и уходит
    /// вместе с ним, как у оригинала.
    fn advance(&mut self, end: End) {
        let (kind, reason) = match end {
            End::Finished => ("trackFinished", "finish"),
            End::Skip => ("skip", "skip"),
            End::Dislike => ("dislike", "dislike"),
            End::Restart => ("skip", "other_track"),
        };
        self.end_current(Some(kind), true, reason);
        if let Some(cur) = self.current.take() {
            self.history.push(cur);
            self.trim_history();
        }
        if matches!(end, End::Dislike) || (matches!(end, End::Skip) && self.overlap.as_ref().is_some_and(|o| o.rendered)) {
            self.cancel_overlap(OverlapExit::KeepNext);
        }
        let overlap = if matches!(end, End::Finished | End::Skip) { self.overlap.take() } else { None };
        self.stop_audio();
        self.overlap = overlap;
        self.play_from_queue();
        if matches!(end, End::Skip | End::Dislike) {
            self.refresh_wave();
        }
    }

    /// Пропуск в волне, как у оригинала: заиграл следующий трек, остальные несыгранные треки
    /// волны убираются и сразу просятся новые, а пропуск уходит в том же запросе. Так волна
    /// подстраивается сразу, а не через пакет. Треки, добавленные вручную, остаются.
    fn refresh_wave(&mut self) {
        if self.list.is_some() || self.source.station().is_none() || self.session.is_empty() {
            return;
        }
        if self.fetching && !self.deferred.is_empty() {
            self.refresh_pending = true;
        }
        self.queue
            .retain(|t| t.wave_batch.is_none() || t.revisiting);
        if let Some((id, _)) = &self.prefetch {
            if !self.queue.iter().any(|t| t.id == *id) {
                self.prefetch = None;
            }
        }
        self.fetch_batch();
    }

    /// Список закончился: по кругу (исполнитель) или волна по нему (плейлист, альбом).
    fn restart_list(&mut self) {
        let Some(list) = &self.list else { return };
        self.tail_indices.extend(list.cursor..list.all.len());
        self.tail_indices.extend(0..list.cursor);
        if self.shuffle {
            shuffle(self.tail_indices.make_contiguous());
            let last = list.cursor.checked_sub(1).map(|i| list.all[i].id.clone());
            self.fill_window(128, false);
            if let Some(id) = last.filter(|id| self.queue.front().is_some_and(|t| t.id == *id)) {
                if let Some(other) = self.queue.iter().position(|t| t.id != id) {
                    self.queue.swap(0, other);
                }
            }
        }
    }

    fn list_finished(&mut self) {
        if self.repeat == Repeat::All && !self.trailer_list() {
            self.restart_list();
            return;
        }
        if self.rules.stop_at_end { return; }
        let Some(l) = self.list.take() else { return };
        match l.after {
            After::Loop => {
                self.list = Some(l);
                self.restart_list();
            }
            After::Trailer => self.list = Some(l),
            After::Wave(src) => {
                self.flush_feedback();
                self.set_source(src);
                self.session.clear();
                self.feedback("radioStarted", None, None);
            }
        }
    }

    /// Как у оригинала при смене настроек волны: текущий трек доигрывает (если он не 18+, а их
    /// выключили), а несыгранные треки волны заменяет новая сессия уже с этим флагом.
    fn set_allow_explicit(&mut self, allow: bool) {
        crate::api::ALLOW_EXPLICIT.store(allow, std::sync::atomic::Ordering::Relaxed);
        let wave = self.list.is_none() && self.source.station().is_some();
        let skip_current = !allow && self.current.as_ref().is_some_and(|t| t.explicit);
        if wave {
            self.queue.retain(|t| t.wave_batch.is_none());
        }
        self.reset_replacements(skip_current);
        if !allow {
            if self.blocked_list() {
                if skip_current {
                    self.queue.push_front(self.current.as_ref().unwrap().clone());
                }
                self.defer_explicit();
            } else {
                self.queue.retain(|t| !t.explicit);
            }
        }
        self.prefetch = None;
        if skip_current {
            self.end_current(Some("skip"), true, "skip");
            if let Some(cur) = self.current.take() {
                self.history.push(cur);
                self.trim_history();
            }
            self.stop_audio();
        }
        if wave {
            self.flush_feedback();
            self.invalidate_wave();
            self.feedback("radioStarted", None, None);
        }
        if skip_current {
            self.play_from_queue();
        }
        if wave {
            self.fetch_batch();
        }
    }

    fn clear_preparation(&mut self) {
        self.mix_probe = None;
        self.prefetch_ticket.cancel();
        self.prefetch_revision = self.prefetch_revision.wrapping_add(1);
        self.prefetch = None;
        self.prefetching = None;
        self.horizon = None;
        self.prefetch_failure = None;
        self.horizon_retry = None;
    }

    fn stream_quality_changed(&mut self) {
        let remote = |track: &Track| track.local.is_none() && !track.catalog_only;
        if self.overlap.is_none()
            && self.loaded
            && self.prefetch_target().is_some_and(remote)
            && (self.repeat != Repeat::One || self.trailer_list())
        {
            self.clear_preparation();
        } else if self.queue.get(1).is_some_and(remote) {
            self.horizon = None;
            self.horizon_retry = None;
        }
    }

    fn reset_replacements(&mut self, skip_current: bool) {
        self.cancel_overlap(if skip_current { OverlapExit::Discard } else { OverlapExit::Resume });
        self.clear_preparation();
        if skip_current { return; }
        if !self.loaded && self.current.is_some() {
            self.gen += 1;
            self.download_current(None);
        } else if !(self.anticensor && crate::api::allow_explicit()) && self.current_buf.as_ref().is_some_and(|buf| buf.replacement) {
            self.restart_original(self.pos());
        }
    }

    fn blocked_list(&self) -> bool {
        !crate::api::allow_explicit()
            && self.list.as_ref().is_some_and(|list| !list.all.is_empty() && list.all.iter().all(|t| t.explicit))
    }

    fn defer_explicit(&mut self) {
        if let Some(list) = &mut self.list {
            self.queue.retain(|track| {
                if track.explicit { list.deferred.push_back(track.clone()); }
                !track.explicit
            });
        }
    }

    fn resume(&mut self) {
        if self.current.is_none() && self.empty_batches >= 4 {
            self.empty_batches = 0;
        }
        if self.paused
            && self.current.is_none()
            && self.queue.is_empty()
            && (self.rules.stop_at_end || self.trailer_list())
            && self.tail_indices.is_empty()
            && self.list.as_ref().is_some_and(|l| l.deferred.is_empty())
        {
            self.restart_list();
        }
        self.paused = false;
        if self.retry_current && self.current.is_some() {
            self.errors_in_row = 0;
            self.start_current();
            return;
        }
        if let Some(pos) = self.held_pos.filter(|_| self.loaded) {
            if self.pending_seek.is_some() { return; }
            if self.cued.is_none() {
                self.seek_track(pos);
                return;
            }
        }
        self.resume_ready();
    }

    fn resume_ready(&mut self) {
        if !self.start_cued() { return; }
        let loaded = self.loaded;
        if let Some(l) = self.listen.as_mut().filter(|_| loaded) {
            l.go();
        }
        if self.current.is_none() {
            if self.list.is_some() || !self.queue.is_empty() {
                self.play_from_queue();
                return;
            }
            if self.sh().status == Status::Ready { self.fetch_batch(); }
        }
        if let Some(sink) = self.sink() { sink.play(); }
        if let Some(overlap) = &self.overlap { overlap.sink.play(); }
        self.record_wave_play();
    }

    fn record_wave_play(&mut self) {
        if self.recorded_current || !self.loaded || self.paused || self.list.is_some() || self.source.private_wave() { return; }
        if let Some(track) = self.current.as_ref().filter(|t| !t.user_requested && t.local.is_none()) {
            self.recorded_current = true;
            if let Err(error) = self.wave_history.record(&track.id, crate::config::now_secs()) {
                self.error(format!("Не удалось сохранить историю Волны: {error}"));
            }
        }
    }

    fn fill_window(&mut self,limit:usize,first:bool) {
        let Some(list)=&self.list else{return;};
        let explicit=crate::api::allow_explicit();
        while self.queue.len()<limit {
            let Some(index) = self.tail_indices.pop_front() else {
                let Some(item) = self.appended.pop_front() else { break };
                if explicit || !item.explicit {
                    self.queue.push_back(item);
                }
                continue;
            };
            let t=&list.all[index];
            if !first && ((!explicit && t.explicit)||!self.rules.allows(t,false)){continue;}
            let mut item=t.clone();
            item.queue_index=Some(index);
            self.queue.push_back(item);
        }
    }

    fn filter_queue(&mut self) {
        let wave = self.list.is_none() && self.source.station().is_some();
        let daily = wave && self.rules.unique_wave && !self.source.private_wave();
        let now = crate::config::now_secs();
        self.queue.retain(|t| self.rules.allows(t, wave)
            && (t.user_requested || t.revisiting || !daily || !self.wave_history.contains(&t.id, now)));
        if self.prefetch.as_ref().is_some_and(|(id, _)| self.prefetch_target().is_none_or(|t| &t.id != id)) {
            self.prefetch = None;
        }
    }

    fn play_from_queue(&mut self) {
        self.filter_queue();
        let blocked_list = self.blocked_list();
        if blocked_list {
            self.defer_explicit();
        } else if crate::api::allow_explicit() {
            if let Some(list) = &mut self.list { self.queue.append(&mut list.deferred); }
        } else {
            self.queue.retain(|t| !t.explicit);
        }
        if !blocked_list {self.fill_window(128,false);}
        if self.queue.is_empty() && self.list.is_some() && !blocked_list {
            self.list_finished();
            self.fill_window(128,false);
        }
        if !crate::api::allow_explicit() {
            self.queue.retain(|t| !t.explicit);
        }
        self.filter_queue();
        match self.queue.pop_front() {
            Some(t) => {
                if t.user_requested
                    && t.wave_batch.is_none()
                    && self.rules.stop_at_end
                    && self.list.is_none()
                {
                    let after = After::Wave(self.source.clone());
                    self.queue.retain(|next| next.user_requested);
                    self.list = Some(ListPlay {
                        cursor: 0,
                        all: std::iter::once(t.clone()).chain(self.queue.iter().cloned()).collect(),
                        deferred: VecDeque::new(),
                        after,
                    });
                    self.flush_feedback();
                    self.invalidate_wave();
                    self.set_source(Source::List { kind: ListKind::Tracks, id: "queue".into(), title: "Очередь".into() });
                }
                if let (Some(list), Some(index)) = (&mut self.list, t.queue_index) {
                    if list.all.get(index).is_some_and(|item| item.id == t.id) {
                        list.cursor = index + 1;
                    }
                }
                self.current = Some(t);
                self.start_current();
            }
            None => {
                self.current = None;
                self.current_buf = None;
                if self.list.is_some() { self.paused = true; }
                self.gen += 1;
                let mut s = self.sh();
                s.track = None;
                s.loading = self.empty_batches < 4 && self.list.is_none() && self.source.station().is_some();
                drop(s);
                if self.empty_batches >= 4 { self.paused = true; }
            }
        }
        // Как у оригинала: новый пакет волны нужен, когда заиграл последний трек очереди.
        if self.queue.is_empty() {
            self.fetch_batch();
        }
    }

    fn prev(&mut self) {
        let start = self.trailer_end.map_or(0.0, |end| (end - TRAILER_PART).max(0.0));
        if self.loaded && self.pos() > start + 4.0 {
            self.seek_track(start);
            return;
        }
        if !crate::api::allow_explicit() {
            self.history.retain(|t| !t.explicit);
        }
        if let Some(p) = self.history.pop() {
            self.end_current(Some("skip"), false, "back_skip");
            if let Some(mut c) = self.current.take() {
                c.revisiting = true;
                self.queue.push_front(c);
            }
            self.stop_audio();
            self.current = Some(p);
            self.start_current();
        } else if self.loaded {
            self.seek_track(start);
        }
    }

    // ---------- загрузка ----------

    fn start_current(&mut self) {
        self.paused_output = None;
        self.cancel_seek();
        self.recoveries=0;
        self.health=Default::default();
        self.horizon_retry=None;
        self.retry_current = false;
        let following=self.horizon.take().filter(|h|h.revision==self.prefetch_revision &&
            self.current.as_ref().is_some_and(|t| t.id==h.next) &&
            self.queue.front().is_some_and(|t|t.id==h.after && self.can_prefetch(t)))
            .and_then(|h|h.loaded.map(|audio|(h.after,audio)));
        self.song_cue = 0.0; self.song_tempo = None;
        self.trailer_end = None;
        self.recorded_current = false;
        self.gen += 1;
        self.loaded = false;
        self.listen = None;
        self.current_buf = None;
        self.cued = None;
        self.held_pos = None;
        let Some(t) = self.current.clone() else {
            return;
        };
        // Как у оригинала, трек начат сразу, а не когда докачался: иначе пропуск до загрузки
        // не доходит до волны, и она отдаёт этот трек снова.
        self.begin_listen(&t, false);
        self.feedback("trackStarted", Some(&t), None);
        {
            let mut s = self.sh();
            s.audio = Default::default();
            s.track = Some(t.clone());
            s.position = 0.0;
            s.lyric_clock = None;
            s.duration = t.duration_ms as f32 / 1000.0;
            s.loading = true;
        }
        if let Some(overlap) = self.overlap.take() {
            if overlap.track_id == t.id {
                if let Some((_, sink)) = &mut self.audio {
                    let elapsed = overlap.elapsed();
                    if let Some(after) = overlap.after { after.release(); }
                    *sink = overlap.sink;
                    self.health = overlap.health;
                    let delta = overlap.control.correction();
                    self.song_cue = overlap.cue + overlap.tempo.map_or(delta, |tempo| tempo.media_time(delta));
                    self.song_tempo = overlap.tempo.and_then(|tempo| tempo.after(delta));
                    self.fade = overlap.control;
                    self.fade.reset();
                    self.media_seconds = overlap.media_seconds;
                    let replacement = overlap.buffer.replacement;
                    let audio = Arc::downgrade(&overlap.buffer);
                    self.current_buf = Some(overlap.buffer);
                    self.prefetch=following;
                    self.loaded = true;
                    self.errors_in_row = 0;
                    {
                        let mut state = self.sh();
                        state.audio = audio;
                        state.loading = false;
                        if (replacement || t.local.is_some()) && self.media_seconds > 0.0 { state.duration = self.media_seconds; }
                    }
                    if let Some(listen) = &mut self.listen {
                        listen.played = f64::from(elapsed);
                        if !self.paused { listen.go(); }
                    }
                    self.record_wave_play();
                    self.remember_wave(&t);
                    return;
                }
            }
        }
        if self.prefetch.as_ref().map(|(id, _)| *id == t.id).unwrap_or(false) {
            let (_, b) = self.prefetch.take().unwrap();
            self.prefetch=following;
            self.play_loaded(b);
            return;
        }
        if self.prefetching.as_deref() == Some(t.id.as_str()) {
            return;
        }
        self.download_current(None);
    }

    fn restart_original(&mut self, position: f32) {
        self.stop_audio();
        if let Some(listen) = &mut self.listen { listen.stop(); }
        self.current_buf = None;
        self.gen += 1;
        self.sh().loading = true;
        self.download_current(Some(position));
    }

    fn download_current(&mut self, resume: Option<f32>) {
        let Some(t) = self.current.clone() else { return };
        let api = self.api.clone();
        if api.is_none() && t.local.is_none() { return; }
        let gen = self.gen;
        let enabled = self.anticensor;
        let tx = self.tx.clone();
        let ticket = self.download_ticket.begin();
        crate::net::playback(move || {
            if ticket.cancelled() { return; }
            let mut cue = 0.0;
            let res = if let Some(pos) = resume {
                let result = match (&t.local, &api) {
                    (Some(_), _) => load_media(None, &t, false, Duration::ZERO, &ticket),
                    (_, Some(a)) => load_original(a, &t, &ticket),
                    _ => Err("Для этого трека нужен вход".into()),
                };
                result.and_then(|(buf, mut decoder)| {
                    if pos > 0.0 {
                        let end = decoder.total_duration().map_or(pos, |d| (d.as_secs_f32() - 0.05).max(0.0));
                        cue = pos.min(end);
                        if decoder.seek_from_start(Duration::from_secs_f32(cue)).is_err() {
                            cue = 0.0;
                            decoder = Decoder::streaming(buf.reader()).map_err(|e| e.to_string())?;
                            decoder.use_duration_hint(t.duration_ms);
                        }
                    }
                    Ok((buf, decoder))
                })
            } else {
                load_media(api.as_ref(), &t, enabled, Duration::from_secs(2), &ticket)
            };
            if ticket.cancelled() { return; }
            drop(ticket);
            let _ = tx.send(Msg::Audio { gen, res, cue });
        });
    }

    fn cancel_overlap(&mut self, exit: OverlapExit) {
        self.fade.reset();
        self.shared.lock().unwrap().mix_transition.clear();
        let resume = matches!(exit, OverlapExit::Resume)
            && self.overlap.as_ref().is_some_and(|o| o.outgoing.is_some());
        let position = resume.then(|| self.pos());
        let Some(overlap) = self.overlap.take() else { return };
        if matches!(exit, OverlapExit::Discard) { return; }
        drop(overlap.sink);
        if let Some(position) = position {
            if !self.restore_at(position) {
                self.audio = None;
                self.held_pos = Some(position);
                self.paused = true;
                self.error("Не удалось продолжить текущий трек");
            }
        }
        if let Some(sink) = self.sink() { sink.set_volume(self.volume * self.volume); }
        if self.queue.front().is_some_and(|t| t.id == overlap.track_id) {
            if let Some(decoder) = overlap.standby.or_else(|| Decoder::new(overlap.buffer.reader()).ok()) {
                self.prefetch = Some((overlap.track_id, (overlap.buffer, decoder)));
            }
        }
    }

    fn can_plan_pair(&self) -> bool {
        self.queue.front().zip(self.queue.get(1)).is_some_and(|(next, after)| {
            next.id != after.id && self.can_prefetch(next) && self.can_prefetch(after)
        })
    }

    fn plan_ahead(&mut self){
        let allowed = self.speed == 1.0 && crate::crossfade::models::ready() && self.crossfade_seconds > 0
            && self.repeat != Repeat::One
            && (self.shuffle || !matches!(self.source, Source::List { kind: ListKind::Album, .. }))
            && self.can_plan_pair();
        if self.horizon.as_ref().is_some_and(|h| !allowed || !h.compatible(self.prefetch_revision, &self.queue)) {
            self.horizon = None;
            self.mix_probe = None;
        }
        if !allowed { return; }
        if let Some(h)=&mut self.horizon{
            if h.loaded.is_none(){
                match h.audio.try_recv(){
                    Ok(Ok((buf,decoder))) if !buf.replacement || (self.anticensor && crate::api::allow_explicit())=>{
                        h.loaded=Some((buf,decoder));
                        self.horizon_retry=None;
                    }
                    Err(mpsc::TryRecvError::Empty)=>return,
                    _=>{
                        let n=self.horizon_retry.as_ref().filter(|v|v.0==h.after).map_or(1,|v|v.2.saturating_add(1));
                        self.horizon_retry=Some((h.after.clone(),Instant::now()+Duration::from_secs(4),n));
                        self.horizon=None;
                        return;
                    }
                }
            }
            h.publish();
            return;
        }
        let Some((id,(buffer,_)))=&self.prefetch else{return;};
        if !buffer.complete() || *id!=self.queue[0].id || self.mix_probe.is_some() || self.overlap.is_some(){return;}
        if self.horizon_retry.as_ref().is_some_and(|(id,at,n)|*id==self.queue[1].id && (*n>=2 || Instant::now()<*at)){return;}
        let track=self.queue[1].clone();
        let api = self.api.clone();
        if api.is_none() && track.local.is_none() { return; }
        let (send,audio)=mpsc::channel();
        let enabled=self.anticensor;
        let mut pending = Pending::default();
        let ticket = pending.begin();
        self.horizon=Some(Horizon{next:id.clone(),after:track.id.clone(),revision:self.prefetch_revision,audio,loaded:None,following:Default::default(),_request:pending});
        crate::net::background(move||{
            let result = load_media(api.as_ref(), &track, enabled, Duration::from_secs(4), &ticket).map(prime_next);
            drop(ticket);
            let _ = send.send(result);
        });
    }

    fn joining(&self) -> bool {
        self.overlap.as_ref().is_some_and(|o| o.after.is_some())
    }

    fn prepare_continuation(&mut self) {
        let Some((id, (buf, decoder))) = &self.prefetch else { return };
        if !self.health.draining() && (self.media_seconds <= 0.0 || self.media_seconds - self.pos() > self.speed * 0.65) { return; }
        let Some(next) = self.prefetch_target().filter(|t| t.id == *id && self.can_prefetch(t)) else { return };
        if !buf.complete() || !self.current_buf.as_ref().is_some_and(|b| b.complete()) || self.health.failed()
            || (buf.replacement && !(self.anticensor && crate::api::allow_explicit())) { return; }
        let Some((output, _)) = &self.audio else { return };
        let after = self.health.after();
        let Ok(sink) = output.connect_after(decoder, &after) else { return };
        let media_seconds = decoder.total_duration().map(|d| d.as_secs_f32()).unwrap_or(next.duration_ms as f32 / 1000.0);
        let Some((track_id, (buffer, decoder))) = self.prefetch.take() else { return };
        let mut health = output::Health::default();
        let control = crate::crossfade::Control::default();
        let source = output::Buffered::new(decoder, &mut health, self.speed);
        sink.set_volume(self.volume * self.volume);
        sink.append(Eq::new(source, self.eq.clone(), control.clone()));
        after.arm();
        self.overlap = Some(Overlap {
            after: Some(after), track_id, standby: None, health, sink, control, buffer, media_seconds,
            tempo: None, outgoing: None, cue: 0.0, rendered: false, duration: Duration::ZERO,
        });
    }

    fn begin_overlap(&mut self) {
        let (Some(current), Some(next), Some((id, (buf, decoder)))) = (&self.current, self.queue.front(), &self.prefetch) else { return };
        if next.id != *id || !self.can_prefetch(next) { return; }
        let duration = if self.media_seconds > 0.0 { self.media_seconds } else { current.duration_ms as f32 / 1000.0 };
        let next_duration = decoder.total_duration().map(|d| d.as_secs_f32()).unwrap_or(next.duration_ms as f32 / 1000.0);
        let pos = self.pos();
        let lead = if crate::crossfade::models::ready() {
            self.studio_timing.lead(duration, self.crossfade_seconds)
        } else {
            crate::crossfade::analysis::EDGE_SECONDS + 12.0
        };
        if duration <= 0.0 || next_duration <= 0.0 { return self.prepare_continuation(); }
        if duration - pos > lead || !buf.complete() { return; }
        if !self.shuffle && matches!(self.source, Source::List { kind: ListKind::Album, .. })
            && self.list.as_ref().is_some_and(|list| list.all.iter().zip(list.all.iter().skip(1)).any(|(a, b)| a.id == current.id && b.id == next.id)) {
            self.prepare_continuation();
            return;
        }
        let matching = self.mix_probe.as_ref().is_some_and(|p| p.gen == self.gen && p.next == *id && p.seconds == self.crossfade_seconds && p.advanced == crate::crossfade::models::ready());
        if !matching && self.mix_probe.as_ref().is_none_or(|p| p.pending.is_none()) {
            if let Some(current_buf) = self.current_buf.as_ref().filter(|b| b.complete()) {
                self.mix_probe = Some(MixProbe::start(self.gen, id.clone(), self.crossfade_seconds,
                    current_buf.clone(), buf.clone(), MixContext { duration, next_duration, position: pos,following:self.horizon.as_ref().map(|h|h.following.clone()) }));
            }
        }
        let probe = self.mix_probe.as_ref().filter(|p| p.gen == self.gen && p.next == *id && p.seconds == self.crossfade_seconds && p.advanced == crate::crossfade::models::ready());
        let mut plan = probe.and_then(|p| p.prepared.as_ref().map(|ready| ready.plan))
            .unwrap_or_else(|| crate::crossfade::Plan::basic(self.crossfade_seconds, duration, next_duration));
        let rendered = probe.and_then(|p| p.prepared.as_ref()).is_some_and(|p| p.style.is_some());
        if rendered && pos>=plan.start && plan.fade_ms(pos).is_none() {
            self.mix_probe = None;
            return;
        }
        if !rendered && probe.is_some_and(|p| p.prepared.is_some()) { plan.catch_up(pos); }
        if pos < plan.start {
            self.next_tick = Duration::from_secs_f32((plan.start - pos).clamp(0.004, 0.2));
            return;
        }
        if probe.is_some_and(|p| p.prepared.is_none() && p.pending.is_some() && p.started.elapsed() < Duration::from_secs(2)) && plan.end - pos > 0.45 {
            self.next_tick = Duration::from_millis(15);
            return;
        }
        let Some(ms) = plan.fade_ms(pos) else { return self.prepare_continuation() };
        let Some((output, _)) = &self.audio else { return };
        let start = self.health.after();
        let Ok(sink) = output.connect_after(decoder, &start) else { return };
        let Some((track_id, (buffer, decoder))) = self.prefetch.take() else { return };
        let prepared = self.mix_probe.take().filter(|p| p.gen == self.gen && p.next == track_id && p.seconds == self.crossfade_seconds && p.advanced == crate::crossfade::models::ready()).and_then(|probe| probe.prepared);
        let style = prepared.as_ref().and_then(|p| p.style);
        let (mut decoder, standby) = match prepared.and_then(|mix| mix.intro) {
            Some(mixed) => (mixed, Some(decoder)),
            None => (decoder, None),
        };
        let mut outgoing = None;
        let control = crate::crossfade::Control::default();
        if rendered {
            let skip = plan.elapsed(pos);
            outgoing = plan.outgoing_tempo.map(|tempo| (plan.start,tempo,skip));
            let alignment = crate::crossfade::Alignment {
                previous: self.fade.clone(), next: control.clone(), cue: self.song_cue,
                tempo: self.song_tempo, start: plan.start, outgoing: plan.outgoing_tempo,
            };
            if !decoder.skip_intro(skip, alignment) {
                self.prefetch = standby.or_else(|| Decoder::new(buffer.reader()).ok()).map(|d| (track_id, (buffer,d)));
                return;
            }
            plan.cue += plan.tempo.map_or(skip, |tempo| tempo.media_time(skip));
            plan.tempo = plan.tempo.and_then(|tempo| tempo.after(skip));
        }
        let lead_ms = ((plan.lead_in * 1000.0).round() as i32).min(ms - 100).max(0) as u16;
        let fade_ms = ms - i32::from(lead_ms);
        if rendered {
            control.start(10,0,crate::crossfade::Mix { dense:true,..Default::default() });
        } else {
            control.start(fade_ms, lead_ms, plan.mix);
        }
        let mut health = output::Health::default();
        let source = output::Buffered::new(decoder, &mut health, 1.0);
        let mut source = Eq::new(source, self.eq.clone(), control.clone());
        sink.set_volume(self.volume * self.volume);
        if rendered {
            source.handoff(self.fade.clone());
        } else { self.fade.start(-fade_ms, lead_ms, plan.mix); }
        if let Some(style) = style { self.shared.lock().unwrap().mix_transition = style.title().into(); }
        sink.append(source);
        start.release();
        self.overlap = Some(Overlap { after: None, track_id, standby, health, sink, control, tempo: plan.tempo, outgoing, cue: plan.cue, buffer, media_seconds: next_duration, rendered, duration: Duration::from_millis(ms as u64) });
    }

    fn can_prefetch(&self, next: &Track) -> bool {
        !self.paused && (crate::api::allow_explicit() || !next.explicit)
            && self.rules.allows(next, self.list.is_none())
            && !self.prefetch_failure.as_ref().is_some_and(|(id, at, n)| {
                *id == next.id && (*n >= 3 || Instant::now() < *at)
            })
    }

    fn prefetch_target(&self) -> Option<&Track> {
        if self.trailer_list() {
            return self.queue.front();
        }
        if self.repeat == Repeat::One && self.loaded {
            return self.current.as_ref();
        }
        if let Some(next) = self.queue.front() {
            return Some(next);
        }
        let list = self.list.as_ref()?;
        if self.shuffle || !self.tail_indices.is_empty() || !self.appended.is_empty() || !list.deferred.is_empty()
            || (self.repeat != Repeat::All && (self.rules.stop_at_end || !matches!(list.after, After::Loop))) {
            return None;
        }
        list.all.get(list.cursor).or_else(|| list.all.get(0))
    }

    fn prefetch_next(&mut self) {
        let repeating = self.repeat == Repeat::One && !self.trailer_list();
        if self.overlap.is_some() || self.paused || (repeating && !self.loaded) {
            return;
        }
        // Следующий трек качаем под конец текущего: не держать в памяти два файла всё время.
        let near_end = {
            let s = self.shared.lock().unwrap();
            let lead = if repeating {
                self.speed * 5.0
            } else if self.crossfade_seconds == 0 {
                45.0
            } else if crate::crossfade::models::ready() {
                (self.studio_timing.lead(s.duration, self.crossfade_seconds) + 15.0).max(s.duration * 0.45)
            } else {
                60.0
            };
            let duration = if self.media_seconds > 0.0 {
                self.media_seconds
            } else {
                s.duration
            };
            self.trailer_end.is_some()
                || (duration > 0.0 && duration - s.position <= lead)
                || self.health.draining()
        };
        if !near_end {
            return;
        }
        let Some(next) = self.prefetch_target().filter(|t| self.can_prefetch(t)).cloned() else { return };
        let have = self.prefetch.as_ref().map(|(id, _)| *id == next.id).unwrap_or(false);
        if have || self.prefetching.is_some() {
            return;
        }
        let replay = self
            .current
            .as_ref()
            .filter(|t| t.id == next.id)
            .and(self.current_buf.as_ref())
            .filter(|buf| buf.complete())
            .cloned();
        if repeating && replay.is_none() {
            return;
        }
        let api = self.api.clone();
        if api.is_none() && next.local.is_none() && replay.is_none() { return; }
        self.prefetching = Some(next.id.clone());
        let enabled = self.anticensor;
        let revision = self.prefetch_revision;
        let tx = self.tx.clone();
        let ticket = self.prefetch_ticket.begin();
        let local = replay.is_some() || next.local.is_some();
        let prepare = move || {
            if ticket.cancelled() { return; }
            let res = match replay {
                Some(buffer) => Decoder::new(buffer.reader()).map(|decoder| (buffer, decoder)).map_err(|e| e.to_string()),
                None => load_media(api.as_ref(), &next, enabled, Duration::from_secs(4), &ticket),
            }.map(prime_next);
            if ticket.cancelled() { return; }
            drop(ticket);
            let _ = tx.send(Msg::Prefetch { id: next.id, revision, res });
        };
        if local { crate::net::playback(prepare); } else { crate::net::background(prepare); }
    }

    fn trailer_list(&self) -> bool {
        self.list
            .as_ref()
            .is_some_and(|l| matches!(l.after, After::Trailer))
    }

    fn trailer_slot(&self) -> bool {
        let (Some(t), Some(list)) = (&self.current, &self.list) else {
            return false;
        };
        matches!(list.after, After::Trailer)
            && t.queue_index
                .and_then(|i| list.all.get(i))
                .is_some_and(|row| row.id == t.id)
    }

    fn trailer_length(duration: f32, at: f32) -> f32 {
        if duration > at {
            TRAILER_PART.min(duration - at)
        } else {
            TRAILER_PART
        }
    }

    fn trailer_limit(&self, at: f32) -> Option<f32> {
        let left = self.trailer_end? - at;
        Some(if left > 0.001 && left <= TRAILER_PART {
            left
        } else {
            Self::trailer_length(self.media_seconds, at)
        })
    }

    fn finish_trailer_part(&mut self, end: f32) {
        if !self.trailer_list() {
            self.advance(End::Finished);
            return;
        }
        self.filter_queue();
        self.fill_window(128, false);
        if self.queue.is_empty() {
            self.cmd(Cmd::Pause);
            self.seek_track(if self.media_seconds > end + 0.01 {
                end
            } else {
                0.0
            });
        } else {
            self.advance(End::Skip);
        }
    }

    fn start_cued(&mut self) -> bool {
        let Some(src) = self.cued.take() else { return true };
        if !self.ensure_audio() {
            self.cued = Some(src);
            self.error("Не найдено аудиоустройство");
            self.paused = true;
            return false;
        }
        self.fade = Default::default();
        let layout = src.layout();
        let limit = self.trailer_limit(self.song_cue);
        self.trailer_end = limit.map(|seconds| self.song_cue + seconds);
        let src = Eq::new(
            output::Buffered::bounded(src, &mut self.health, self.speed, limit),
            self.eq.clone(),
            self.fade.clone(),
        );
        let (output, current) = self.audio.as_mut().unwrap();
        let start = self.health.after();
        let Ok(sink) = output.connect_source(&src, layout, Some(&start)) else {
            self.paused = true;
            self.loaded = false;
            self.retry_current = true;
            self.sh().loading = false;
            self.error("Не удалось запустить воспроизведение");
            return false;
        };
        sink.set_volume(self.volume * self.volume);
        if self.paused { sink.pause(); }
        *current = sink;
        current.append(src);
        start.release();
        self.held_pos = None;
        true
    }

    fn play_loaded(&mut self, audio: Audio) {
        if self.trailer_slot() && self.song_cue == 0.0 {
            let duration = audio
                .1
                .total_duration()
                .map(|d| d.as_secs_f32())
                .unwrap_or_default();
            let from = (duration * 0.33).min((duration - TRAILER_PART - 1.0).max(0.0));
            if from > 0.0 {
                let (reader, cancel) = audio.0.interruptible();
                let (gen, tx) = (self.gen, self.tx.clone());
                self.pending_seek = Some(PendingSeek {
                    target: from,
                    cancel,
                });
                crate::net::playback(move || {
                    let (audio, cue) = match Self::prepare_seek(reader, from) {
                        Some((decoder, cue)) => ((audio.0, decoder), cue),
                        None => (audio, 0.0),
                    };
                    let _ = tx.send(Msg::TrailerReady { gen, audio, cue });
                });
                return;
            }
        }
        self.start_audio(audio);
    }

    fn start_audio(&mut self, (buf, src): Audio) {
        if buf.replacement && !(self.anticensor && crate::api::allow_explicit()) {
            self.restart_original(0.0);
            return;
        }
        self.media_seconds = src.total_duration().map(|d| d.as_secs_f32()).unwrap_or_default();
        let Some(t) = self.current.clone() else { return };
        self.cued = Some(src);
        let replacement = buf.replacement;
        let audio = Arc::downgrade(&buf);
        self.current_buf = Some(buf);
        self.loaded = true;
        self.held_pos = Some(self.song_cue);
        self.trailer_end = self.trailer_slot()
            .then(|| self.song_cue + Self::trailer_length(self.media_seconds, self.song_cue));
        self.errors_in_row = 0;
        {
            let mut state = self.sh();
            state.audio = audio;
            state.loading = false;
            state.duration = if (replacement || t.local.is_some()) && self.media_seconds > 0.0 { self.media_seconds } else { t.duration_ms as f32 / 1000.0 };
        }
        if (!self.paused || self.audio.is_some() || self.trailer_slot()) && !self.start_cued() {
            return;
        }
        if !self.paused {
            if let Some(l) = self.listen.as_mut() { l.go(); }
        }
        self.record_wave_play();
        self.remember_wave(&t);
        self.prefetch_next();
    }

    // ---------- память волны ----------

    fn remember_wave(&mut self, t: &Track) {
        if self.source.station() == Some(self.played_station.as_str()) && self.active_wave_track(t)
        {
            self.save_wave_with(Some(t.full_id()));
        }
    }

    /// «Моя волна» после перезапуска продолжается, как у оригинала: сервер клонирует прошлую
    /// сессию вместе с её историей. Иначе волна начинает с чистого листа.
    fn restore_wave(&mut self) {
        let first = !std::mem::replace(&mut self.wave_restored, true);
        let Some(w) = load_wave_state() else { return };
        if w.uid != self.uid {
            return;
        }
        if first {
            self.personal_seeds = w.seeds;
        }
        // Сессию берём только при запуске; если сервер её уже закрыл, wave_session начнёт новую.
        let fresh = crate::config::now_secs().saturating_sub(w.at) < WAVE_SESSION_TTL;
        if first && fresh && self.session.is_empty() && !w.session.is_empty() {
            self.session = w.session;
            self.clone_pending = true;
            self.restore_last = Some(w.last).filter(|l| !l.is_empty());
        }
    }

    fn save_wave(&self) {
        let last = self
            .current
            .as_ref()
            .filter(|t| self.active_wave_track(t))
            .map(|t| t.full_id());
        self.save_wave_with(last);
    }

    fn save_wave_with(&self, last: Option<String>) {
        if !self.source.personal_wave() || self.uid.is_empty() {
            return;
        }
        let w = serde_json::json!({
            "uid": self.uid,
            "session": self.session,
            "last": last.unwrap_or_default(),
            "at": crate::config::now_secs(),
            "seeds": self.personal_seeds,
        });
        let path = crate::config::dir().join("wave.json");
        crate::config::enqueue_write(path.clone(),move||{
            let tmp=path.with_extension("json.tmp");
            let result=std::fs::write(&tmp,w.to_string()).and_then(|_|std::fs::rename(&tmp,path));
            if result.is_err(){let _=std::fs::remove_file(tmp);}
            result
        });
    }

    fn on_load_error(&mut self, e: String) {
        self.errors_in_row += 1;
        let name = self.current.as_ref().map(|t| t.title.clone()).unwrap_or_default();
        self.error(format!("«{name}» не загрузился: {e}"));
        self.listen = None;
        if self.errors_in_row < 5 {
            self.current = None;
            self.stop_audio();
            self.play_from_queue();
        } else {
            self.paused = true;
            self.retry_current = true;
            self.sh().loading = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn a_late_render_preserves_the_intro_and_the_standby_plan() {
        for position in [80.0,90.01,90.7,99.9] {
            let (send, receive)=mpsc::channel();
            let mut probe=MixProbe { gen:1,next:"2".into(),seconds:10,advanced:true,clock: Arc::default(),
                started:Instant::now(),pending:Some(receive),prepared:None };
            let ready=|seconds,style|PreparedMix{plan:crate::crossfade::Plan::basic(seconds,100.0,180.0),intro:None,style};
            send.send(Some(ready(7,None))).unwrap();
            probe.poll(position, false);
            assert!(probe.pending.is_some());
            assert_eq!(probe.prepared.as_ref().unwrap().plan.start,93.0);
            send.send(Some(ready(10,Some(crate::crossfade::advanced::Style::BassSwap)))).unwrap();
            drop(send);
            probe.poll(position, false);
            assert!(probe.pending.is_none());
            let selected=probe.prepared.unwrap();
            assert_eq!(selected.style.is_some(),position<90.1);
            assert_eq!(selected.plan.cue,0.0);
        }
    }

    #[test]
    fn seeking_into_a_prepared_studio_transition_preserves_the_next_intro() {
        let mut engine = test_engine();
        engine.loaded = true;
        engine.held_pos = Some(70.0);
        engine.paused = true;
        engine.mix_probe = Some(MixProbe {
            gen: engine.gen, next: "2".into(), seconds: 12, advanced: true, clock: Arc::default(),
            started: Instant::now(), pending: None,
            prepared: Some(PreparedMix {
                plan: crate::crossfade::Plan::basic(12, 100.0, 180.0),
                intro: None, style: Some(crate::crossfade::advanced::Style::VocalA),
            }),
        });
        engine.cmd(Cmd::Seek(82.0));
        assert_eq!(engine.pos(), 82.0);
        assert!(engine.mix_probe.as_ref().unwrap().prepared.is_some());
        engine.cmd(Cmd::Seek(94.0));
        assert_eq!(engine.pos(), 94.0);
        assert!(engine.mix_probe.as_ref().is_none_or(|probe|
            probe.prepared.as_ref().is_none_or(|mix| mix.style.is_none())));
    }

    #[test]
    fn studio_publishes_improvements_without_losing_a_ready_mix_to_a_late_result() {
        use crate::crossfade::advanced::Style;
        let (send, receive) = mpsc::channel();
        let mut probe = MixProbe {
            gen: 1, next: "2".into(), seconds: 12, advanced: true, clock: Arc::default(),
            started: Instant::now(), pending: Some(receive), prepared: None,
        };
        let publish = |seconds, style| send.send(Some(PreparedMix {
            plan: crate::crossfade::Plan::basic(seconds, 100.0, 180.0),
            intro: None, style: Some(style),
        })).unwrap();
        publish(8, Style::BeatFade);
        probe.poll(72.0, false);
        assert!(probe.pending.is_some());
        assert_eq!(probe.prepared.as_ref().unwrap().style, Some(Style::BeatFade));
        publish(10, Style::VocalA);
        probe.poll(77.0, false);
        assert_eq!(probe.prepared.as_ref().unwrap().style, Some(Style::VocalA));
        publish(12, Style::BassSwap);
        drop(send);
        probe.poll(89.0, false);
        assert!(probe.pending.is_none());
        assert_eq!(probe.prepared.as_ref().unwrap().style, Some(Style::VocalA));
    }

    #[test]
    fn future_prefetch_requires_same_two_tracks_and_revision(){
        let track=|id|crate::api::parse_track(&serde_json::json!({"id":id,"title":"Test","durationMs":81000})).unwrap();
        let mut queue=VecDeque::from([track(2),track(3)]);
        let mut horizon=Horizon{next:"2".into(),after:"3".into(),revision:4,audio:mpsc::channel().1,loaded:None,following:Default::default(),_request:Default::default()};
        assert!(horizon.compatible(4,&queue));
        let pending=horizon.following.clone();
        horizon.publish();
        assert!(pending.get().is_none());
        let mut frame=vec![0u8;417];
        frame[..4].copy_from_slice(&[0xff,0xfb,0x90,0]);
        let buf=Buf::completed_bytes(frame.repeat(160));
        horizon.loaded=Some((buf.clone(),Decoder::new(buf.reader()).unwrap()));
        horizon.publish();
        let (future,duration)=pending.get().unwrap();
        assert!(Arc::ptr_eq(future,&buf) && *duration>3.0);
        assert!(!horizon.compatible(5,&queue));
        queue.pop_back();
        assert!(!horizon.compatible(4,&queue));
        queue.push_back(track(4));
        assert!(!horizon.compatible(4,&queue));
        queue.swap(0,1);
        assert!(!horizon.compatible(4,&queue));
    }

    #[test]
    fn restored_wave_uses_the_latest_remote_settings_and_falls_back_to_saved_seeds() {
        let saved = vec![WAVE.into(), "settingLanguage:russian".into()];
        let remote = vec![WAVE.into(), "settingMoodEnergy:calm".into()];
        let (session, chosen) = choose_personal_session(
            WaveSession::Clone("old".into()), Some(saved.clone()), || Some(remote.clone()),
        );
        assert!(matches!(session, WaveSession::New));
        assert_eq!(chosen, Some(remote));
        let (session, chosen) = choose_personal_session(
            WaveSession::Clone("old".into()), Some(saved.clone()), || None,
        );
        assert!(matches!(session, WaveSession::Clone(id) if id == "old"));
        assert_eq!(chosen, Some(saved));
    }

    #[test]
    fn slow_history_does_not_block_recommendations_or_reorder_events_and_logout_cancels_it() {
        let server = crate::test_server::Server::new();
        let mut engine = test_engine();
        engine.uid = "local".into();
        engine.api = Some(server.api());
        engine.session = "live".into();
        engine.played_station = WAVE.into();
        let finish = |e: &mut Engine, id, feedback| {
            let mut song = test_song(id);
            song.wave_batch = Some(crate::api::WaveBatch::new("batch", "live", WAVE));
            e.begin_listen(&song, false);
            e.end_current(feedback, true, "skip");
        };
        let report = |id: &str| {
            let request = server.request();
            assert!(request.path.starts_with("/plays?clientNow="));
            let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
            assert_eq!(body["plays"][0]["trackId"], id);
            assert_eq!(body["plays"][0]["radioSessionId"], "live");
            request
        };
        finish(&mut engine, 10, Some("skip"));
        let held = report("10");
        finish(&mut engine, 11, Some("skip"));
        finish(&mut engine, 12, Some("skip"));
        engine.fetch_batch();
        let req = server.request();
        assert_eq!(req.path, "/rotor/session/live/tracks");
        let body: serde_json::Value = serde_json::from_str(&req.body).unwrap();
        let ids = body["feedbacks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["event"]["trackId"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["10", "11", "12"]);
        req.respond(200, r#"{"result":{"batchId":"b","sequence":[]}}"#);
        held.respond(503, "{}");
        report("11").respond(200, r#"{"success":false}"#);
        let last = report("12");
        finish(&mut engine, 13, None);
        engine.cmd(Cmd::Logout);
        last.expect_closed();
        server.assert_idle();
        engine.uid = "new".into();
        engine.api = Some(server.api());
        finish(&mut engine, 14, None);
        report("14").respond(204, "");
    }

    #[test]
    fn failed_wave_request_keeps_the_session_and_retries_feedback_in_order() {
        let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
        engine.session = "same-session".into();
        engine.fetching = true;
        let older = serde_json::json!({"event":{"type":"trackFinished","trackId":"1"}});
        let newer = serde_json::json!({"event":{"type":"skip","trackId":"2"}});
        engine.deferred.push(newer.clone());
        engine.handle(Msg::Batch {
            res: Err("temporary connection failure".into()), feedbacks: vec![older.clone()],
            replace: false, gen: engine.batch_gen,
        });
        assert_eq!(engine.session, "same-session");
        assert_eq!(engine.deferred, vec![older, newer]);
        assert!(!engine.fetching && engine.retry_at.is_some());
    }

    #[test]
    fn a_new_station_does_not_wait_for_old_feedback_or_reassign_it() {
        for filters in [false, true] {
            let server = crate::test_server::Server::new();
            let (tx, rx) = mpsc::channel();
            let mut e = test_engine();
            e.tx = tx;
            e.api = Some(server.api());
            e.session = "old".into();
            let mut track = test_song(7);
            track.wave_batch = Some(crate::api::WaveBatch::new("previous", "old", WAVE));
            e.feedback("skip", Some(&track), Some(3.0));
            e.fetch_batch();
            let old = server.request();
            assert_eq!(old.path, "/rotor/session/old/tracks");
            let body: serde_json::Value = serde_json::from_str(&old.body).unwrap();
            assert_eq!(body["feedbacks"][0]["event"]["trackId"], "7");
            let source = Source::Seed {
                station: "artist:23".into(),
                header: String::new(),
                title: String::new(),
            };
            if filters {
                e.request_wave_filters(source, Box::new(|result| result.unwrap()));
            } else {
                e.cmd(Cmd::Wave(source));
            }
            let new = server.request();
            assert_eq!(new.path, "/rotor/session/new");
            let body: serde_json::Value = serde_json::from_str(&new.body).unwrap();
            assert_eq!(body["seeds"][0], "artist:23");
            assert!(body.get("feedbacks").is_none() && body.get("sessions").is_none());
            e.api = None;
            let response = |session: &str, id| {
                serde_json::json!({"result":{
                "radioSessionId":session,"batchId":session,"sequence":[{"track":{"id":id,"title":"Test"}}]
            }}).to_string()
            };
            let timeout = Duration::from_secs(5);
            new.respond(200, &response("new", 23));
            e.handle(rx.recv_timeout(timeout).unwrap());
            old.respond(200, &response("old", 7));
            e.handle(rx.recv_timeout(timeout).unwrap());
            assert_eq!(e.source.station(), Some("artist:23"));
            assert_eq!(e.session, "new");
            assert_eq!(e.current.as_ref().unwrap().id, "23");
            assert!(e.queue.is_empty() && e.deferred.is_empty());
            server.assert_idle();
        }
    }

    #[test]
    fn changing_station_releases_an_unanswered_request_and_starts_the_new_one() {
        let server = crate::test_server::Server::new();
        let limit = Duration::from_secs(5);
        let (tx, rx) = mpsc::channel();
        let mut e = test_engine();
        e.tx = tx;
        e.api = Some(server.api());
        e.current = Some(test_song(7));
        let station = |id| Cmd::Wave(Source::Seed {
            station: format!("artist:{id}"), header: String::new(), title: String::new(),
        });
        let check = |id| {
            let req = server.request();
            assert_eq!(req.method, "POST");
            assert_eq!(req.path, "/rotor/session/new");
            let data: serde_json::Value = serde_json::from_str(&req.body).unwrap();
            assert_eq!(data["seeds"][0], format!("artist:{id}"));
            assert!(data.get("queue").is_none());
            req
        };
        e.cmd(station(1));
        let first = check(1);
        e.cmd(station(2));
        first.expect_closed();
        let deadline = Instant::now() + limit;
        while !e.fetching {
            assert!(Instant::now() < deadline);
            e.tick();
            thread::sleep(Duration::from_millis(1));
        }
        check(2).respond(200, r#"{"result":{"radioSessionId":"new","batchId":"b","sequence":[{"track":{"id":21,"title":"Test"}}]}}"#);
        e.api = None;
        while e.session != "new" {
            e.handle(rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).unwrap());
        }
        assert_eq!(e.current.as_ref().unwrap().id, "21");
        assert!(e.sh().error.is_none());
    }

    #[test]
    fn logout_cancels_the_initial_track_index_without_touching_a_new_account() {
        let server = crate::test_server::Server::new();
        let (tx, rx) = mpsc::channel();
        let mut engine = test_engine();
        engine.tx = tx;
        engine.uid = "12".into();
        engine.load_likes(server.api());
        let stale = server.request();
        assert_eq!(stale.path, "/users/12/likes/tracks");
        engine.cmd(Cmd::Logout);
        stale.expect_closed();
        engine.uid = "13".into();
        engine.load_likes(server.api());
        let fresh = server.request();
        assert_eq!(fresh.path, "/users/13/likes/tracks");
        engine.set_liked("7", true);
        engine.removed_likes.insert("2".into());
        engine.pending_likes.insert(
            "3".into(),
            PendingLike {
                initial: true,
                feedback: None,
            },
        );
        fresh.respond(200,r#"{"result":{"library":{"tracks":[{"id":2},{"id":"3"},{"id":4},{"id":"4"},null,{"id":null}]}}}"#);
        engine.handle(rx.recv_timeout(Duration::from_secs(8)).unwrap());
        assert_eq!(
            **engine.likes.lock().unwrap(),
            HashSet::from(["4".into(), "7".into()])
        );
        let revision = engine.sh().likes_revision;
        engine.install_likes(["4".into()].into());
        assert_eq!(engine.sh().likes_revision, revision);
        server.assert_idle();
    }

    #[test]
    fn likes_snapshot_is_shared_until_the_next_write() {
        let mut e = test_engine();
        let (mut player, _) = Player::recording();
        player.likes = e.likes.clone();
        e.merge_likes((1..=6000).map(|id| id.to_string()).collect());
        let before = player.liked_ids();
        assert!(Arc::ptr_eq(&before, &player.liked_ids()));
        e.set_liked("7", false);
        assert!(before.contains("7"));
        assert!(!player.is_liked("7"));
        assert_eq!(player.liked_ids().len(), 5999);
        e.cmd(Cmd::Logout);
        assert!(player.liked_ids().is_empty());
    }

    #[test]
    fn disliking_a_previous_song_does_not_skip_the_new_track_or_warn_after_logout() {
        let server = crate::test_server::Server::new();
        let (tx, rx) = mpsc::channel();
        let mut e = test_engine();
        e.tx = tx;
        e.api = Some(server.api());
        e.uid = "local".into();
        e.current = Some(test_song(12));
        e.queue.push_back(test_song(13));
        e.cmd(Cmd::Dislike(test_song(11)));
        let req = server.request();
        assert_eq!(req.path, "/users/local/dislikes/tracks/add-multiple");
        assert_eq!(req.body, "track-ids=11");
        assert_eq!(e.current.as_ref().unwrap().id, "12");
        e.cmd(Cmd::Logout);
        req.respond(503, "{}");
        e.handle(rx.recv_timeout(Duration::from_secs(5)).unwrap());
        assert!(e.sh().error.is_none());
        e.current = Some(test_song(21));
        e.queue.push_back(test_song(22));
        e.cmd(Cmd::Dislike(test_song(21)));
        assert_eq!(e.current.as_ref().unwrap().id, "22");
    }

    #[test]
    fn quick_like_changes_commit_only_the_last_confirmed_preference_to_the_wave() {
        let limit = Duration::from_secs(5);
        const ACCEPT: (u16, &str) = (200, "{}");
        const REJECT: (u16, &str) = (503, "{}");
        const DECLINE: (u16, &str) = (200, r#"{"result":{"success":false}}"#);
        for (initial, toggles, replies, saved) in [
            (false, 1, &[ACCEPT][..], true),
            (false, 2, &[ACCEPT, ACCEPT], false),
            (true, 2, &[ACCEPT, ACCEPT], true),
            (false, 15, &[ACCEPT], true),
            (true, 20, &[ACCEPT, ACCEPT], true),
            (false, 1, &[REJECT], false),
            (false, 2, &[REJECT], false),
            (false, 2, &[ACCEPT, REJECT], true),
            (true, 2, &[ACCEPT, REJECT], false),
            (true, 1, &[REJECT], true),
            (false, 1, &[DECLINE], false),
            (true, 1, &[DECLINE], true),
            (false, 2, &[ACCEPT, DECLINE], true),
            (true, 2, &[ACCEPT, DECLINE], false),
        ] {
            let server = crate::test_server::Server::new();
            let (tx, rx) = mpsc::channel();
            let mut e = test_engine();
            e.tx = tx;
            e.api = Some(server.api());
            e.uid = "local".into();
            e.session = "old".into();
            let mut track = test_song(10);
            track.wave_batch = Some(crate::api::WaveBatch::new("batch", "old", WAVE));
            e.current = Some(track.clone());
            e.set_liked("10", initial);
            for _ in 0..toggles { e.cmd(Cmd::LikeTrack(track.clone())); }
            let desired = initial ^ (toggles % 2 == 1);
            assert_eq!(e.likes.lock().unwrap().contains("10"), desired);
            e.session = "new".into();
            for (i, &(status, reply)) in replies.iter().enumerate() {
                let req = server.request();
                let action = if initial ^ (i == 1) { "remove" } else { "add-multiple" };
                assert_eq!(req.path, format!("/users/local/likes/tracks/{action}"));
                assert_eq!(req.body, "track-ids=10");
                req.respond(status, reply);
                e.handle(rx.recv_timeout(limit).unwrap());
            }
            assert!(e.pending_likes.is_empty());
            assert_eq!(e.likes.lock().unwrap().contains("10"), saved);
            assert_eq!(e.sh().error.is_some(), desired != saved);
            assert_eq!(e.sh().like_notice.is_some(), desired == saved && saved != initial);
            assert_eq!(e.sh().library_revision, u64::from(initial != saved));
            if initial != saved {
                let req = server.request();
                assert_eq!(req.path, "/rotor/session/old/feedback/");
                let body: serde_json::Value = serde_json::from_str(&req.body).unwrap();
                assert_eq!(body["batchId"], "batch");
                assert_eq!(body["event"]["type"], if saved { "like" } else { "unlike" });
                req.respond(200, "{}");
            }
            let (tx, flushed) = mpsc::channel();
            e.bg.send(Box::new(move || tx.send(()).unwrap())).unwrap();
            flushed.recv_timeout(limit).unwrap();
            server.assert_idle();
        }
    }

    #[test]
    fn invalidating_a_wave_clears_exhausted_filters_and_delayed_retries() {
        let mut e = test_engine();
        let batch = e.batch_request.begin();
        let filters = e.filter_request.begin();
        e.empty_batches = 4;
        e.filtered_cursor = Some("old".into());
        e.session = "old".into();
        e.fetching = true;
        e.refresh_pending = true;
        e.retry_at = Some(WaveRetry { at: Instant::now(), replace: true });
        e.invalidate_wave();
        assert!(filters.cancelled() && batch.cancelled());
        assert_eq!(e.empty_batches, 0);
        assert!(e.filtered_cursor.is_none() && e.retry_at.is_none());
        assert!(!e.fetching && !e.refresh_pending);
        assert!(e.session.is_empty());
    }

    #[test]
    fn retry_keeps_wave_replacement_until_the_listener_changes_source() {
        for replace in [false, true] {
            let mut e = test_engine();
            e.current = Some(test_song(1));
            e.fetching = true;
            let gen = e.batch_gen;
            e.handle(Msg::Batch {
                res: Err("offline".into()), feedbacks: Vec::new(), replace, gen,
            });
            let retry = e.retry_at.unwrap();
            assert_eq!(retry.replace, replace);
            e.cmd(Cmd::TrackWave(test_song(2)));
            assert!(e.retry_at.is_none());
            e.handle(Msg::Batch {
                res: Ok(wave_batch(&[3, 4])), feedbacks: Vec::new(), replace, gen,
            });
            assert_eq!(e.current.as_ref().unwrap().id, "2");
            assert!(e.queue.is_empty());
        }
    }

    fn wave_batch(ids: &[u32]) -> Batch {
        Batch {
            tracks: ids
                .iter()
                .map(|&id| {
                    let mut track = test_song(id);
                    track.wave_batch = Some(crate::api::WaveBatch::new("batch", "fixture", WAVE));
                    track
                })
                .collect(),
            batch_id: "batch".into(),
            unavailable_tail: None,
            liked: Vec::new(),
            session: "fixture".into(),
            seeds: None,
        }
    }

    #[test]
    fn replacing_wave_preserves_the_manual_queue_created_during_loading() {
        for stop in [true, false] {
            let mut e = test_engine();
            e.rules.stop_at_end = stop;
            e.current = Some(test_song(1));
            e.queue.push_back(test_song(2));
            e.cmd(Cmd::Wave(Source::Wave));
            e.cmd(Cmd::Enqueue { track: test_song(91), next: false });
            e.cmd(Cmd::Enqueue { track: test_song(92), next: true });
            e.on_batch(wave_batch(&[3, 4, 5, 92]), true);
            assert_eq!(e.current.as_ref().unwrap().id, "3");
            assert_eq!(e.queue.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["92", "91", "4", "5"]);
            for id in ["92", "91"] {
                e.advance(End::Finished);
                assert_eq!(e.current.as_ref().unwrap().id, id);
            }
            e.advance(End::Finished);
            assert_eq!(e.current.as_ref().map(|t| t.id.as_str()), (!stop).then_some("4"));
        }
    }

    #[test]
    fn revisiting_a_station_keeps_its_own_suggestion_and_listening_context() {
        let server = crate::test_server::Server::new();
        let mut e = test_engine();
        let start = |e: &mut Engine, station: &str, session: &str, id| {
            e.start_wave(
                Source::Seed {
                    station: station.into(),
                    header: String::new(),
                    title: String::new(),
                },
                false,
            );
            let mut batch = wave_batch(&[id]);
            batch.session = session.into();
            batch.tracks[0].wave_batch =
                Some(crate::api::WaveBatch::new("batch", session, station));
            e.on_batch(batch, true);
        };
        start(&mut e, "artist:1", "one", 11);
        let first = e.current.clone().unwrap();
        start(&mut e, "artist:2", "two", 21);
        assert_eq!(e.rotor_queue(), ["21"]);
        let (session, like) = e.like_feedback(&first, true).unwrap();
        assert_eq!(session, "one");
        assert_eq!(like["from"], "desktop-radio-artist-1-default");
        assert_eq!(like["batchId"], "batch");
        e.prev();
        assert_eq!(e.current.as_ref().unwrap().id, "11");
        let ctx = &e.listen.as_ref().unwrap().ctx;
        assert_eq!(ctx.session, "one");
        assert_eq!(ctx.item.as_deref(), Some("artist:1"));
        e.api = Some(server.api());
        e.end_current(Some("skip"), true, "skip");
        assert!(e.deferred.is_empty());
        let request = server.request();
        assert_eq!(request.path, "/rotor/session/one/feedback/");
        let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(body["event"]["trackId"], "11");
        assert_eq!(body["event"]["type"], "skip");
        request.respond(200, "{}");
        e.api = None;
        e.advance(End::Finished);
        assert_eq!(e.current.as_ref().unwrap().id, "21");
        start(&mut e, "artist:3", "three", 11);
        let current = e.current.as_ref().unwrap();
        assert_eq!(e.like_feedback(current, false).unwrap().0, "three");
        assert_eq!(e.like_feedback(&first, true).unwrap().0, "one");
        e.cmd(Cmd::TrackWave(first));
        assert!(e.current.as_ref().unwrap().wave_batch.is_none());
        assert_eq!(e.rotor_queue(), ["11"]);
    }

    #[test]
    fn skipping_during_refill_starts_one_track_before_refreshing_suggestions() {
        let mut e = test_engine();
        e.session = "fixture".into();
        e.current = Some(test_song(2));
        e.fetching = true;
        e.deferred.push(serde_json::json!({"event":{"type":"skip","trackId":"2"}}));
        e.cmd(Cmd::Next);
        assert!(e.current.is_none() && e.fetching);
        e.handle(Msg::Batch {
            res: Ok(wave_batch(&[3, 4, 5])), feedbacks: Vec::new(), replace: false, gen: e.batch_gen,
        });
        assert_eq!(e.current.as_ref().unwrap().id, "3");
        assert!(e.queue.is_empty());
        assert_eq!(e.deferred.len(), 1);
        assert_eq!(e.rotor_queue(), ["3"]);
    }

    #[test]
    fn rejected_filter_update_keeps_the_current_wave() {
        let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
        let track = crate::api::parse_track(&serde_json::json!({"id": 1, "title":"fixture"})).unwrap();
        engine.current = Some(track);
        engine.session = "playing".into();
        let (tx, rx) = mpsc::channel();
        engine.handle(Msg::WaveFilters {
            source: Source::Wheel { seeds: vec!["activity:road-trip".into()], title: "В дороге".into() },
            res: Err("offline".into()),
            gen: engine.batch_gen,
            finish: Box::new(move |result| tx.send(result).unwrap()),
        });
        assert!(matches!(rx.recv().unwrap(), Err(error) if error == "offline"));
        assert_eq!(engine.session, "playing");
        assert!(matches!(engine.source, Source::Wave));
        assert_eq!(engine.current.as_ref().map(|track| track.id.as_str()), Some("1"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "uses the music catalog and the configured playback account"]
    fn audition_catalog_transition() {
        use crate::crossfade::analysis::{Edge, EDGE_SECONDS};
        let Ok(selection) = std::env::var("MUSIC_MIX_TRACKS") else { return };
        let items: Vec<&str> = selection.split('|').collect();
        assert_eq!(items.len(), 4);
        let seconds = std::env::var("MUSIC_MIX_SECONDS").ok().and_then(|value| value.parse::<u8>().ok()).unwrap_or(9).clamp(3, 24);
        let advanced = std::env::var_os("MUSIC_ADVANCED_MIX").is_some();
        if advanced {
            crate::crossfade::models::set_enabled(true);
            let deadline = Instant::now()+Duration::from_secs(180);
            while !crate::crossfade::models::ready() && Instant::now()<deadline { thread::sleep(Duration::from_millis(50)); }
            assert!(crate::crossfade::models::ready(), "{}", crate::crossfade::models::status());
        }
        let mut cfg = crate::config::Config::load_settings();
        cfg.resolve_login();
        let api = Api::new(cfg.token.as_deref().unwrap_or_default());
        let track = |artist: &str, title: &str| {
            let found = api.search(&format!("{artist} {title}"), "track").expect("catalog search failed");
            let t = found.tracks.into_iter().find(|t| t.title.eq_ignore_ascii_case(title)
                && t.artist_list.iter().any(|a| a.name.eq_ignore_ascii_case(artist))).expect("exact track missing");
            let (buf, decoder) = load_track(&api, &t, true, Duration::from_secs(2)).expect("playback unavailable");
            let duration = decoder.total_duration().map(|d| d.as_secs_f32()).unwrap_or(t.duration_ms as f32 / 1000.0);
            let deadline = Instant::now() + Duration::from_secs(45);
            while !buf.complete() {
                assert!(Instant::now() < deadline, "buffer did not finish");
                thread::sleep(Duration::from_millis(50));
            }
            println!("{} — {} ({:.2} s)", t.artists, t.title, duration);
            (buf, duration)
        };
        let (out, duration) = track(items[0], items[1]);
        let (next, next_duration) = track(items[2], items[3]);
        for (buffer, at) in [(&out, (duration-EDGE_SECONDS).max(0.0)), (&next,0.0)] {
            let mut d = Decoder::new(buffer.reader()).unwrap();
            if at > 0.0 { d.try_seek(Duration::from_secs_f32(at)).unwrap(); }
            let (rate, ch) = (d.sample_rate(), d.channels());
            let edge = Edge::read(d, rate, ch, at).unwrap();
            println!("edge at {at:.2} s, BPM {:?}, RMS/bass/mid/high per second {:.2?}", edge.measured_bpm(), edge.levels());
        }
        let probe = MixProbe::start(1, "next".into(), seconds, out.clone(), next.clone(), MixContext { duration, next_duration, position: 0.0, following:None });
        let rx=probe.pending.unwrap();
        if advanced {
            let reserve=rx.recv_timeout(Duration::from_secs(15)).unwrap();
            assert!(reserve.is_none_or(|m|m.style.is_none() && m.plan.cue==0.0));
        }
        let mut ready = rx.recv_timeout(Duration::from_secs(150)).unwrap().expect("no adaptive mix");
        if advanced {
            println!("first render {:?}", probe.started.elapsed());
            loop {
                match rx.recv_timeout(Duration::from_secs(150)) {
                    Ok(Some(improved)) => ready = improved,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    _ => panic!("incomplete Studio render"),
                }
            }
        }
        println!("analysis took {:?}", probe.started.elapsed());
        if advanced { assert!(ready.style.is_some(), "advanced planner fell back to ordinary mode"); }
        let style = ready.style;
        let plan = ready.plan;
        if let Ok(value) = std::env::var("MUSIC_MIX_MIN_SECONDS") {
            let minimum: f32 = value.parse().unwrap();
            assert!(plan.end-plan.start >= minimum,"transition too short: {}",plan.end-plan.start);
        }
        if let Ok(expected) = std::env::var("MUSIC_MIX_EXPECT_STYLE") {
            assert_eq!(style.map(|value| format!("{value:?}")),Some(expected));
        }
        println!("style {style:?}, outgoing tempo {:?}",plan.outgoing_tempo);
        println!("start {:.3}, end {:.3}, cue {:.3}, tempo {:?}, mix {:?}", plan.start, plan.end, plan.cue, plan.tempo, plan.mix);
        let mut from = Decoder::new(out.reader()).unwrap();
        from.try_seek(Duration::from_secs_f32(plan.start)).unwrap();
        let to = ready.intro.unwrap_or_else(|| Decoder::new(next.reader()).unwrap());
        let left = crate::crossfade::Control::default();
        let right = crate::crossfade::Control::default();
        let hold = (plan.lead_in * 1000.0) as u16;
        let ms = ((plan.end-plan.start)*1000.0).round() as i32 - i32::from(hold);
        if style.is_some() { left.start(-1,0,Default::default()); }
        else {
            left.start(-ms,hold,plan.mix);
            right.start(ms,hold,plan.mix);
        }
        let mut sources: Box<dyn rodio::Source<Item=f32>> = if style.is_some() {
            Box::new(Eq::new(to, Default::default(), right))
        } else { Box::new(Eq::new(from, Default::default(), left).mix(Eq::new(to, Default::default(), right))) };
        let rate = sources.sample_rate();
        let channels = sources.channels();
        let count = ((plan.end-plan.start) * rate as f32).round() as usize * usize::from(channels);
        let tail = if std::env::var_os("MUSIC_MIX_TAIL").is_some() { plan.tempo.map_or(2.0,|tempo| (tempo.hold+tempo.release-(plan.end-plan.start)).max(0.0)+4.0) } else { 0.0 };
        let rendered = count+(tail*rate as f32).round() as usize*usize::from(channels);
        let mut preview = std::env::var_os("MUSIC_MIX_PREVIEW").map(|path| {
            use std::io::Write;
            let mut file = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
            let bytes = u32::try_from(rendered*2).unwrap();
            file.write_all(b"RIFF").unwrap();
            file.write_all(&(36+bytes).to_le_bytes()).unwrap();
            file.write_all(b"WAVEfmt \x10\x00\x00\x00\x01\x00").unwrap();
            file.write_all(&channels.to_le_bytes()).unwrap();
            file.write_all(&rate.to_le_bytes()).unwrap();
            file.write_all(&(rate*u32::from(channels)*2).to_le_bytes()).unwrap();
            file.write_all(&(channels*2).to_le_bytes()).unwrap();
            file.write_all(b"\x10\x00data").unwrap();
            file.write_all(&bytes.to_le_bytes()).unwrap();
            file
        });
        let mut peak = 0.0_f32;
        let mut sum = 0.0;
        let mut clipped = 0;
        for _ in 0..rendered {
            let sample = sources.next().unwrap();
            assert!(sample.is_finite());
            if let Some(file) = &mut preview {
                use std::io::Write;
                file.write_all(&((sample.clamp(-1.0,1.0)*32767.0).round() as i16).to_le_bytes()).unwrap();
            }
            peak = peak.max(sample.abs());
            if sample.abs() >= 1.0 { clipped += 1; }
            sum += f64::from(sample).powi(2);
        }
        println!("rendered {rendered} samples, peak {peak:.4}, RMS {:.3}, full-scale samples {clipped}", (sum / rendered as f64).sqrt());
        assert!(peak > 0.01 && peak <= 1.00001, "mixed peak {peak}");
        assert_eq!(clipped, 0, "mixed audio clips");
        if let Some(mut file) = preview {
            use std::io::Write;
            file.flush().unwrap();
        }

        let prepared = if advanced {
            Some(crate::crossfade::advanced::prepare(&out,&next,duration,next_duration,0.0,seconds,|| true).unwrap())
        } else { None };
        let late = std::env::var("MUSIC_MIX_LATE_SECONDS").ok().and_then(|value| value.parse::<f32>().ok());
        let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
        if std::env::var("MUSIC_TEST_SOFTWARE_OUTPUT").as_deref()==Ok("1") {attach_mixer(&mut engine);}
        engine.volume = 0.0;
        engine.paused = false;
        engine.source = Source::List { kind: ListKind::Tracks, id: String::new(), title: String::new() };
        let metadata = |id, seconds: f32| crate::api::parse_track(&serde_json::json!({
            "id": id, "title": "Test", "durationMs": (seconds * 1000.0) as u64
        })).unwrap();
        engine.current = Some(metadata(1,duration));
        engine.queue.push_back(metadata(2,next_duration));
        engine.start_current();
        engine.play_loaded((out.clone(), Decoder::new(out.reader()).unwrap()));
        engine.prefetch = Some(("2".into(), (next.clone(), Decoder::new(next.reader()).unwrap())));
        engine.cmd(Cmd::Crossfade(seconds));
        engine.cmd(Cmd::Seek((plan.start + late.unwrap_or(-1.6)).max(0.0)));
        if let Some(mix) = prepared {
            engine.mix_probe = Some(MixProbe { gen: engine.gen, next: "2".into(), seconds, advanced: true, clock: Arc::default(),
                started: Instant::now(), pending: None,
                prepared: Some(PreparedMix { plan: mix.plan, intro: Some(mix.intro), style: Some(mix.style) }) });
        }
        let deadline = Instant::now() + Duration::from_secs_f32(plan.end-plan.start+8.0);
        let mut observed = false;
        while engine.current.as_ref().is_some_and(|t| t.id == "1") {
            assert!(Instant::now() < deadline, "audio device handoff timed out");
            engine.tick();
            if let Some(active) = &engine.overlap {
                if advanced && !observed {
                    assert!(active.rendered);
                    engine.cmd(Cmd::PlayPause);
                    assert!(engine.sink().unwrap().is_paused() && engine.overlap.as_ref().unwrap().sink.is_paused());
                    let paused = engine.pos();
                    thread::sleep(Duration::from_millis(30));
                    assert!((engine.pos()-paused).abs()<0.05);
                    engine.cmd(Cmd::Volume(0.3));
                    assert_eq!(engine.sink().unwrap().volume(),0.0);
                    assert!((engine.overlap.as_ref().unwrap().sink.volume()-0.09).abs()<0.00001);
                    engine.cmd(Cmd::Volume(0.0));
                    engine.resume();
                }
                observed = true;
                let active = engine.overlap.as_ref().unwrap();
                let expected_cue = plan.cue+late.map_or(0.0,|media| {
                    let skip = plan.elapsed(plan.start+media);
                    plan.tempo.map_or(skip,|tempo| tempo.media_time(skip))
                });
                assert!((active.cue - expected_cue).abs() < 0.08,
                    "unexpected fallback on device: actual cue {}, expected {}, position {}, target {}, probe {:?}",
                    active.cue, plan.cue, engine.pos(), plan.start,
                    engine.mix_probe.as_ref().map(|p| (p.started.elapsed(), p.pending.is_some(), p.prepared.as_ref().map(|m| m.plan.cue))));
                assert_eq!(active.tempo.is_some(), plan.tempo.is_some());
                if std::env::var_os("MUSIC_MIX_SKIP").is_some() && active.sink.get_pos().as_secs_f32()>0.6 {
                    engine.cmd(Cmd::Next);
                    assert!(engine.overlap.is_none() && engine.current.as_ref().is_some_and(|t| t.id=="2"));
                    assert!(engine.loaded && engine.pos()<0.25 && engine.song_tempo.is_none());
                    assert!(!engine.sink().unwrap().empty() && !engine.sink().unwrap().is_paused());
                    println!("muted audio device skip verified");
                    return;
                }
                if std::env::var_os("MUSIC_MIX_CANCEL").is_some() && active.sink.get_pos().as_secs_f32()>(plan.end-plan.start)*0.55 {
                    let before = engine.pos();
                    engine.cmd(Cmd::Crossfade(0));
                    assert!(engine.overlap.is_none() && engine.prefetch.is_some());
                    assert!(engine.current.as_ref().is_some_and(|track| track.id=="1"));
                    thread::sleep(Duration::from_millis(50));
                    assert!((engine.pos()-before).abs()<0.20,"cancel changed media position: {before} -> {}",engine.pos());
                    assert!(!engine.sink().unwrap().empty() && !engine.sink().unwrap().is_paused());
                    engine.cmd(Cmd::Seek(3.0));
                    thread::sleep(Duration::from_millis(30));
                    assert!((engine.pos()-3.0).abs()<0.30);
                    println!("muted audio device cancellation at {before:.3}, native playback and seek verified");
                    return;
                }
            }
            thread::sleep(engine.next_tick);
        }
        assert!(observed && engine.current.as_ref().is_some_and(|t| t.id == "2"));
        let elapsed = engine.pos();
        let expected = plan.cue + plan.tempo.map_or(plan.end-plan.start, |tempo| tempo.media_time(plan.end-plan.start));
        assert!((elapsed - expected).abs() < 0.85, "playback position {elapsed} expected {expected}");
        engine.cmd(Cmd::Seek(2.0));
        thread::sleep(Duration::from_millis(30));
        assert!((engine.pos() - 2.0).abs() < 0.30);
        println!("muted audio device handoff at {elapsed:.3}, seek verified");

    }

    #[cfg(target_os = "macos")]
    #[test]
    fn cached_aac_uses_its_audible_outro_and_preserves_the_intro() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("beat.wav");
        let aac = dir.path().join("beat.m4a");
        let rate = 44_100u32;
        let count = rate * 20;
        let mut pcm = std::io::BufWriter::new(std::fs::File::create(&wav).unwrap());
        pcm.write_all(b"RIFF").unwrap();
        pcm.write_all(&(36 + 2 * count).to_le_bytes()).unwrap();
        pcm.write_all(b"WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00").unwrap();
        pcm.write_all(&rate.to_le_bytes()).unwrap();
        pcm.write_all(&(rate * 2).to_le_bytes()).unwrap();
        pcm.write_all(b"\x02\x00\x10\x00data").unwrap();
        pcm.write_all(&(count * 2).to_le_bytes()).unwrap();
        for i in 0..count {
            let t = i as f32 / rate as f32;
            let phase = (t - 0.5).rem_euclid(0.5);
            let x = if (0.5..19.0).contains(&t) {
                24000.0 * (-phase * 16.0).exp() * (65.0 * phase * std::f32::consts::TAU).sin()
            } else { 0.0 };
            pcm.write_all(&(x as i16).to_le_bytes()).unwrap();
        }
        pcm.flush().unwrap();
        let result = std::process::Command::new("/usr/bin/afconvert").args(["-f", "m4af", "-d", "aac"])
            .arg(&wav).arg(&aac).output().unwrap();
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        let buffer = Buf::completed_bytes(std::fs::read(aac).unwrap());
        let mut cue = Decoder::new(buffer.reader()).unwrap();
        cue.try_seek(Duration::from_millis(12_500)).unwrap();
        let mut dry = Decoder::new(buffer.reader()).unwrap().skip(rate as usize * 25 / 2);
        let mut peak = 0.0_f32;
        for _ in 0..rate / 10 {
            peak = peak.max((dry.next().unwrap() - cue.next().unwrap()).abs());
        }
        assert!(peak < 0.0001, "AAC cue mismatch {peak}");
        let probe = MixProbe::start(1, "next".to_owned(), 6, buffer.clone(), buffer, MixContext { following:None,duration: 20.0, next_duration: 20.0, position: 0.0 });
        let plan = probe.pending.unwrap().recv_timeout(Duration::from_secs(10)).unwrap().unwrap().plan;
        assert!((19.00..19.35).contains(&plan.end), "end {}", plan.end);
        assert!((0.32..0.57).contains(&plan.lead_in), "intro {}", plan.lead_in);
        assert!(plan.mix.bass);
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "requires an audio output"]
    fn crossfade_pauses_seeks_and_hands_off_at_the_audible_position() {
        transport_check(false);
    }

    pub(super) fn attach_mixer(engine:&mut Engine) {
        let (input,mut mixer)=rodio::dynamic_mixer::mixer::<f32>(2,48000);
        let alive=Arc::downgrade(&input);
        let output=PlaybackOutput::Mixer(input);
        let (sink,_)=Sink::new_idle();
        engine.audio=Some((output,sink));
        thread::spawn(move || {
            let mut deadline=Instant::now();
            while alive.strong_count()>1 {
                for _ in 0..960 {
                    if let Some(sample)=mixer.next() {assert!(sample.is_finite());}
                }
                deadline+=Duration::from_millis(10);
                thread::sleep(deadline.saturating_duration_since(Instant::now()));
            }
        });
    }

    #[test]
    fn lyric_clock_follows_rendered_frames_between_polls_and_checks_the_track() {
        let mut frame = vec![0u8; 417];
        frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0]);
        let buf = Buf::completed_bytes(frame.repeat(160));
        for speed in SPEEDS {
            let mut e = test_engine();
            let (mut player, _) = Player::recording();
            player.shared = e.shared.clone();
            let (input, mut mixer) = rodio::dynamic_mixer::mixer::<f32>(2, 44100);
            let (sink, _) = Sink::new_idle();
            e.audio = Some((PlaybackOutput::Mixer(input), sink));
            let t = test_song(23);
            e.current = Some(t.clone());
            e.sh().track = Some(t);
            e.speed = speed;
            e.paused = false;
            e.play_loaded((buf.clone(), Decoder::new(buf.reader()).unwrap()));
            e.sync();
            let deadline = Instant::now() + Duration::from_secs(8);
            let mut played = 0;
            while player.lyric_position("23").unwrap() < 0.1 {
                for _ in 0..882 {
                    assert!(mixer.next().is_some_and(f32::is_finite));
                }
                played += 441;
                let seconds = (played - 2) as f32 / 44100.0 - e.health.gap();
                let lag = seconds.max(0.0) - player.lyric_position("23").unwrap() / speed;
                assert!((-0.001..=0.003).contains(&lag), "{speed}: {lag}");
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(player.lyric_position("24"), None);
            assert_eq!(e.sh().position, 0.0);
            let stopped = player.lyric_position("23");
            thread::sleep(Duration::from_millis(8));
            assert_eq!(player.lyric_position("23"), stopped);
            e.cmd(Cmd::Pause);
            e.cmd(Cmd::Seek(1.0));
            e.sync();
            assert!((player.lyric_position("23").unwrap() - 1.0).abs() < 0.03);
            e.reset();
            assert_eq!(player.lyric_position("23"), None);
        }
    }

    #[test]
    fn mixer_pauses_seeks_and_hands_off_at_the_audible_position() {
        transport_check(true);
    }

    fn transport_check(software:bool) {
        let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
        if software {attach_mixer(&mut engine);}
        let track = |id| crate::api::parse_track(&serde_json::json!({"id":id,"title":"Test","durationMs":4180})).unwrap();
        let mut frame = vec![0u8; 417];
        frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0]);
        let buffer = Buf::completed_bytes(frame.repeat(160));
        let decode = || (buffer.clone(), Decoder::new(buffer.reader()).unwrap());
        let wait = |engine: &mut Engine, check: fn(&Engine) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(8);
            while !check(engine) {
                assert!(Instant::now() < deadline, "audio transition timed out at {}", engine.pos());
                engine.tick();
                thread::sleep(Duration::from_millis(15));
            }
        };
        engine.paused = false;
        engine.volume = 0.0;
        engine.source = Source::List { kind:ListKind::Album, id:"test".into(), title:String::new() };
        engine.list = Some(ListPlay { cursor: 0, all:vec![track(1), track(2)].into(), deferred:Default::default(), after:After::Loop });
        engine.current = Some(track(1));
        engine.queue.push_back(track(2));
        engine.start_current();
        engine.play_loaded(decode());
        engine.prefetch = Some(("2".into(), decode()));
        engine.cmd(Cmd::Crossfade(3));
        engine.cmd(Cmd::Seek(2.7));
        engine.tick();
        assert!(engine.overlap.is_none() && engine.mix_probe.is_none());
        engine.cmd(Cmd::Seek(0.0));
        engine.shuffle = true;
        wait(&mut engine, |e| e.overlap.is_some());
        engine.cmd(Cmd::PlayPause);
        assert!(engine.sink().unwrap().is_paused() && engine.overlap.as_ref().unwrap().sink.is_paused());
        engine.cmd(Cmd::Seek(1.0));
        assert!(engine.sink().unwrap().is_paused());
        assert!((engine.pos()-1.0).abs()<0.03);
        assert!(engine.overlap.is_none() && engine.prefetch.as_ref().is_some_and(|(id,_)| id == "2"));
        engine.resume();
        wait(&mut engine, |e| e.overlap.is_some());
        wait(&mut engine, |e| e.current.as_ref().is_some_and(|t| t.id == "2"));
        assert!(engine.pos() > 1.2 && engine.pos() < 3.0);
        assert!(engine.queue.is_empty() && engine.overlap.is_none());
        assert_eq!(engine.history.last().unwrap().id, "1");
    }

    #[test]
    fn failed_audio_never_repeats_or_advances_as_finished(){
        for repeat in [Repeat::Off,Repeat::One] {
            let mut e=test_engine();
            attach_mixer(&mut e);
            let mut frame=vec![0u8;417];
            frame[..4].copy_from_slice(&[0xff,0xfb,0x90,0]);
            let buf=Buf::interrupted(frame.repeat(32));
            e.current=Some(test_song(1));
            e.queue.push_back(test_song(2));
            e.repeat=repeat;
            e.paused=false;
            e.start_current();
            e.play_loaded((buf.clone(),Decoder::new(buf.reader()).unwrap()));
            let deadline=Instant::now()+Duration::from_secs(5);
            while !e.paused && Instant::now()<deadline {
                e.tick();
                thread::sleep(Duration::from_millis(10));
            }
            assert!(e.paused && e.retry_current && e.current_buf.is_none());
            assert_eq!(e.current.unwrap().id,"1");
            assert!(e.history.is_empty());
            assert_eq!(e.queue.front().unwrap().id,"2");
        }
    }

    #[test]
    fn large_queue_uses_indices_and_preserves_every_position(){
        let mut e=test_engine();
        let tracks:Arc<[Track]>=(1..=10000).map(test_song).collect();
        e.cmd(Cmd::PlayList{source:Source::List{kind:ListKind::Album,id:"q".into(),title:String::new()},tracks,start:0,selected:true,after:After::Loop});
        assert!(e.queue.len()<=128);
        assert_eq!(e.queue.len()+e.tail_indices.len(),9999);
        e.cmd(Cmd::Shuffle(true));
        e.cmd(Cmd::Shuffle(false));
        for n in 1..=350 {
            assert_eq!(e.current.as_ref().unwrap().id,n.to_string());
            e.cmd(Cmd::Next);
        }
        assert_eq!(e.current.as_ref().unwrap().id,"351");
        assert_eq!(e.queue.len()+e.tail_indices.len(),9649);
    }

    #[test]
    fn appending_to_a_large_playlist_keeps_the_window_bounded() {
        let mut e = test_engine();
        e.cmd(Cmd::PlayList {
            source: Source::List { kind: ListKind::Album, id: "q".into(), title: String::new() },
            tracks: (1..=512).map(test_song).collect(), start: 0, selected: true, after: After::Loop,
        });
        for id in [513, 514] {
            e.cmd(Cmd::Enqueue { track: test_song(id), next: false });
        }
        e.cmd(Cmd::Shuffle(true));
        e.cmd(Cmd::Shuffle(false));
        assert!(e.queue.len() <= 128);
        assert_eq!(e.appended.len(), 2);
        e.cmd(Cmd::Jump(298));
        for n in 300..=514 {
            assert_eq!(e.current.as_ref().unwrap().id, n.to_string());
            assert!(e.queue.len() <= 128);
            e.cmd(Cmd::Next);
        }
        assert!(e.appended.is_empty());
    }

    #[test]
    fn skipping_a_stalled_stream_releases_the_decoder_without_aborting_a_parallel_save() {
        use std::io::Read;
        let mut audio = b"RIFF".to_vec();
        audio.extend(1152036u32.to_le_bytes());
        audio.extend(b"WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00");
        audio.extend(48000u32.to_le_bytes());
        audio.extend(96000u32.to_le_bytes());
        audio.extend(b"\x02\x00\x10\x00data");
        audio.extend(1152000u32.to_le_bytes());
        audio.resize(16428, 0);
        let buf = Buf::receiving(audio, 1152044);
        let mut save = buf.reader();
        let mut e = test_engine();
        attach_mixer(&mut e);
        e.current = Some(test_song(1));
        e.paused = false;
        e.play_loaded((buf.clone(), Decoder::streaming(buf.reader()).unwrap()));
        let deadline = Instant::now() + Duration::from_secs(3);
        while e.pos() < 0.1 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(e.pos() >= 0.1);
        e.cmd(Cmd::Next);
        let deadline = Instant::now() + Duration::from_secs(1);
        while Arc::strong_count(&buf) > 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(Arc::strong_count(&buf), 2);
        let mut header = [0; 4];
        save.read_exact(&mut header).unwrap();
        assert_eq!(&header, b"RIFF");
        assert!(!buf.failed());
    }

    #[test]
    fn changing_queue_head_cancels_stale_prefetch_but_keeps_loading_the_current_track() {
        let mut e = test_engine();
        e.queue.push_back(test_song(2));
        e.current = Some(test_song(1));
        e.prefetching = Some("2".into());
        let stale = e.prefetch_ticket.begin();
        let old = e.prefetch_revision;
        e.cmd(Cmd::Enqueue { track: test_song(3), next: true });
        e.tick();
        assert!(stale.cancelled());
        assert_ne!(e.prefetch_revision, old);
        assert!(e.prefetching.is_none());
        e.prefetching = Some("1".into());
        let wanted = e.prefetch_ticket.begin();
        e.tick();
        assert!(!wanted.cancelled());
        assert_eq!(e.prefetching.as_deref(), Some("1"));
        e.clear_queue();
        assert!(wanted.cancelled());
    }

    fn half_loaded_waveform() -> Arc<Buf> {
        let mut audio = b"RIFF".to_vec();
        audio.extend(1152036u32.to_le_bytes());
        audio.extend(b"WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00");
        audio.extend(48000u32.to_le_bytes());
        audio.extend(96000u32.to_le_bytes());
        audio.extend(b"\x02\x00\x10\x00data");
        audio.extend(1152000u32.to_le_bytes());
        audio.resize(576044, 0);
        Buf::receiving(audio, 1152044)
    }

    #[test]
    fn play_waits_for_the_latest_seek_after_a_device_change_or_cold_start() {
        for scenario in 0..4 {
            let (tx, rx) = mpsc::channel();
            let mut e = Engine::new(tx, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
            let mut song = test_song(1);
            song.user_requested = true;
            e.current = Some(song);
            let buf = half_loaded_waveform();
            if scenario != 0 {
                attach_mixer(&mut e);
                e.paused = false;
            }
            e.play_loaded((buf.clone(), Decoder::new(buf.reader()).unwrap()));
            if scenario == 3 {
                e.switch_output(false);
            }
            e.cmd(Cmd::Seek(10.0));
            if scenario == 1 || scenario == 2 {
                e.switch_output(scenario == 1);
            }
            assert_eq!(e.seek_position(), 10.0);
            if scenario != 1 {
                e.cmd(Cmd::Resume);
            }
            e.sync();
            assert!(e.pending_seek.is_some() && e.audio.is_none());
            assert!(e.sh().loading);
            assert!(!e.sh().playing);
            e.cmd(Cmd::Seek(2.5));
            e.cmd(Cmd::Speed(1.25));
            attach_mixer(&mut e);
            while e.pending_seek.is_some() {
                e.handle(rx.recv_timeout(Duration::from_secs(2)).unwrap());
            }
            e.sync();
            assert!(e.sh().playing && !e.paused);
            assert!(!e.sh().loading);
            assert_eq!(e.song_cue, 2.5);
            assert_eq!(e.health.speed, 1.25);
            assert!(e.cued.is_none() && e.held_pos.is_none());
        }
    }

    #[test]
    fn changing_output_does_not_open_a_paused_track_or_revive_it_after_logout() {
        let (tx, rx) = mpsc::channel();
        let mut e = Engine::new(tx, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
        attach_mixer(&mut e);
        e.current = Some(test_song(1));
        let buf = half_loaded_waveform();
        e.play_loaded((buf.clone(), Decoder::new(buf.reader()).unwrap()));
        e.switch_output(true);
        assert!(e.paused && e.audio.is_none() && e.loaded);
        e.cmd(Cmd::Seek(10.0));
        e.cmd(Cmd::Resume);
        assert!(e.pending_seek.is_some() && e.audio.is_none());
        e.cmd(Cmd::Logout);
        e.handle(rx.recv_timeout(Duration::from_secs(2)).unwrap());
        e.sync();
        assert!(e.audio.is_none() && e.pending_seek.is_none() && e.current_buf.is_none());
        assert!(!e.sh().loading);
        assert!(!e.sh().playing);
    }

    #[test]
    fn seeks_during_download_keep_only_the_latest_target_and_accumulate_offsets() {
        let buf = half_loaded_waveform();
        let (tx, rx) = mpsc::channel();
        let mut engine = Engine::new(tx, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
        attach_mixer(&mut engine);
        engine.current = Some(test_song(1));
        engine.paused = true;
        engine.play_loaded((buf.clone(), Decoder::new(buf.reader()).unwrap()));
        assert!(engine.loaded && engine.paused);
        for _ in 0..24 {
            engine.cmd(Cmd::Seek(10.0));
        }
        engine.cmd(Cmd::Seek(0.5));
        engine.cmd(Cmd::SeekBy(2.0));
        engine.cmd(Cmd::SeekBy(2.0));
        engine.cmd(Cmd::SeekBy(-1.0));
        let deadline = Instant::now() + Duration::from_secs(2);
        while (engine.pos() - 3.5).abs() > 0.01 {
            let msg = rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("queued seeks stalled behind unread bytes");
            engine.handle(msg);
            assert!(engine.sh().error.is_none());
        }
        assert!(engine.paused && engine.sink().unwrap().is_paused());
        engine.cmd(Cmd::Seek(11.0));
        engine.stop_audio();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Arc::strong_count(&buf) > 2 {
            assert!(Instant::now() < deadline, "stopped seek still owns audio");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!engine.loaded);
    }

    #[test]
    fn paused_wave_and_single_track_repeat_do_not_start_studio() {
        let mut engine = test_engine();
        attach_mixer(&mut engine);
        engine.cmd(Cmd::Crossfade(8));
        engine.on_batch(wave_batch(&[1, 2, 3, 4, 5]), false);
        assert!(engine.current.is_some() && engine.paused);
        let mut frame = vec![0u8; 417];
        frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0]);
        let buf = Buf::completed_bytes(frame.repeat(160));
        engine.play_loaded((buf.clone(), Decoder::new(buf.reader()).unwrap()));
        engine.tick();
        assert!(engine.loaded && !engine.studio_started);
        engine.cmd(Cmd::Repeat(Repeat::One));
        engine.cmd(Cmd::Resume);
        engine.sync();
        assert!(engine.sh().playing && !engine.studio_started);
        engine.cmd(Cmd::Repeat(Repeat::Off));
        engine.sync();
        assert!(engine.studio_started);
    }

    #[test]
    fn idle_engine_waits_for_messages_and_keeps_retry_deadlines() {
        let mut engine = test_engine();
        assert_eq!(engine.wake_after(), None);
        engine.retry_at = Some(WaveRetry { at: Instant::now() + Duration::from_secs(3), replace: false });
        assert!(engine.wake_after().is_some_and(|delay| delay <= Duration::from_secs(3)));
        engine.retry_at.as_mut().unwrap().at = Instant::now();
        assert_eq!(engine.wake_after(), Some(Duration::ZERO));
        engine.tick();
        assert_eq!(engine.wake_after(), None);
        attach_mixer(&mut engine);
        assert!(engine.wake_after().is_some());
        engine.cmd(Cmd::Logout);
        assert!(engine.audio.is_none());
        assert_eq!(engine.wake_after(), None);
        engine.paused = false;
        assert_eq!(engine.wake_after(), Some(engine.next_tick));
    }

    #[test]
    fn idle_player_wakes_for_controls_and_shutdown() {
        let (tx, rx) = mpsc::channel();
        let (events, updates) = mpsc::channel();
        let engine_sender = tx.clone();
        let state = Arc::new(Mutex::new(Shared::default()));
        let snapshot = state.clone();
        let worker = thread::spawn(move || {
            let notify = Arc::new(move || { let _ = events.send(()); });
            Engine::new(engine_sender, snapshot, Default::default(), notify, Default::default()).run(rx);
        });
        for volume in [0.4, 0.1, 0.95] {
            tx.send(Msg::Cmd(Cmd::Volume(volume))).unwrap();
            updates.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(state.lock().unwrap().volume, volume);
        }
        tx.send(Msg::Shutdown).unwrap();
        assert!(matches!(updates.recv_timeout(Duration::from_secs(2)), Err(RecvTimeoutError::Disconnected)));
        worker.join().unwrap();
    }

    #[test]
    fn paused_preload_waits_for_play_without_opening_a_device() {
        for action in 0..4 {
            let mut e = test_engine();
            e.current = Some(test_song(1));
            let mut frame = vec![0u8; 417];
            frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0]);
            let buf = Buf::completed_bytes(frame.repeat(160));
            e.play_loaded((buf.clone(), Decoder::new(buf.reader()).unwrap()));
            e.tick();
            assert!(e.paused && e.loaded && e.audio.is_none() && e.cued.is_some());
            assert_eq!(e.wake_after(), None);
            assert!(!e.sh().loading);
            assert!(e.sh().audio.upgrade().is_some());
            e.cmd(Cmd::Speed(1.25));
            assert!(e.audio.is_none());
            match action {
                0 => {
                    attach_mixer(&mut e);
                    e.cmd(Cmd::Resume);
                    e.sync();
                    assert!(e.sh().playing && e.cued.is_none());
                    assert_eq!(e.health.speed, 1.25);
                }
                1 => {
                    e.cmd(Cmd::Seek(1.5));
                    assert!(e.paused && e.cued.is_some() && e.audio.is_none());
                    assert!((e.pos() - 1.5).abs() < 0.02);
                    attach_mixer(&mut e);
                    e.cmd(Cmd::Resume);
                    e.sync();
                    assert!(e.sh().playing && e.pos() >= 1.49);
                }
                2 => {
                    e.cmd(Cmd::Logout);
                    assert!(e.current_buf.is_none() && e.cued.is_none());
                    assert!(e.sh().audio.upgrade().is_none());
                }
                _ => {
                    e.queue.push_back(test_song(2));
                    e.cmd(Cmd::Next);
                    assert!(e.cued.is_none());
                    assert_eq!(e.current.as_ref().unwrap().id, "2");
                }
            }
        }
    }

    #[test]
    fn system_pause_during_loading_survives_the_first_audio_packet() {
        let mut engine = test_engine();
        attach_mixer(&mut engine);
        engine.current = Some(test_song(1));
        engine.paused = false;
        engine.sh().loading = true;
        engine.cmd(Cmd::Pause);
        engine.cmd(Cmd::Pause);
        let mut frame = vec![0u8; 417];
        frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0]);
        let buf = Buf::completed_bytes(frame.repeat(160));
        engine.play_loaded((buf.clone(), Decoder::new(buf.reader()).unwrap()));
        engine.sync();
        assert!(!engine.sh().playing);
        assert!(engine.loaded && engine.paused && engine.sink().unwrap().is_paused());
        engine.cmd(Cmd::Resume);
        engine.cmd(Cmd::Resume);
        engine.sync();
        assert!(engine.sh().playing);
        engine.cmd(Cmd::Volume(f32::NAN));
        assert_eq!(engine.volume, 0.6);
    }

    #[test]
    fn shutdown_stops_both_sinks_and_rejects_late_commands() {
        let (tx, rx) = mpsc::channel();
        let mut engine = Engine::new(tx.clone(), Default::default(), Default::default(), Arc::new(|| panic!("unexpected update")), Default::default());
        let (input, _mixer) = rodio::dynamic_mixer::mixer::<f32>(2, 48000);
        let outgoing = rodio::source::Zero::<f32>::new(2, 48000);
        let output = PlaybackOutput::Mixer(input);
        let main = output.connect(&outgoing).unwrap();
        let next = output.connect(&outgoing).unwrap();
        main.append(outgoing);
        next.append(rodio::source::Zero::<f32>::new(2, 48000));
        engine.audio = Some((output, main));
        engine.loaded = true;
        engine.paused = false;
        engine.current = Some(test_song(1));
        let buffer = Buf::completed_bytes(Vec::new());
        engine.overlap = Some(Overlap {
            after: None, track_id: "2".into(), standby: None, sink: next, control: Default::default(), health: Default::default(),
            tempo: None, outgoing: None, cue: 0.0, buffer: buffer.clone(),
            duration: Duration::from_secs(8), media_seconds: 30.0, rendered: true,
        });
        engine.sync();
        let player = Player {
            tx, shared: engine.shared.clone(), likes: engine.likes.clone(),
            eq: engine.eq.clone(), selection: Default::default(),
        };
        assert!(player.state().playing);
        player.shutdown();
        player.send(Cmd::Resume);
        engine.run(rx);
        assert!(player.tx.send(Msg::Cmd(Cmd::Resume)).is_err());
        let state = player.state();
        assert!(!state.playing && !state.loading && state.position == 0.0);
        assert_eq!(Arc::strong_count(&buffer), 1);
    }

    #[test]
    fn offline_file_starts_seeks_and_changes_speed_without_login() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tone.wav");
        let mut audio = b"RIFF".to_vec();
        audio.extend(192036u32.to_le_bytes());
        audio.extend(b"WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00");
        audio.extend(48000u32.to_le_bytes());
        audio.extend(96000u32.to_le_bytes());
        audio.extend(b"\x02\x00\x10\x00data");
        audio.extend(192000u32.to_le_bytes());
        audio.resize(192044, 0);
        std::fs::write(&path, audio).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut e = Engine::new(tx, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
        attach_mixer(&mut e);
        let mut t = test_song(1);
        t.local = Some(Arc::new(path));
        e.cmd(Cmd::PlayList {
            source: Source::List { kind: ListKind::Tracks, id: "local".into(), title: "Local".into() },
            tracks: vec![t].into(), start: 0, selected: true, after: After::Loop,
        });
        for _ in 0..4 {
            e.handle(rx.recv_timeout(Duration::from_secs(5)).unwrap());
            if e.loaded {break}
        }
        assert!(e.loaded && e.api.is_none() && e.listen.is_none());
        assert!((e.sh().duration-2.0).abs()<0.001);
        e.cmd(Cmd::Pause);
        e.cmd(Cmd::Pause);
        assert!(e.paused && e.sink().unwrap().is_paused());
        for (id, seconds) in [("2", 1.3), ("1", -0.5), ("1", 10.0), ("1", f32::NAN)] {
            e.cmd(Cmd::SeekTrack { id: id.into(), seconds });
            assert!(e.pos() < 0.3);
        }
        assert_eq!(e.sh().completed_seeks, 0);
        e.cmd(Cmd::SeekTrack { id: "1".into(), seconds: 0.8 });
        assert!((e.pos()-0.8).abs()<0.03);
        assert_eq!(e.sh().completed_seeks, 1);
        assert!((e.sh().position - 0.8).abs() < 0.03);
        e.cmd(Cmd::Resume);
        e.cmd(Cmd::Resume);
        assert!(!e.paused && !e.sink().unwrap().is_paused());
        e.cmd(Cmd::Speed(1.25));
        assert!((e.pos()-0.8).abs()<0.15);
        assert_eq!(e.health.speed,1.25);
        e.sync();
        assert_eq!(e.sh().speed,1.25);
        e.cmd(Cmd::Speed(f32::NAN));
        assert_eq!(e.speed,1.25);
        e.cmd(Cmd::Speed(1.0));
        assert_eq!(e.health.speed,1.0);
    }

    #[test]
    fn local_tracks_in_the_wave_queue_stay_on_device() {
        let mut engine = test_engine();
        engine.api = Some(Api::new(""));
        engine.session = "fixture".into();
        let track = Track::on_device("library/test.mp3".into(), "Test".into(), "Artist".into());
        engine.current = Some(track.clone());
        assert!(engine.rotor_queue().is_empty());
        engine.feedback("skip", Some(&track), Some(1.0));
        assert!(engine.deferred.is_empty());
        engine.begin_listen(&track, false);
        assert!(engine.listen.is_none());
        let next = test_song(7);
        engine.current = Some(next.clone());
        assert_eq!(engine.rotor_queue(), [next.full_id()]);
        engine.feedback("skip", Some(&next), Some(1.0));
        assert_eq!(engine.deferred.len(), 1);
        engine.deferred.clear();
    }

    pub(super) fn test_engine() -> Engine {
        Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default())
    }

    pub(super) fn test_song(id: u32) -> Track {
        crate::api::parse_track(&serde_json::json!({"id":id,"title":"Песня","artists":[{"id":id,"name":"Артист"}]})).unwrap()
    }

    #[test]
    fn wrapped_downloads_restart_at_the_selected_song_on_each_lap() {
        for repeat in [false, true] {
            let mut e = test_engine();
            e.rules.stop_at_end = repeat;
            if repeat {
                e.cmd(Cmd::Repeat(Repeat::All));
            }
            e.cmd(Cmd::PlayDownloads { tracks: (1..=7).map(test_song).collect(), start: 3 });
            for expected in [4, 5, 6, 7, 1, 2, 3].into_iter().cycle().take(21) {
                assert_eq!(e.current.as_ref().unwrap().id, expected.to_string());
                e.advance(End::Finished);
            }
        }
    }

    #[test]
    fn wrapped_downloads_restore_the_tail_after_a_manual_track_and_shuffle() {
        let mut e = test_engine();
        e.cmd(Cmd::Repeat(Repeat::All));
        e.cmd(Cmd::PlayDownloads { tracks: (1..=260).map(test_song).collect(), start: 179 });
        e.cmd(Cmd::Enqueue { track: test_song(300), next: true });
        e.cmd(Cmd::Enqueue { track: test_song(301), next: false });
        e.cmd(Cmd::Shuffle(true));
        e.advance(End::Skip);
        assert_eq!(e.current.as_ref().unwrap().id, "300");
        e.rules.blocked.insert("210".into(), "Артист".into());
        e.cmd(Cmd::Shuffle(false));
        for expected in (181..=260).chain(1..=179).filter(|i| *i != 210).chain([301, 180]) {
            e.advance(End::Finished);
            assert_eq!(e.current.as_ref().unwrap().id, expected.to_string());
        }
    }

    #[test]
    fn shuffled_repeat_avoids_the_last_playable_song_at_the_boundary() {
        let mut e = test_engine();
        e.rules.blocked.insert("2".into(), "Артист".into());
        e.cmd(Cmd::Repeat(Repeat::All));
        e.cmd(Cmd::Shuffle(true));
        e.cmd(Cmd::PlayDownloads { tracks: (1..=3).map(test_song).collect(), start: 2 });
        for expected in [3, 1].into_iter().cycle().take(40) {
            assert_eq!(e.current.as_ref().unwrap().id, expected.to_string());
            e.advance(End::Finished);
        }
    }

    #[test]
    fn single_song_and_stopped_lists_still_restart() {
        let mut e = test_engine();
        e.cmd(Cmd::PlayDownloads { tracks: (1..=4).map(test_song).collect(), start: 3 });
        e.advance(End::Finished);
        assert!(e.current.is_none() && e.paused);
        e.resume();
        assert_eq!(e.current.as_ref().unwrap().id, "1");
        e.cmd(Cmd::Repeat(Repeat::All));
        e.cmd(Cmd::Shuffle(true));
        e.cmd(Cmd::PlayDownloads { tracks: [test_song(5)].into_iter().collect(), start: 0 });
        for _ in 0..5 {
            e.advance(End::Finished);
            assert_eq!(e.current.as_ref().unwrap().id, "5");
        }
    }

    #[test]
    fn rapid_transport_toggles_apply_in_order_and_keep_the_requested_prefetch() {
        let mut e = test_engine();
        e.cmd(Cmd::PlayList {
            source: Source::List { kind: ListKind::Artist, id: "artist".into(), title: "Artist".into() },
            tracks: (1..=192).map(test_song).collect(), start: 0, selected: true, after: After::Loop,
        });
        e.cmd(Cmd::Enqueue { track: test_song(200), next: true });
        let mut frame = vec![0u8; 417];
        frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0]);
        let buf = Buf::completed_bytes(frame.repeat(32));
        let decoder = Decoder::new(buf.reader()).unwrap();
        e.prefetch = Some(("200".into(), (buf, decoder)));
        for i in 1..=12 {
            e.handle(Msg::Cmd(Cmd::CycleRepeat));
            e.handle(Msg::Cmd(Cmd::ToggleShuffle));
            assert_eq!(e.repeat, [Repeat::Off, Repeat::All, Repeat::One][i % 3]);
            assert_eq!(e.shuffle, i % 2 == 1);
            let order = (e.queue.clone(), e.tail_indices.clone());
            e.handle(Msg::Cmd(Cmd::Shuffle(e.shuffle)));
            assert_eq!(order, (e.queue.clone(), e.tail_indices.clone()));
            assert_eq!(e.queue.front().unwrap().id, "200");
        }
        e.tick();
        assert_eq!(e.prefetch.as_ref().unwrap().0, "200");
        assert_eq!(e.queue[1].id, "2");
        assert_eq!(e.tail_indices.back(), Some(&191));
    }

    #[test]
    fn shuffle_preserves_manual_requests_and_restores_remaining_order() {
        let mut e = test_engine();
        e.cmd(Cmd::PlayList {
            source: Source::List { kind: ListKind::Artist, id: "artist".into(), title: "Artist".into() },
            tracks: (1..=7).map(test_song).collect(), start: 1, selected: true, after: After::Loop,
        });
        e.cmd(Cmd::Enqueue { track: test_song(8), next: true });
        e.cmd(Cmd::Enqueue { track: test_song(9), next: false });
        e.cmd(Cmd::Shuffle(true));
        assert_eq!(e.queue.front().unwrap().id, "8");
        assert_eq!(e.queue.back().unwrap().id, "9");
        e.advance(End::Finished);
        e.rules.blocked.insert("5".into(), "Артист".into());
        e.cmd(Cmd::Shuffle(false));
        assert_eq!(e.queue.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["3", "4", "6", "7", "9"]);
    }

    #[test]
    fn upcoming_click_follows_a_queue_slot_and_ignores_removed_or_unrelated_rows() {
        for step in 0..7 {
            let mut e = test_engine();
            e.cmd(Cmd::PlayList {
                source: Source::List { kind: ListKind::Playlist, id: "5".into(), title: String::new() },
                tracks: [1, 2, 3, 4, 3, 6].map(test_song).to_vec().into(),
                start: 0,
                selected: true,
                after: After::Wave(Source::Wave),
            });
            e.sync();
            let shown = e.sh().clone();
            let row = match step {
                0 => 1,
                1 => { e.advance(End::Finished); 1 }
                2 => { e.cmd(Cmd::Enqueue { track: test_song(8), next: true }); 1 }
                3 => { e.queue.remove(1); 1 }
                4 => { e.source = Source::Wave; 1 }
                5 => { e.advance(End::Finished); 0 }
                _ => { e.advance(End::Finished); 3 }
            };
            let before = e.gen;
            e.cmd(Cmd::JumpUpcoming { row, tracks: shown.upcoming, source: shown.source });
            let expected = [2, 2, 2, 0, 0, 1, 4][step];
            assert_eq!(e.current.as_ref().unwrap().queue_index, Some(expected));
            assert_eq!(e.gen == before, matches!(step, 3..=5));
            if expected == 2 { assert_eq!(e.queue.front().unwrap().id, "4"); }
        }
    }

    #[test]
    fn unchanged_queue_reuses_snapshot_but_metadata_changes_invalidate_it() {
        let mut e = test_engine();
        e.queue.push_back(test_song(1));
        e.sync();
        let first = e.sh().upcoming.clone();
        e.sync();
        assert!(Arc::ptr_eq(&first, &e.sh().upcoming));
        e.queue[0].title.push('!');
        e.sync();
        assert!(!Arc::ptr_eq(&first, &e.sh().upcoming));
    }

    #[test]
    fn back_then_forward_replays_the_same_song_despite_daily_filter() {
        let mut e = test_engine();
        e.history.push(test_song(1));
        e.current = Some(test_song(2));
        e.wave_history.record("2", crate::config::now_secs()).unwrap();
        e.queue.push_back(test_song(3));
        e.cmd(Cmd::Prev);
        assert_eq!(e.current.as_ref().unwrap().id, "1");
        e.cmd(Cmd::Next);
        assert_eq!(e.current.as_ref().unwrap().id, "2");
    }

    #[test]
    fn later_playback_requests_supersede_pending_artist_loads() {
        let player = Player {
            tx: mpsc::channel().0, shared: Default::default(), likes: Default::default(),
            eq: Default::default(), selection: Default::default(),
        };
        let first = player.select();
        let second = player.select();
        assert!(!player.selected(first));
        player.send(Cmd::Volume(0.5));
        assert!(player.selected(second));
        player.send(Cmd::TrackWave(test_song(7)));
        assert!(!player.selected(second));
        let next = player.select();
        player.send(Cmd::Logout);
        assert!(!player.selected(next));
    }

    #[test]
    fn download_queue_uses_the_visible_order_after_the_view_is_gone() {
        let mut engine = test_engine();
        let source: Arc<[Track]> = (1..=4096).map(test_song).collect();
        let order: Arc<[usize]> = (0..4096).rev().filter(|i| i % 2 == 0).collect();
        let selected = TrackSequence::ordered(source.clone(), order.clone());
        engine.cmd(Cmd::PlayDownloads { tracks: selected, start: 5 });
        assert!(Arc::ptr_eq(&engine.list.as_ref().unwrap().all.source, &source));
        assert_eq!(engine.current.as_ref().unwrap().id, source[order[5]].id);
        assert!(engine.queue.len() < 200);
        assert_eq!(engine.queue.front().unwrap().id, source[order[6]].id);
        engine.cmd(Cmd::Jump(160));
        assert_eq!(engine.current.as_ref().unwrap().id, source[order[166]].id);
        engine.cmd(Cmd::Shuffle(true));
        engine.cmd(Cmd::Shuffle(false));
        assert_eq!(engine.queue.front().unwrap().id, source[order[167]].id);
        let small = TrackSequence::ordered(source.clone(), Arc::from([211, 57, 3002]));
        engine.cmd(Cmd::PlayDownloads { tracks: small, start: 0 });
        assert_eq!(engine.current.as_ref().unwrap().id, source[211].id);
        assert_eq!(engine.list.as_ref().unwrap().all.source.len(), 3);
        assert_eq!(engine.queue.front().unwrap().id, source[57].id);
        engine.advance(End::Finished);
        assert_eq!(engine.current.as_ref().unwrap().id, source[57].id);
        assert_eq!(engine.queue.front().unwrap().id, source[3002].id);
    }

    #[test]
    fn likes_queue_continues_beyond_the_eight_preview_rows() {
        let mut e = test_engine();
        let tracks: Arc<[Track]> = (1..=15).map(test_song).collect();
        e.cmd(Cmd::PlayList {
            source: Source::List { kind: ListKind::Likes, id: "likes".into(), title: "Мне нравится".into() },
            tracks:tracks.clone(), start:7, selected:true, after:After::Wave(Source::Wave),
        });
        assert!(Arc::ptr_eq(&tracks, &e.list.as_ref().unwrap().all.source));
        assert_eq!(e.current.as_ref().unwrap().id, "8");
        e.advance(End::Finished);
        assert_eq!(e.current.as_ref().unwrap().id, "9");
        assert_eq!(e.queue.back().unwrap().id, "15");
    }

    #[test]
    fn only_a_valid_selection_releases_a_paused_song() {
        let mut e = test_engine();
        let launch = |start, selected| Cmd::PlayList {
            source: Source::List { kind: ListKind::Album, id: "1".into(), title: "Тест".into() },
            tracks: vec![test_song(3)].into(),
            start,
            selected,
            after: After::Wave(Source::Wave),
        };
        e.current = Some(test_song(1));
        e.paused = true;
        e.queue.push_back(test_song(2));
        e.rules.blocked.insert("3".into(), "Артист".into());
        let generation = e.gen;
        for cmd in [launch(0, false), launch(10, true)] {
            e.cmd(cmd);
            assert!(e.paused);
            assert_eq!(e.current.as_ref().unwrap().id, "1");
            assert_eq!(e.queue[0].id, "2");
            assert_eq!(e.gen, generation);
        }
        e.cmd(launch(0, true));
        assert_eq!(e.current.as_ref().unwrap().id, "3");
        assert!(!e.paused);
        e.cmd(Cmd::Pause);
        e.cmd(Cmd::TrackWave(test_song(8)));
        assert_eq!(e.current.as_ref().unwrap().id, "8");
        assert!(!e.paused);
    }

    #[test]
    fn retry_restarts_failed_track_only_once() {
        let mut e = test_engine();
        e.current = Some(test_song(3));
        e.errors_in_row = 4;
        e.on_load_error("offline".into());
        let generation = e.gen;
        assert!(e.paused && !e.sh().loading);
        e.cmd(Cmd::PlayPause);
        assert!(!e.paused && e.sh().loading);
        assert_eq!(e.gen, generation + 1);
        e.resume();
        assert_eq!(e.gen, generation + 1);
    }

    #[test]
    fn studio_render_window_tracks_processing_cost_and_bounds_slow_outliers() {
        let mut clock = StudioTiming::default();
        assert!(clock.lead(220.0, 24) > 116.0 + 24.0);
        clock.observe(24, Duration::from_secs(42));
        assert_eq!(clock.lead(220.0, 24), 105.0);
        clock.observe(24, Duration::from_secs(116));
        assert!(clock.lead(220.0, 24) >= 116.0 + 24.0);
        assert!(clock.lead(220.0, 9) < clock.lead(220.0, 24));
        clock.observe(24, Duration::from_secs(900));
        assert_eq!(clock.lead(220.0, 24), 180.0);
        assert_eq!(clock.lead(600.0, 24), 240.0);
    }

    #[test]
    fn repeat_one_releases_pending_studio_work() {
        let mut e = test_engine();
        let life = Arc::new(PlaybackClock::default());
        e.mix_probe = Some(MixProbe {
            gen: e.gen, next: "2".into(), seconds: 12, advanced: true, clock: life.clone(),
            started: Instant::now(), pending: Some(mpsc::channel().1), prepared: None,
        });
        e.horizon = Some(Horizon {
            next: "2".into(), after: "3".into(), revision: e.prefetch_revision,
            audio: mpsc::channel().1, loaded: None, following: Default::default(), _request: Default::default(),
        });
        e.cmd(Cmd::Repeat(Repeat::All));
        assert!(e.mix_probe.is_some() && e.horizon.is_some());
        e.cmd(Cmd::Repeat(Repeat::One));
        assert_eq!(Arc::strong_count(&life), 1);
        assert!(e.mix_probe.is_none() && e.horizon.is_none());
    }

    #[test]
    fn studio_lookahead_respects_the_shared_playlist_and_both_prefetch_limits() {
        let mut e = test_engine();
        let tracks: Arc<[Track]> = (1..=4).map(test_song).collect();
        e.cmd(Cmd::PlayList {
            source: Source::List { kind: ListKind::Artist, id: "artist".into(), title: "Artist".into() },
            tracks: tracks.clone(), start: 0, selected: true, after: After::Loop,
        });
        assert!(Arc::ptr_eq(&tracks, &e.list.as_ref().unwrap().all.source));
        e.cmd(Cmd::Resume);
        assert!(e.can_plan_pair());
        e.cmd(Cmd::PlayPause);
        assert!(!e.can_plan_pair());
        e.cmd(Cmd::Resume);
        assert!(e.can_plan_pair());
        for id in ["2", "3"] {
            e.prefetch_failure = Some((id.into(), Instant::now(), 3));
            assert!(!e.can_plan_pair());
            e.prefetch_failure = None;
            e.rules.blocked.insert(id.into(), "Артист".into());
            assert!(!e.can_plan_pair());
            e.rules.blocked.clear();
        }
        e.horizon = Some(Horizon {
            next: "2".into(), after: "3".into(), revision: e.prefetch_revision,
            audio: mpsc::channel().1, loaded: None, following: Default::default(), _request: Default::default(),
        });
        e.cmd(Cmd::Enqueue { track: test_song(8), next: true });
        e.plan_ahead();
        assert!(e.horizon.is_none());
        assert_eq!(e.queue.front().unwrap().id,"8");
        assert_eq!(tracks[1].id,"2");
        e.queue[1] = test_song(8);
        assert!(!e.can_plan_pair());
    }

    #[test]
    fn prefetch_obeys_pause_blocks_and_retry_budget() {
        let mut e = test_engine();
        let t = test_song(1);
        e.paused = true;
        assert!(!e.can_prefetch(&t));
        e.paused = false;
        e.rules.blocked.insert("1".into(), "Артист".into());
        assert!(!e.can_prefetch(&t));
        e.rules.blocked.clear();
        e.queue.push_back(t.clone());
        for attempt in 1..=3 {
            assert!(e.can_prefetch(&t));
            e.prefetching = Some(t.id.clone());
            e.handle(Msg::Prefetch { id:t.id.clone(), revision:e.prefetch_revision, res:Err("offline".into()) });
            assert!(!e.can_prefetch(&t));
            let (_, deadline, count) = e.prefetch_failure.as_mut().unwrap();
            assert_eq!(*count, attempt);
            *deadline = Instant::now();
        }
        assert!(!e.can_prefetch(&t));
        assert!(e.can_prefetch(&test_song(2)));
    }


    #[test]
    fn logout_erases_the_identity_and_transport_state_before_the_next_tick() {
        let mut engine = test_engine();
        {
            let mut s = engine.sh();
            s.uid = "42".into();
            s.login = "previous".into();
            s.has_plus = true;
            s.track = Some(test_song(1));
            s.upcoming = vec![test_song(2)].into();
            s.playing = true;
            s.loading = true;
            s.duration = 360.0;
            s.position = 45.0;
            s.error = Some(("previous".into(), Instant::now()));
            s.mix_transition = "mix".into();
        }
        engine.cmd(Cmd::Logout);
        for _ in 0..2 {
            {
                let s = engine.sh();
                assert!(s.uid.is_empty() && s.login.is_empty() && !s.has_plus);
                assert!(s.track.is_none() && s.upcoming.is_empty());
                assert!(!s.playing && !s.loading);
                assert_eq!((s.duration, s.position), (0.0, 0.0));
                assert!(s.error.is_none());
                assert!(s.mix_transition.is_empty());
            }
            engine.sync();
        }
    }

    #[test]
    fn like_failure_rolls_back_and_previous_login_cannot_mutate_new_account() {
        let mut e = test_engine();
        let session = e.account_generation;
        e.pending_likes.insert("1".into(), PendingLike { initial: false, feedback: None });
        e.set_liked("1", true);
        e.handle(Msg::LikeSaved { session, track:test_song(1), liked:true, result:Err("offline".into()) });
        assert!(!e.likes.lock().unwrap().contains("1"));
        assert!(e.sh().like_notice.is_none());
        e.pending_likes.insert("2".into(), PendingLike { initial: true, feedback: None });
        e.handle(Msg::LikeSaved { session, track:test_song(2), liked:false, result:Ok(()) });
        e.handle(Msg::Likes(session, Ok(["2".into(), "3".into()].into())));
        assert_eq!(**e.likes.lock().unwrap(), HashSet::from(["3".into()]));
        e.cmd(Cmd::Logout);
        e.handle(Msg::Likes(session, Ok(["1".into()].into())));
        e.handle(Msg::LikeSaved { session, track:test_song(4), liked:false, result:Err("offline".into()) });
        assert!(e.likes.lock().unwrap().is_empty());
        assert!(e.sh().like_notice.is_none());
    }

    #[test]
    fn manual_queue_ends_without_fetching_another_wave() {
        let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
        let track = |id| crate::api::parse_track(&serde_json::json!({"id":id, "title":"Песня"})).unwrap();
        engine.queue.push_back(track(3));
        engine.cmd(Cmd::Enqueue { track: track(2), next: true });
        engine.resume();
        assert_eq!(engine.current.as_ref().unwrap().id, "2");
        assert!(matches!(engine.source, Source::List { .. }));
        engine.advance(End::Finished);
        assert!(engine.paused && engine.current.is_none() && engine.queue.is_empty() && !engine.sh().loading);
    }

    #[test]
    fn search_track_starts_a_track_wave_instead_of_the_search_results() {
        let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
        let track = |id| crate::api::parse_track(&serde_json::json!({"id":id,"title":"Песня"})).unwrap();
        engine.queue.push_back(track(99));
        engine.cmd(Cmd::TrackWave(track(2)));
        assert_eq!(engine.current.as_ref().unwrap().id, "2");
        assert_eq!(engine.source.station(), Some("track:2"));
        assert!(engine.list.is_none() && engine.queue.is_empty());
        engine.on_batch(
            Batch {
                tracks: vec![track(7), track(8)],
                batch_id: "recommendations".into(),
                unavailable_tail: None,
                session: "track-session".into(),
                liked: Vec::new(),
                seeds: None,
            },
            false,
        );
        assert_eq!(engine.current.as_ref().unwrap().id, "2");
        engine.advance(End::Finished);
        assert_eq!(engine.current.as_ref().unwrap().id, "7");
        assert_eq!(engine.source.station(), Some("track:2"));
        assert!(engine.list.is_none());
        engine.advance(End::Skip);
        assert_eq!(engine.current.as_ref().unwrap().id, "8");
    }

    #[test]
    fn artist_queue_continues_from_fifth_to_sixth_and_seventh_tracks() {
        let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
        let tracks = (1..=7).map(|id| crate::api::parse_track(&serde_json::json!({"id":id,"title":"Песня"})).unwrap()).collect();
        engine.cmd(Cmd::PlayList {
            source: Source::List { kind: ListKind::Artist, id: "artist".into(), title: "Artist".into() },
            tracks, start: 4, selected: true, after: After::Loop,
        });
        assert_eq!(engine.current.as_ref().unwrap().id, "5");
        engine.advance(End::Finished);
        assert_eq!(engine.current.as_ref().unwrap().id, "6");
        engine.advance(End::Skip);
        assert_eq!(engine.current.as_ref().unwrap().id, "7");
        assert!(matches!(engine.source, Source::List { kind: ListKind::Artist, .. }));
    }

    #[test]
    fn album_starts_at_selected_row_and_honors_explicit_repeat() {
        let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
        let tracks = (1..=3).map(|id| crate::api::parse_track(&serde_json::json!({"id":id,"title":"Песня"})).unwrap()).collect();
        engine.cmd(Cmd::PlayList { source:Source::List { kind:ListKind::Album, id:"a".into(), title:"A".into() },
            tracks, start:1, selected:true, after:After::Wave(Source::Wave) });
        assert_eq!(engine.current.as_ref().unwrap().id, "2");
        engine.advance(End::Finished);
        assert_eq!(engine.current.as_ref().unwrap().id, "3");
        engine.advance(End::Finished);
        assert!(engine.current.is_none() && engine.paused && !engine.sh().loading);
        engine.cmd(Cmd::Repeat(Repeat::All));
        engine.resume();
        assert_eq!(engine.current.as_ref().unwrap().id, "1");
    }

    #[test]
    fn unavailable_wave_rows_advance_the_cursor_without_becoming_plays() {
        let mut e = test_engine();
        e.current = Some(test_song(7));
        let mut batch = wave_batch(&[7]);
        batch.unavailable_tail = Some("8:9".into());
        e.on_batch(batch, false);
        assert_eq!(e.rotor_queue(), ["7", "8:9"]);
        assert!(e.queue.is_empty() && e.deferred.is_empty() && e.history.is_empty());
        e.on_batch(wave_batch(&[7]), false);
        assert_eq!(e.rotor_queue(), ["7"]);
        e.on_batch(wave_batch(&[9, 10]), false);
        assert_eq!(e.rotor_queue(), ["7"]);
        assert_eq!(e.queue.front().unwrap().id, "9");
        assert!(e.filtered_cursor.is_none());
    }

    #[test]
    fn wave_batch_does_not_copy_unchanged_likes_and_keeps_the_first_allowed_recording() {
        let mut engine = test_engine();
        let (mut player, _) = Player::recording();
        player.likes = engine.likes.clone();
        engine.current = Some(test_song(1));
        engine.queue.push_back(test_song(2));
        engine.merge_likes(vec!["3".into(), "9".into()]);
        engine.removed_likes.insert("21".into());
        engine.pending_likes.insert(
            "22".into(),
            PendingLike {
                initial: false,
                feedback: None,
            },
        );
        let snapshot = player.liked_ids();
        let revision = engine.sh().likes_revision;
        let mut batch = wave_batch(&[2, 1, 3, 3, 3, 12, 4]);
        batch.tracks[2].version = "SpEd - Up".to_string();
        batch.tracks[3].version = "Original".to_string();
        batch.tracks[5].version = "КОНЦЕРТНАЯ".to_string();
        batch.liked = ["3", "9", "21", "22", "9"].map(str::to_owned).into();
        engine.on_batch(batch, false);
        assert!(Arc::ptr_eq(&snapshot, &player.liked_ids()));
        assert_eq!(engine.sh().likes_revision, revision);
        assert_eq!(
            engine
                .queue
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            ["2", "3", "4"]
        );
        assert_eq!(engine.queue[1].version, "Original");
        engine.merge_likes(["3", "21", "5", "22", "6", "6"].map(str::to_owned).into());
        let next = player.liked_ids();
        assert_eq!(next.len(), 4);
        assert!(next.contains("5") && next.contains("6"));
        assert!(!next.contains("21") && !next.contains("22"));
        assert_eq!(snapshot.len(), 2);
        assert_eq!(engine.sh().likes_revision, revision + 1);
    }

    #[test]
    fn wave_filters_duplicates_before_playback_and_bounds_empty_batches() {
        let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
        engine.wave_history.record("7", crate::config::now_secs()).unwrap();
        let batch = |ids: &[i32]| Batch {
            tracks: ids.iter().map(|id| crate::api::parse_track(&serde_json::json!({"id":id,"title":"Песня"})).unwrap()).collect(),
            batch_id: String::new(), liked:Vec::new(), session:String::new(), seeds:None,
            unavailable_tail: None,
        };
        engine.on_batch(batch(&[7,8,8]), false);
        assert_eq!(engine.current.as_ref().unwrap().id, "8");
        assert!(engine.queue.is_empty());
        for _ in 0..4 { engine.on_batch(batch(&[7]), false); }
        assert_eq!(engine.filtered_cursor.as_deref(), Some("7"));
        engine.advance(End::Finished);
        assert!(engine.current.is_none() && engine.paused && !engine.sh().loading);
    }

    #[test]
    fn renaming_the_active_shared_wave_preserves_playback_and_rejects_old_room_changes() {
        let mut e = test_engine();
        let seeds = vec!["station:room".to_owned()];
        e.set_source(Source::SharedWave { id: "pair".into(), title: "A".into(), seeds: seeds.clone() });
        e.current = Some(test_song(1));
        e.queue.push_back(test_song(2));
        e.session = "live".into();
        e.paused = false;
        let gen = e.gen;
        e.cmd(Cmd::WaveRoomTitle { id: "pair".into(), title: "B".into() });
        e.cmd(Cmd::WaveRoomTitle { id: "old".into(), title: "C".into() });
        e.cmd(Cmd::WaveRoomLeft("old".into()));
        assert_eq!(e.source, Source::SharedWave { id: "pair".into(), title: "B".into(), seeds });
        assert_eq!(e.sh().source, e.source);
        assert_eq!(e.gen, gen);
        assert!(!e.paused);
        assert_eq!(e.session, "live");
        assert_eq!(e.current.as_ref().unwrap().id, "1");
        assert_eq!(e.queue[0].id, "2");
        e.cmd(Cmd::WaveRoomLeft("pair".into()));
        assert!(e.paused && e.current.is_none() && e.queue.is_empty());
    }

    #[test]
    fn shared_wave_tracks_do_not_enter_personal_queue_history() {
        let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
        let track = crate::api::parse_track(&serde_json::json!({"id":1,"title":"fixture"})).unwrap();
        engine.set_source(Source::SharedWave {
            id: "room".into(),
            seeds: vec![WAVE.into(), "fixture:shared".into()],
            title: "Совместная".into(),
        });
        assert!(engine.source.private_wave());
        assert!(!engine.source.personal_wave());
        engine.current = Some(track.clone());
        engine.history.push(track);
        engine.start_wave(Source::Wave, false);
        assert!(engine.history.is_empty());
        assert!(engine.current.is_none());
        assert!(engine.rotor_queue().is_empty());
    }

    /// Сетевой тест: ссылка на поток → скачивание → декодирование (без токена — 30-сек превью).
    #[test]
    #[ignore]
    fn stream_and_decode() {
        let api = Api::new("");
        let url = api.stream_url("57703", &Load::default()).expect("stream url");
        let bytes = api.fetch_bytes(&url).expect("download");
        assert!(bytes.len() > 50_000);
        let dec = Decoder::new(Cursor::new(bytes)).expect("decode");
        let samples = dec.take(44100).count();
        assert!(samples > 1000);
    }
}

#[cfg(test)]
#[test]
fn explicit_filter_survives_repeat_and_previous() {
    let mut engine = Engine::new(mpsc::channel().0, Default::default(), Default::default(), Arc::new(|| {}), Default::default());
    let blocked = crate::api::parse_track(&serde_json::json!({"id":1,"title":"E","explicit":true})).unwrap();
    let allowed = crate::api::parse_track(&serde_json::json!({"id":2,"title":"A"})).unwrap();
    let previous = crate::api::ALLOW_EXPLICIT.swap(false, std::sync::atomic::Ordering::Relaxed);
    engine.list = Some(ListPlay { cursor: 0, deferred: VecDeque::new(), all: vec![blocked.clone(), allowed.clone()].into(), after: After::Loop });
    engine.repeat = Repeat::All;
    engine.play_from_queue();
    let repeated = engine.current.take().map(|t| t.id);
    engine.history = vec![allowed, blocked];
    engine.prev();
    let previous_track = engine.current.take().unwrap().id;
    let explicit = engine.list.as_ref().unwrap().all[0].clone();
    engine.list.as_mut().unwrap().all = vec![explicit.clone()].into();
    engine.list.as_mut().unwrap().after = After::Wave(Source::Wave);
    engine.repeat = Repeat::Off;
    engine.queue = VecDeque::from([explicit]);
    engine.play_from_queue();
    engine.set_allow_explicit(true);
    engine.cmd(Cmd::PlayPause);
    let resumed = engine.current.take().map(|t| t.id);
    // Список только из 18+ при выключенном фильтре не включается и не трогает текущий трек.
    crate::api::ALLOW_EXPLICIT.store(false, std::sync::atomic::Ordering::Relaxed);
    let kept = engine.list.as_ref().unwrap().all[0].clone();
    let mut blocked_selection = tests::test_engine();
    blocked_selection.current = Some(tests::test_song(4));
    blocked_selection.queue.push_back(tests::test_song(5));
    blocked_selection.paused = true;
    blocked_selection.cmd(Cmd::TrackWave(kept.clone()));
    blocked_selection.cmd(Cmd::Enqueue { track: kept.clone(), next: true });
    blocked_selection.cmd(Cmd::PlayList {
        source: Source::Wave,
        tracks: vec![kept.clone(), tests::test_song(6)].into(),
        start: 0,
        selected: true,
        after: After::Loop,
    });
    let mut other = kept.clone();
    other.id = "3".into();
    engine.current = Some(kept.clone());
    engine.cmd(Cmd::PlayList { source: Source::Wave, tracks: vec![other, kept].into(), start: 1, selected: true, after: After::Loop });
    let still = engine.current.as_ref().map(|t| t.id.clone());
    let told = engine.sh().error.is_some();
    crate::api::ALLOW_EXPLICIT.store(previous, std::sync::atomic::Ordering::Relaxed);
    assert!(blocked_selection.paused);
    assert_eq!(blocked_selection.current.as_ref().unwrap().id, "4");
    assert_eq!(blocked_selection.queue.len(), 1);
    assert_eq!(blocked_selection.queue[0].id, "5");
    assert_eq!(still.as_deref(), Some("1"));
    assert!(told);
    assert_eq!(resumed.as_deref(), Some("1"));
    assert_eq!(repeated.as_deref(), Some("2"));
    assert_eq!(previous_track, "2");
}

#[cfg(test)]
mod benchmark;
#[cfg(test)]
mod output_tests;
