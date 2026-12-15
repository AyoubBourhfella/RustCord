//! Ultra-lightweight native Music Player: streams YouTube search results,
//! videos, playlists, livestreams, and local audio files directly through
//! `yt-dlp` + `ffmpeg` PCM pipe -> `rodio`, using ~10 MB RAM instead of a
//! 1.1 GB Chromium browser tab.

use crate::audio::AudioPlayer;
use eframe::egui;
use rodio::Player as Sink;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::num::NonZero;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: u16 = 2;
/// 24 chunks * 4096 floats * 4 bytes = ~384 KB max buffered PCM.
const PCM_CHANNEL_CAP: usize = 24;
const PCM_CHUNK_FLOATS: usize = 4096;
const URL_CACHE_TTL: Duration = Duration::from_secs(3 * 3600);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Track {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub source_url: String,
    pub duration_secs: Option<u64>,
    pub is_local: bool,
    pub is_live: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LoopMode {
    #[default]
    Off,
    Queue,
    One,
}

impl LoopMode {
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::Queue,
            Self::Queue => Self::One,
            Self::One => Self::Off,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Loop: Off",
            Self::Queue => "Loop: Queue",
            Self::One => "Loop: Track",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MusicTab {
    #[default]
    Search,
    Queue,
    Saved,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UrlLoadMode {
    SearchOnly,
    QueueAll,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ToolsProvisionState {
    #[default]
    Idle,
    Downloading { label: String, percent: Option<u8> },
    Failed(String),
}

enum PendingMusicAction {
    Search { query: String, mode: UrlLoadMode },
    PlayIndex { idx: usize, start_at: Duration },
}

enum MusicEvent {
    SearchResults {
        mode: UrlLoadMode,
        res: Result<Vec<Track>, String>,
    },
    ResolvedUrl {
        gen: u64,
        stream_url: String,
        title: Option<String>,
        artist: Option<String>,
        duration: Option<u64>,
        is_live: bool,
    },
    UrlError {
        gen: u64,
        error: String,
    },
    StreamError {
        gen: u64,
        error: String,
    },
    ToolsProgress {
        label: String,
        percent: Option<u8>,
    },
    ToolsReady {
        yt_dlp: Option<PathBuf>,
        ffmpeg: Option<PathBuf>,
        error: Option<String>,
    },
}

/// Streaming f32 interleaved stereo 48 kHz PCM source fed by an `ffmpeg` pipe.
struct PcmStreamSource {
    rx: Receiver<Vec<f32>>,
    current: std::vec::IntoIter<f32>,
    stop: Arc<AtomicBool>,
    eof: Arc<AtomicBool>,
    channels: rodio::ChannelCount,
    rate: rodio::SampleRate,
}

impl Iterator for PcmStreamSource {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if self.stop.load(Ordering::Acquire) {
            return None;
        }
        loop {
            if let Some(s) = self.current.next() {
                return Some(s);
            }
            if self.stop.load(Ordering::Acquire) {
                return None;
            }
            match self.rx.try_recv() {
                Ok(block) => {
                    self.current = block.into_iter();
                }
                Err(TryRecvError::Empty) => {
                    if self.eof.load(Ordering::Acquire) {
                        return None;
                    }
                    // Yield a brief silent stereo slice so rodio's mixer thread never stalls.
                    self.current = vec![0.0; 512].into_iter();
                }
                Err(TryRecvError::Disconnected) => return None,
            }
        }
    }
}

impl rodio::Source for PcmStreamSource {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> rodio::ChannelCount {
        self.channels
    }

    fn sample_rate(&self) -> rodio::SampleRate {
        self.rate
    }

    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

pub struct MusicPlayer {
    pub popout_open: bool,
    pub popout_opened_frame: u64,
    pub tab: MusicTab,
    pub search_input: String,
    pub searching: bool,
    pub search_results: Vec<Track>,
    pub queue: Vec<Track>,
    pub current_index: Option<usize>,
    pub favorites: Vec<Track>,
    pub loop_mode: LoopMode,
    pub shuffle: bool,
    pub volume: f32,
    pub call_volume: f32,
    pub muted: bool,
    pub broadcast_to_call: bool,
    pub paused: bool,
    pub loading: bool,
    pub last_error: Option<String>,
    pub yt_dlp_path: Option<PathBuf>,
    pub ffmpeg_path: Option<PathBuf>,
    pub tools_state: ToolsProvisionState,
    config_dir: Option<PathBuf>,
    pending_action: Option<PendingMusicAction>,

    sink: Option<Sink>,
    active_child: Arc<Mutex<Option<Child>>>,
    stop_flag: Arc<AtomicBool>,
    eof_flag: Arc<AtomicBool>,
    broadcast_flag: Arc<AtomicBool>,
    paused_flag: Arc<AtomicBool>,
    play_gen: u64,
    next_gen: Arc<AtomicU64>,
    events_tx: mpsc::Sender<MusicEvent>,
    events_rx: mpsc::Receiver<MusicEvent>,
    url_cache: HashMap<String, (String, Instant)>,

    base_pos: Duration,
    started_at: Option<Instant>,
    seek_drag: Option<f32>,
}

impl Drop for MusicPlayer {
    fn drop(&mut self) {
        self.stop_playback_only();
    }
}

impl MusicPlayer {
    pub fn new(config_dir: Option<PathBuf>, initial_volume: f32) -> Self {
        let (events_tx, events_rx) = mpsc::channel();
        let favorites = load_favorites(config_dir.as_deref());
        Self {
            popout_open: false,
            popout_opened_frame: 0,
            tab: MusicTab::Search,
            search_input: String::new(),
            searching: false,
            search_results: Vec::new(),
            queue: Vec::new(),
            current_index: None,
            favorites,
            loop_mode: LoopMode::Off,
            shuffle: false,
            volume: initial_volume.clamp(0.0, 1.5),
            call_volume: 0.35,
            muted: false,
            broadcast_to_call: false,
            paused: false,
            loading: false,
            last_error: None,
            yt_dlp_path: find_tool("yt-dlp"),
            ffmpeg_path: find_tool("ffmpeg"),
            tools_state: ToolsProvisionState::Idle,
            config_dir,
            pending_action: None,
            sink: None,
            active_child: Arc::new(Mutex::new(None)),
            stop_flag: Arc::new(AtomicBool::new(false)),
            eof_flag: Arc::new(AtomicBool::new(false)),
            broadcast_flag: Arc::new(AtomicBool::new(false)),
            paused_flag: Arc::new(AtomicBool::new(false)),
            play_gen: 0,
            next_gen: Arc::new(AtomicU64::new(1)),
            events_tx,
            events_rx,
            url_cache: HashMap::new(),
            base_pos: Duration::ZERO,
            started_at: None,
            seek_drag: None,
        }
    }

    pub fn current_track(&self) -> Option<&Track> {
        self.current_index.and_then(|i| self.queue.get(i))
    }

    pub fn has_active_track(&self) -> bool {
        self.current_track().is_some()
    }

    pub fn is_playing(&self) -> bool {
        self.current_track().is_some() && !self.paused && !self.loading
    }

    pub fn elapsed(&self) -> Duration {
        let running = if !self.paused && !self.loading {
            self.started_at.map(|t| t.elapsed()).unwrap_or(Duration::ZERO)
        } else {
            Duration::ZERO
        };
        let total = self.base_pos + running;
        if let Some(dur) = self.current_track().and_then(|t| t.duration_secs) {
            total.min(Duration::from_secs(dur))
        } else {
            total
        }
    }

    pub fn seek_drag(&self) -> Option<f32> {
        self.seek_drag
    }

    pub fn set_seek_drag(&mut self, v: Option<f32>) {
        self.seek_drag = v;
    }

    fn effective_volume(&self) -> f32 {
        if self.muted { 0.0 } else { self.volume.clamp(0.0, 1.5) }
    }

    pub fn set_volume(&mut self, v: f32) {
        self.volume = v.clamp(0.0, 1.5);
        if self.muted && self.volume > 0.0 {
            self.muted = false;
        }
        if let Some(s) = &self.sink {
            s.set_volume(self.effective_volume());
        }
    }

    pub fn set_call_volume(&mut self, v: f32) {
        self.call_volume = v.clamp(0.0, 1.5);
        voice::set_music_call_volume(self.call_volume);
    }

    pub fn set_broadcast_to_call(&mut self, enabled: bool) {
        self.broadcast_to_call = enabled;
        self.broadcast_flag.store(enabled, Ordering::Release);
        voice::set_music_call_volume(self.call_volume);
        if !enabled {
            voice::clear_music_pcm();
        }
    }

    pub fn toggle_mute(&mut self) {
        self.muted = !self.muted;
        if let Some(s) = &self.sink {
            s.set_volume(self.effective_volume());
        }
    }

    pub fn toggle_pause(&mut self) {
        if self.current_track().is_none() {
            return;
        }
        if self.paused {
            self.paused = false;
            self.paused_flag.store(false, Ordering::Release);
            self.started_at = Some(Instant::now());
            if let Some(s) = &self.sink {
                s.play();
            }
        } else {
            self.base_pos = self.elapsed();
            self.started_at = None;
            self.paused = true;
            self.paused_flag.store(true, Ordering::Release);
            voice::clear_music_pcm();
            if let Some(s) = &self.sink {
                s.pause();
            }
        }
    }

    fn stop_playback_only(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        self.paused_flag.store(false, Ordering::Release);
        voice::clear_music_pcm();
        if let Some(s) = self.sink.take() {
            s.stop();
        }
        if let Ok(mut guard) = self.active_child.lock() {
            if let Some(mut child) = guard.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        self.loading = false;
        self.started_at = None;
    }

    /// Stop playback completely and clear the active track bar.
    pub fn stop(&mut self) {
        self.play_gen = self.next_gen.fetch_add(1, Ordering::Relaxed);
        self.stop_playback_only();
        self.current_index = None;
        self.paused = false;
        self.base_pos = Duration::ZERO;
        self.seek_drag = None;
    }

    pub fn toggle_favorite(&mut self, track: Track) {
        if let Some(pos) = self.favorites.iter().position(|f| f.id == track.id && f.source_url == track.source_url) {
            self.favorites.remove(pos);
        } else {
            self.favorites.insert(0, track);
        }
        save_favorites(self.config_dir.as_deref(), &self.favorites);
    }

    pub fn search_or_load(&mut self, raw: &str, ctx: egui::Context) {
        self.load_with_mode(raw, UrlLoadMode::SearchOnly, ctx);
    }

    pub fn start_portable_tools_download(&mut self, ctx: egui::Context) {
        self.yt_dlp_path = self.yt_dlp_path.take().filter(|p| p.is_file()).or_else(|| find_tool("yt-dlp"));
        self.ffmpeg_path = self.ffmpeg_path.take().filter(|p| p.is_file()).or_else(|| find_tool("ffmpeg"));
        let need_yt = self.yt_dlp_path.is_none();
        let need_ff = self.ffmpeg_path.is_none();
        if !need_yt && !need_ff {
            self.tools_state = ToolsProvisionState::Idle;
            return;
        }
        if matches!(self.tools_state, ToolsProvisionState::Downloading { .. }) {
            return;
        }
        #[cfg(not(windows))]
        {
            let _ = ctx;
            let msg = "Install yt-dlp and ffmpeg via your system package manager.".to_string();
            self.searching = false;
            self.loading = false;
            self.pending_action = None;
            self.tools_state = ToolsProvisionState::Failed(msg.clone());
            self.last_error = Some(msg);
            return;
        }
        #[cfg(windows)]
        {
            let tools_dir = portable_tools_dir();
            self.tools_state = ToolsProvisionState::Downloading {
                label: "Preparing portable YouTube tools…".into(),
                percent: Some(0),
            };
            let tx = self.events_tx.clone();
            std::thread::Builder::new()
                .name("rustcord-portable-tools".into())
                .spawn(move || {
                    let (yt_dlp, ffmpeg, error) = provision_windows_tools(&tools_dir, need_yt, need_ff, &tx, &ctx);
                    let _ = tx.send(MusicEvent::ToolsReady { yt_dlp, ffmpeg, error });
                    ctx.request_repaint();
                })
                .ok();
        }
    }

    pub fn load_with_mode(&mut self, raw: &str, mode: UrlLoadMode, ctx: egui::Context) {
        let query = raw.trim().to_string();
        if query.is_empty() {
            return;
        }
        let Some(yt_dlp) = self.yt_dlp_path.clone().filter(|p| p.is_file()).or_else(|| find_tool("yt-dlp")) else {
            self.last_error = None;
            if mode == UrlLoadMode::SearchOnly {
                self.tab = MusicTab::Search;
            }
            if cfg!(windows) {
                self.searching = true;
                self.pending_action = Some(PendingMusicAction::Search { query, mode });
                self.start_portable_tools_download(ctx);
            } else {
                self.last_error = Some("yt-dlp not found. Install yt-dlp via your package manager.".into());
            }
            return;
        };
        self.yt_dlp_path = Some(yt_dlp.clone());
        self.searching = true;
        self.last_error = None;
        if mode == UrlLoadMode::SearchOnly {
            self.tab = MusicTab::Search;
        }
        let tx = self.events_tx.clone();
        std::thread::Builder::new()
            .name("rustcord-music-search".into())
            .spawn(move || {
                let is_url = query.starts_with("http://") || query.starts_with("https://");
                let target = if is_url { query.clone() } else { format!("ytsearch12:{query}") };
                let res = run_yt_dlp_flat(&yt_dlp, &target);
                let _ = tx.send(MusicEvent::SearchResults { mode, res });
                ctx.request_repaint();
            })
            .ok();
    }

    pub fn enqueue_all(&mut self, tracks: Vec<Track>, play_first: bool, audio: &mut AudioPlayer, ctx: egui::Context) {
        if tracks.is_empty() {
            return;
        }
        let start_idx = self.queue.len();
        self.queue.extend(tracks);
        if play_first || self.current_index.is_none() {
            self.play_index(start_idx, Duration::ZERO, audio, ctx);
        }
    }

    pub fn add_local_files(&mut self, audio: &mut AudioPlayer, ctx: egui::Context) {
        let Some(files) = rfd::FileDialog::new()
            .set_title("Open Audio Files")
            .add_filter("Audio files", &["mp3", "wav", "ogg", "flac", "m4a", "aac", "opus", "webm"])
            .pick_files()
        else {
            return;
        };
        if files.is_empty() {
            return;
        }
        let start_idx = self.queue.len();
        for path in files {
            let name = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("Local Audio")
                .to_string();
            let src = path.to_string_lossy().to_string();
            self.queue.push(Track {
                id: src.clone(),
                title: name,
                artist: "Local File".into(),
                source_url: src,
                duration_secs: None,
                is_local: true,
                is_live: false,
            });
        }
        if self.current_index.is_none() {
            self.play_index(start_idx, Duration::ZERO, audio, ctx);
        }
    }

    pub fn play_now(&mut self, track: Track, audio: &mut AudioPlayer, ctx: egui::Context) {
        if let Some(idx) = self.queue.iter().position(|t| t.source_url == track.source_url && t.id == track.id) {
            self.play_index(idx, Duration::ZERO, audio, ctx);
        } else {
            let idx = self.current_index.map_or(self.queue.len(), |i| (i + 1).min(self.queue.len()));
            self.queue.insert(idx, track);
            self.play_index(idx, Duration::ZERO, audio, ctx);
        }
    }

    pub fn enqueue(&mut self, track: Track, audio: &mut AudioPlayer, ctx: egui::Context) {
        let empty = self.current_index.is_none();
        self.queue.push(track);
        if empty {
            self.play_index(self.queue.len() - 1, Duration::ZERO, audio, ctx);
        }
    }

    pub fn remove_from_queue(&mut self, idx: usize, audio: &mut AudioPlayer, ctx: egui::Context) {
        if idx >= self.queue.len() {
            return;
        }
        let was_current = self.current_index == Some(idx);
        self.queue.remove(idx);
        if self.queue.is_empty() {
            self.stop();
            return;
        }
        if was_current {
            let next = idx.min(self.queue.len() - 1);
            self.play_index(next, Duration::ZERO, audio, ctx);
        } else if let Some(cur) = self.current_index.as_mut() {
            if idx < *cur {
                *cur -= 1;
            }
        }
    }

    pub fn clear_queue(&mut self) {
        self.stop();
        self.queue.clear();
    }

    pub fn next(&mut self, audio: &mut AudioPlayer, ctx: egui::Context) {
        if self.queue.is_empty() {
            return;
        }
        let len = self.queue.len();
        let next_idx = if self.shuffle && len > 1 {
            let cur = self.current_index.unwrap_or(0);
            let mut pick = (rand::random::<usize>()) % len;
            if pick == cur {
                pick = (cur + 1) % len;
            }
            Some(pick)
        } else {
            match self.current_index {
                None => Some(0),
                Some(i) if i + 1 < len => Some(i + 1),
                Some(_) if self.loop_mode == LoopMode::Queue => Some(0),
                Some(_) => None,
            }
        };
        match next_idx {
            Some(i) => self.play_index(i, Duration::ZERO, audio, ctx),
            None => self.stop(),
        }
    }

    pub fn prev(&mut self, audio: &mut AudioPlayer, ctx: egui::Context) {
        if self.queue.is_empty() {
            return;
        }
        if self.elapsed() > Duration::from_secs(3) {
            if let Some(i) = self.current_index {
                self.play_index(i, Duration::ZERO, audio, ctx);
            }
            return;
        }
        let prev_idx = match self.current_index {
            Some(0) | None => {
                if self.loop_mode == LoopMode::Queue { self.queue.len() - 1 } else { 0 }
            }
            Some(i) => i - 1,
        };
        self.play_index(prev_idx, Duration::ZERO, audio, ctx);
    }

    pub fn seek(&mut self, secs: u64, audio: &mut AudioPlayer, ctx: egui::Context) {
        let Some(idx) = self.current_index else { return };
        if self.queue.get(idx).is_some_and(|t| t.is_live) {
            return;
        }
        self.play_index(idx, Duration::from_secs(secs), audio, ctx);
    }

    pub fn play_index(&mut self, idx: usize, start_at: Duration, audio: &mut AudioPlayer, ctx: egui::Context) {
        let Some(track) = self.queue.get(idx).cloned() else { return };
        self.stop_playback_only();
        self.current_index = Some(idx);
        self.paused = false;
        self.last_error = None;
        self.base_pos = start_at;
        self.started_at = None;
        self.seek_drag = None;

        let gen = self.next_gen.fetch_add(1, Ordering::Relaxed);
        self.play_gen = gen;

        if track.is_local {
            self.start_media_stream(gen, track.source_url, start_at, false, audio, ctx);
            return;
        }

        // Prune expired cached stream URLs.
        self.url_cache.retain(|_, (_, ts)| ts.elapsed() < URL_CACHE_TTL);
        if let Some((cached_url, _)) = self.url_cache.get(&track.source_url).cloned() {
            self.start_media_stream(gen, cached_url, start_at, true, audio, ctx);
            return;
        }

        let Some(yt_dlp) = self.yt_dlp_path.clone().filter(|p| p.is_file()).or_else(|| find_tool("yt-dlp")) else {
            if cfg!(windows) {
                self.loading = true;
                self.last_error = None;
                self.pending_action = Some(PendingMusicAction::PlayIndex { idx, start_at });
                self.start_portable_tools_download(ctx);
            } else {
                self.last_error = Some("yt-dlp not found. Install yt-dlp via your package manager.".into());
            }
            return;
        };
        self.yt_dlp_path = Some(yt_dlp.clone());
        self.loading = true;
        let tx = self.events_tx.clone();
        let src_url = track.source_url.clone();
        std::thread::Builder::new()
            .name("rustcord-music-resolve".into())
            .spawn(move || {
                match resolve_audio_url(&yt_dlp, &src_url) {
                    Ok((stream_url, title, artist, duration, is_live)) => {
                        let _ = tx.send(MusicEvent::ResolvedUrl {
                            gen,
                            stream_url,
                            title,
                            artist,
                            duration,
                            is_live,
                        });
                    }
                    Err(error) => {
                        let _ = tx.send(MusicEvent::UrlError { gen, error });
                    }
                }
                ctx.request_repaint();
            })
            .ok();
    }

    fn start_media_stream(
        &mut self,
        gen: u64,
        media_input: String,
        start_at: Duration,
        is_http: bool,
        audio: &mut AudioPlayer,
        ctx: egui::Context,
    ) {
        let ffmpeg = self.ffmpeg_path.clone().or_else(|| find_tool("ffmpeg"));
        if ffmpeg.is_none() && !is_http {
            // Fallback for local files without ffmpeg: decode directly with rodio/symphonia.
            match std::fs::read(&media_input) {
                Ok(bytes) => {
                    let bytes: Arc<[u8]> = Arc::from(bytes);
                    match rodio::Decoder::new(std::io::Cursor::new(bytes)) {
                        Ok(dec) => {
                            let dur = rodio::Source::total_duration(&dec).map(|d| d.as_secs());
                            if let Some(t) = self.current_index.and_then(|i| self.queue.get_mut(i)) {
                                if t.duration_secs.is_none() {
                                    t.duration_secs = dur;
                                }
                            }
                            match audio.open_music_sink(dec, self.effective_volume()) {
                                Ok(sink) => {
                                    if !start_at.is_zero() {
                                        let _ = sink.try_seek(start_at);
                                    }
                                    self.sink = Some(sink);
                                    self.loading = false;
                                    self.started_at = Some(Instant::now());
                                    return;
                                }
                                Err(e) => {
                                    self.last_error = Some(e);
                                    return;
                                }
                            }
                        }
                        Err(e) => {
                            self.last_error = Some(format!("Can't play local file: {e}"));
                            return;
                        }
                    }
                }
                Err(e) => {
                    self.last_error = Some(format!("Can't read file: {e}"));
                    return;
                }
            }
        }
        let Some(ffmpeg) = ffmpeg else {
            if cfg!(windows) && is_http {
                self.loading = true;
                self.last_error = None;
                self.pending_action = self.current_index.map(|idx| PendingMusicAction::PlayIndex { idx, start_at });
                self.start_portable_tools_download(ctx);
            } else {
                self.last_error = Some("ffmpeg not found. Install ffmpeg via your package manager.".into());
                self.loading = false;
            }
            return;
        };
        self.ffmpeg_path = Some(ffmpeg.clone());

        let stop = Arc::new(AtomicBool::new(false));
        let eof = Arc::new(AtomicBool::new(false));
        self.stop_flag = stop.clone();
        self.eof_flag = eof.clone();

        let (pcm_tx, pcm_rx) = mpsc::sync_channel::<Vec<f32>>(PCM_CHANNEL_CAP);
        let source = PcmStreamSource {
            rx: pcm_rx,
            current: Vec::new().into_iter(),
            stop: stop.clone(),
            eof: eof.clone(),
            channels: NonZero::new(CHANNELS).unwrap(),
            rate: NonZero::new(SAMPLE_RATE).unwrap(),
        };
        match audio.open_music_sink(source, self.effective_volume()) {
            Ok(sink) => {
                self.sink = Some(sink);
            }
            Err(e) => {
                self.last_error = Some(e);
                self.loading = false;
                return;
            }
        }

        self.loading = false;
        self.started_at = Some(Instant::now());
        self.paused_flag.store(false, Ordering::Release);
        self.broadcast_flag.store(self.broadcast_to_call, Ordering::Release);
        voice::set_music_call_volume(self.call_volume);
        let child_slot = self.active_child.clone();
        let tx = self.events_tx.clone();
        let broadcast_flag = self.broadcast_flag.clone();
        let paused_flag = self.paused_flag.clone();

        std::thread::Builder::new()
            .name("rustcord-music-pcm".into())
            .spawn(move || {
                pump_ffmpeg_pcm(
                    gen,
                    &ffmpeg,
                    &media_input,
                    start_at,
                    is_http,
                    pcm_tx,
                    child_slot,
                    stop,
                    eof,
                    broadcast_flag,
                    paused_flag,
                    tx,
                );
                ctx.request_repaint();
            })
            .ok();
    }

    /// Pump background search/resolve events and auto-advance when a track finishes.
    pub fn tick(&mut self, audio: &mut AudioPlayer, ctx: &egui::Context) {
        while let Ok(ev) = self.events_rx.try_recv() {
            match ev {
                MusicEvent::SearchResults { mode, res } => {
                    self.searching = false;
                    match res {
                        Ok(list) => {
                            if list.is_empty() {
                                self.last_error = Some("No tracks found.".into());
                            } else {
                                self.search_results = list.clone();
                                match mode {
                                    UrlLoadMode::SearchOnly => {}
                                    UrlLoadMode::QueueAll => {
                                        self.enqueue_all(list, false, audio, ctx.clone());
                                    }
                                }
                            }
                        }
                        Err(e) => self.last_error = Some(e),
                    }
                }
                MusicEvent::ResolvedUrl { gen, stream_url, title, artist, duration, is_live } => {
                    if gen != self.play_gen {
                        continue;
                    }
                    if let Some(t) = self.current_index.and_then(|i| self.queue.get_mut(i)) {
                        self.url_cache.insert(t.source_url.clone(), (stream_url.clone(), Instant::now()));
                        if let Some(tt) = title.filter(|s| !s.is_empty()) {
                            t.title = tt;
                        }
                        if let Some(ar) = artist.filter(|s| !s.is_empty()) {
                            t.artist = ar;
                        }
                        if duration.is_some() {
                            t.duration_secs = duration;
                        }
                        t.is_live = is_live;
                    }
                    let start_at = self.base_pos;
                    self.start_media_stream(gen, stream_url, start_at, true, audio, ctx.clone());
                }
                MusicEvent::UrlError { gen, error } => {
                    if gen == self.play_gen {
                        self.loading = false;
                        self.last_error = Some(error);
                    }
                }
                MusicEvent::StreamError { gen, error } => {
                    if gen == self.play_gen {
                        self.last_error = Some(error);
                    }
                }
                MusicEvent::ToolsProgress { label, percent } => {
                    self.tools_state = ToolsProvisionState::Downloading { label, percent };
                }
                MusicEvent::ToolsReady { yt_dlp, ffmpeg, error } => {
                    if let Some(p) = yt_dlp {
                        self.yt_dlp_path = Some(p);
                    }
                    if let Some(p) = ffmpeg {
                        self.ffmpeg_path = Some(p);
                    }
                    if let Some(err) = error {
                        self.searching = false;
                        self.loading = false;
                        self.pending_action = None;
                        self.tools_state = ToolsProvisionState::Failed(err.clone());
                        self.last_error = Some(err);
                    } else {
                        self.tools_state = ToolsProvisionState::Idle;
                        if let Some(action) = self.pending_action.take() {
                            match action {
                                PendingMusicAction::Search { query, mode } => {
                                    self.load_with_mode(&query, mode, ctx.clone());
                                }
                                PendingMusicAction::PlayIndex { idx, start_at } => {
                                    self.play_index(idx, start_at, audio, ctx.clone());
                                }
                            }
                        }
                    }
                }
            }
        }

        // Auto-advance once sink drains after EOF.
        let finished = !self.loading
            && !self.paused
            && self.current_index.is_some()
            && self.sink.as_ref().is_some_and(|s| s.empty());
        if finished {
            if self.loop_mode == LoopMode::One {
                if let Some(idx) = self.current_index {
                    self.play_index(idx, Duration::ZERO, audio, ctx.clone());
                }
            } else {
                self.next(audio, ctx.clone());
            }
        }
    }
}

fn is_target_build_dir(dir: &Path) -> bool {
    let leaf = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let parent = dir.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()).unwrap_or("");
    parent.eq_ignore_ascii_case("target") && (leaf.eq_ignore_ascii_case("debug") || leaf.eq_ignore_ascii_case("release"))
}

fn dir_is_writable(dir: &Path) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(format!(".rc_probe_{}", std::process::id()));
    match std::fs::OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Directory used to store auto-downloaded portable `yt-dlp` and `ffmpeg` binaries.
pub fn portable_tools_dir() -> PathBuf {
    #[cfg(windows)]
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            let is_installed = exe_dir.join("rustcord-uninstall.exe").exists();
            if !is_installed && !is_target_build_dir(exe_dir) {
                let beside = exe_dir.join("tools");
                if dir_is_writable(&beside) {
                    return beside;
                }
            }
        }
    }
    if let Some(proj) = directories::ProjectDirs::from("dev", "RustCord", "RustCord") {
        let dir = proj.data_local_dir().join("tools");
        if dir_is_writable(&dir) {
            return dir;
        }
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("tools")))
        .unwrap_or_else(|| std::env::temp_dir().join("rustcord-tools"))
}

fn candidate_tool_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            dirs.push(exe_dir.join("tools"));
            dirs.push(exe_dir.to_path_buf());
        }
    }
    if let Some(proj) = directories::ProjectDirs::from("dev", "RustCord", "RustCord") {
        dirs.push(proj.data_local_dir().join("tools"));
    }
    dirs
}

fn find_tool(name: &str) -> Option<PathBuf> {
    let exe = if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
    for dir in candidate_tool_dirs() {
        let candidate = dir.join(&exe);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(&exe);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    #[cfg(windows)]
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let winget = PathBuf::from(local).join("Microsoft").join("WinGet").join("Links").join(&exe);
        if winget.is_file() {
            return Some(winget);
        }
    }
    None
}

/// Stream-extract a single entry matching `suffix_ci` (by exact filename or `/<suffix_ci>`) from a ZIP archive.
/// Verifies path traversal safety, uncompressed size, and CRC-32 checksum.
pub(crate) fn extract_zip_entry(zip_path: &Path, suffix_ci: &str, dest: &Path) -> Result<(), String> {
    let mut file = std::fs::File::open(zip_path).map_err(|e| format!("Couldn't open archive: {e}"))?;
    let file_len = file.metadata().map_err(|e| format!("Archive metadata error: {e}"))?.len();
    if file_len < 22 {
        return Err("Archive is truncated".into());
    }
    let tail_len = file_len.min(65_557) as usize;
    let tail_start = file_len - tail_len as u64;
    file.seek(SeekFrom::Start(tail_start)).map_err(|e| format!("Archive seek error: {e}"))?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail).map_err(|e| format!("Archive read error: {e}"))?;

    let mut eocd_off = None;
    for i in (0..=tail_len - 22).rev() {
        if &tail[i..i + 4] == b"\x50\x4b\x05\x06" {
            let comment_len = u16::from_le_bytes([tail[i + 20], tail[i + 21]]) as usize;
            if i + 22 + comment_len == tail_len {
                eocd_off = Some(i);
                break;
            }
        }
    }
    let eocd_i = eocd_off.ok_or("ZIP End-of-Central-Directory record not found")?;
    let eocd = &tail[eocd_i..eocd_i + 22];
    let cd_entries = u16::from_le_bytes([eocd[10], eocd[11]]) as usize;
    let cd_size = u32::from_le_bytes([eocd[12], eocd[13], eocd[14], eocd[15]]) as u64;
    let cd_offset = u32::from_le_bytes([eocd[16], eocd[17], eocd[18], eocd[19]]) as u64;
    if cd_offset.saturating_add(cd_size) > file_len || cd_size > 32 * 1024 * 1024 {
        return Err("Invalid ZIP central directory bounds".into());
    }

    file.seek(SeekFrom::Start(cd_offset)).map_err(|e| format!("Archive seek error: {e}"))?;
    let mut cd = vec![0u8; cd_size as usize];
    file.read_exact(&mut cd).map_err(|e| format!("Archive central directory read error: {e}"))?;

    let target_lower = suffix_ci.to_ascii_lowercase();
    let slash_target = format!("/{target_lower}");
    let mut pos = 0usize;
    let mut found = None;
    for _ in 0..cd_entries {
        if pos + 46 > cd.len() || &cd[pos..pos + 4] != b"\x50\x4b\x01\x02" {
            break;
        }
        let method = u16::from_le_bytes([cd[pos + 10], cd[pos + 11]]);
        let crc = u32::from_le_bytes([cd[pos + 16], cd[pos + 17], cd[pos + 18], cd[pos + 19]]);
        let comp_size = u32::from_le_bytes([cd[pos + 20], cd[pos + 21], cd[pos + 22], cd[pos + 23]]) as u64;
        let uncomp_size = u32::from_le_bytes([cd[pos + 24], cd[pos + 25], cd[pos + 26], cd[pos + 27]]) as u64;
        let name_len = u16::from_le_bytes([cd[pos + 28], cd[pos + 29]]) as usize;
        let extra_len = u16::from_le_bytes([cd[pos + 30], cd[pos + 31]]) as usize;
        let comment_len = u16::from_le_bytes([cd[pos + 32], cd[pos + 33]]) as usize;
        let local_hdr_offset = u32::from_le_bytes([cd[pos + 42], cd[pos + 43], cd[pos + 44], cd[pos + 45]]) as u64;
        let name_end = pos + 46 + name_len;
        let next = name_end + extra_len + comment_len;
        if next > cd.len() {
            break;
        }
        if let Ok(raw_name) = std::str::from_utf8(&cd[pos + 46..name_end]) {
            let norm = raw_name.replace('\\', "/");
            if !norm.contains("..") {
                let lower = norm.to_ascii_lowercase();
                if lower == target_lower || lower.ends_with(&slash_target) {
                    found = Some((method, crc, comp_size, uncomp_size, local_hdr_offset));
                    break;
                }
            }
        }
        pos = next;
    }

    let (method, expected_crc, comp_size, uncomp_size, lfh_offset) =
        found.ok_or_else(|| format!("{suffix_ci} not found in downloaded archive"))?;
    const MAX_EXTRACT_BYTES: u64 = 350 * 1024 * 1024;
    if uncomp_size > MAX_EXTRACT_BYTES || lfh_offset + 30 > file_len {
        return Err("Archive entry exceeds size limit".into());
    }

    file.seek(SeekFrom::Start(lfh_offset)).map_err(|e| format!("Archive seek error: {e}"))?;
    let mut lfh = [0u8; 30];
    file.read_exact(&mut lfh).map_err(|e| format!("Archive local header read error: {e}"))?;
    if &lfh[0..4] != b"\x50\x4b\x03\x04" {
        return Err("Invalid ZIP local file header".into());
    }
    let lfh_name_len = u16::from_le_bytes([lfh[26], lfh[27]]) as u64;
    let lfh_extra_len = u16::from_le_bytes([lfh[28], lfh[29]]) as u64;
    let data_start = lfh_offset + 30 + lfh_name_len + lfh_extra_len;
    if data_start.saturating_add(comp_size) > file_len {
        return Err("Archive entry data exceeds file length".into());
    }
    file.seek(SeekFrom::Start(data_start)).map_err(|e| format!("Archive data seek error: {e}"))?;

    let mut out = std::fs::File::create(dest).map_err(|e| format!("Couldn't create {}: {e}", dest.display()))?;
    let mut crc = flate2::Crc::new();
    let mut written = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    let limited = file.take(comp_size);
    match method {
        0 => {
            let mut r = limited;
            loop {
                let n = r.read(&mut buf).map_err(|e| format!("Archive read error: {e}"))?;
                if n == 0 {
                    break;
                }
                written = written.saturating_add(n as u64);
                if written > MAX_EXTRACT_BYTES {
                    return Err("Archive entry exceeded size limit".into());
                }
                crc.update(&buf[..n]);
                out.write_all(&buf[..n]).map_err(|e| format!("Write error: {e}"))?;
            }
        }
        8 => {
            let mut dec = flate2::read::DeflateDecoder::new(limited);
            loop {
                let n = dec.read(&mut buf).map_err(|e| format!("Archive decompression error: {e}"))?;
                if n == 0 {
                    break;
                }
                written = written.saturating_add(n as u64);
                if written > MAX_EXTRACT_BYTES {
                    return Err("Archive entry exceeded size limit".into());
                }
                crc.update(&buf[..n]);
                out.write_all(&buf[..n]).map_err(|e| format!("Write error: {e}"))?;
            }
        }
        m => return Err(format!("Unsupported ZIP compression method ({m})")),
    }
    out.flush().map_err(|e| format!("Flush error: {e}"))?;
    if written != uncomp_size || crc.sum() != expected_crc {
        let _ = std::fs::remove_file(dest);
        return Err("Extracted archive entry failed integrity check".into());
    }
    Ok(())
}

#[cfg(windows)]
fn provision_windows_tools(
    tools_dir: &Path,
    need_yt: bool,
    need_ff: bool,
    tx: &mpsc::Sender<MusicEvent>,
    ctx: &egui::Context,
) -> (Option<PathBuf>, Option<PathBuf>, Option<String>) {
    let emit = |label: String, percent: Option<u8>| {
        let _ = tx.send(MusicEvent::ToolsProgress { label, percent });
        ctx.request_repaint();
    };
    if let Err(e) = std::fs::create_dir_all(tools_dir) {
        return (None, None, Some(format!("Couldn't create tools folder: {e}")));
    }
    let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
        return (None, None, Some("Couldn't start download runtime".into()));
    };
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(30 * 60))
        .redirect(discord::http::https_only_redirects())
        .user_agent("RustCord")
        .build()
    else {
        return (None, None, Some("Couldn't initialize HTTPS downloader".into()));
    };

    let download_to = |urls: &[&str], label: &str, dest: &Path, max_bytes: u64, require_mz: bool| -> Result<(), String> {
        let mut last_err = String::from("Download failed");
        for &url in urls {
            emit(format!("Downloading {label}…"), Some(0));
            let res = rt.block_on(async {
                let mut resp = client
                    .get(url)
                    .send()
                    .await
                    .and_then(|r| r.error_for_status())
                    .map_err(|e| format!("Couldn't download {label} ({})", e.without_url()))?;
                let total = resp.content_length().unwrap_or(0);
                if total > max_bytes {
                    return Err(format!("{label} download exceeds maximum size"));
                }
                let mut out = std::fs::File::create(dest).map_err(|e| format!("Couldn't write {label}: {e}"))?;
                let mut done = 0u64;
                let mut shown = u64::MAX;
                let mut magic = [0u8; 2];
                let mut magic_len = 0usize;
                while let Some(chunk) = resp.chunk().await.map_err(|e| format!("Download interrupted ({})", e.without_url()))? {
                    if magic_len < 2 {
                        let take = (2 - magic_len).min(chunk.len());
                        magic[magic_len..magic_len + take].copy_from_slice(&chunk[..take]);
                        magic_len += take;
                    }
                    done = done.saturating_add(chunk.len() as u64);
                    if done > max_bytes {
                        return Err(format!("{label} exceeded maximum allowed size"));
                    }
                    out.write_all(&chunk).map_err(|e| format!("Couldn't write {label}: {e}"))?;
                    if total > 0 {
                        let pct = (done * 100 / total).min(100);
                        if pct != shown {
                            shown = pct;
                            emit(format!("Downloading {label}…"), Some(pct as u8));
                        }
                    } else if shown == u64::MAX {
                        shown = 0;
                        emit(format!("Downloading {label}…"), None);
                    }
                }
                out.flush().map_err(|e| format!("Couldn't save {label}: {e}"))?;
                if require_mz && (magic_len < 2 || &magic != b"MZ") {
                    return Err(format!("Downloaded {label} is not a valid Windows executable"));
                }
                Ok(())
            });
            match res {
                Ok(()) => return Ok(()),
                Err(e) => {
                    let _ = std::fs::remove_file(dest);
                    last_err = e;
                }
            }
        }
        Err(last_err)
    };

    let mut out_yt = None;
    let mut out_ff = None;

    if need_yt {
        let tmp = tools_dir.join("yt-dlp.exe.tmp");
        let final_path = tools_dir.join("yt-dlp.exe");
        if let Err(e) = download_to(
            &["https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe"],
            "portable yt-dlp",
            &tmp,
            64 * 1024 * 1024,
            true,
        ) {
            return (None, None, Some(e));
        }
        let _ = std::fs::remove_file(&final_path);
        if let Err(e) = std::fs::rename(&tmp, &final_path) {
            let _ = std::fs::remove_file(&tmp);
            return (None, None, Some(format!("Couldn't install yt-dlp.exe: {e}")));
        }
        out_yt = Some(final_path);
    }

    if need_ff {
        let zip_tmp = tools_dir.join("ffmpeg-download.zip.tmp");
        let exe_tmp = tools_dir.join("ffmpeg.exe.tmp");
        let final_path = tools_dir.join("ffmpeg.exe");
        if let Err(e) = download_to(
            &[
                "https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip",
                "https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-gpl.zip",
            ],
            "portable ffmpeg",
            &zip_tmp,
            250 * 1024 * 1024,
            false,
        ) {
            return (out_yt, None, Some(e));
        }
        emit("Extracting portable ffmpeg.exe…".into(), None);
        let ext = extract_zip_entry(&zip_tmp, "ffmpeg.exe", &exe_tmp);
        let _ = std::fs::remove_file(&zip_tmp);
        if let Err(e) = ext {
            let _ = std::fs::remove_file(&exe_tmp);
            return (out_yt, None, Some(e));
        }
        let valid_pe = std::fs::File::open(&exe_tmp)
            .ok()
            .and_then(|mut f| {
                let mut m = [0u8; 2];
                f.read_exact(&mut m).ok().map(|()| &m == b"MZ")
            })
            .unwrap_or(false);
        if !valid_pe {
            let _ = std::fs::remove_file(&exe_tmp);
            return (out_yt, None, Some("Extracted ffmpeg.exe is not a valid Windows executable".into()));
        }
        let _ = std::fs::remove_file(&final_path);
        if let Err(e) = std::fs::rename(&exe_tmp, &final_path) {
            let _ = std::fs::remove_file(&exe_tmp);
            return (out_yt, None, Some(format!("Couldn't install ffmpeg.exe: {e}")));
        }
        out_ff = Some(final_path);
    }

    (out_yt, out_ff, None)
}

fn hidden_cmd(bin: &Path) -> Command {
    let mut cmd = Command::new(bin);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

fn run_yt_dlp_flat(yt_dlp: &Path, target: &str) -> Result<Vec<Track>, String> {
    let is_playlist = target.contains("list=") || target.contains("/playlist") || target.contains("/sets/");
    let limit = if is_playlist { "300" } else { "40" };
    let mut cmd = hidden_cmd(yt_dlp);
    cmd.args(["--flat-playlist", "--dump-json", "--no-warnings", "--ignore-errors"]);
    if is_playlist {
        cmd.arg("--yes-playlist");
    }
    let out = cmd
        .args(["--playlist-end", limit, target])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("Failed to run yt-dlp: {e}"))?;

    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut tracks = Vec::new();
    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        let id = v["id"].as_str().unwrap_or_default().to_string();
        let title = v["title"].as_str().unwrap_or("Untitled").to_string();
        let artist = v["uploader"]
            .as_str()
            .or_else(|| v["channel"].as_str())
            .or_else(|| v["artist"].as_str())
            .unwrap_or("YouTube")
            .to_string();
        let source_url = v["webpage_url"]
            .as_str()
            .or_else(|| v["url"].as_str())
            .filter(|s| s.starts_with("http"))
            .map(String::from)
            .unwrap_or_else(|| {
                if !id.is_empty() {
                    format!("https://www.youtube.com/watch?v={id}")
                } else {
                    target.to_string()
                }
            });
        let duration_secs = v["duration"].as_f64().filter(|d| *d > 0.0).map(|d| d.round() as u64);
        let is_live = v["is_live"].as_bool().unwrap_or(false)
            || v["live_status"].as_str() == Some("is_live");
        tracks.push(Track {
            id: if id.is_empty() { source_url.clone() } else { id },
            title,
            artist,
            source_url,
            duration_secs,
            is_local: false,
            is_live,
        });
    }
    if tracks.is_empty() && !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() { "yt-dlp returned no results.".into() } else { err.lines().next().unwrap_or("yt-dlp error").to_string() });
    }
    Ok(tracks)
}

fn resolve_audio_url(
    yt_dlp: &Path,
    source_url: &str,
) -> Result<(String, Option<String>, Option<String>, Option<u64>, bool), String> {
    let out = hidden_cmd(yt_dlp)
        .args([
            "-f",
            "bestaudio[ext=m4a]/bestaudio[ext=webm]/bestaudio/best",
            "-j",
            "--no-playlist",
            "--no-warnings",
            source_url,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("Failed to run yt-dlp: {e}"))?;

    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let msg = err.lines().last().unwrap_or("Could not resolve audio stream").trim();
        return Err(msg.to_string());
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout.lines().find(|l| !l.trim().is_empty()).ok_or("Empty yt-dlp output")?;
    let v: serde_json::Value = serde_json::from_str(line).map_err(|e| format!("Invalid yt-dlp metadata: {e}"))?;
    let stream_url = v["url"].as_str().filter(|s| !s.is_empty()).ok_or("No direct audio stream URL found")?.to_string();
    let title = v["title"].as_str().map(String::from);
    let artist = v["uploader"]
        .as_str()
        .or_else(|| v["channel"].as_str())
        .or_else(|| v["artist"].as_str())
        .map(String::from);
    let duration = v["duration"].as_f64().filter(|d| *d > 0.0).map(|d| d.round() as u64);
    let is_live = v["is_live"].as_bool().unwrap_or(false) || v["live_status"].as_str() == Some("is_live");
    Ok((stream_url, title, artist, duration, is_live))
}

#[allow(clippy::too_many_arguments)]
fn pump_ffmpeg_pcm(
    gen: u64,
    ffmpeg: &Path,
    media_input: &str,
    start_at: Duration,
    is_http: bool,
    pcm_tx: SyncSender<Vec<f32>>,
    child_slot: Arc<Mutex<Option<Child>>>,
    stop: Arc<AtomicBool>,
    eof: Arc<AtomicBool>,
    broadcast_flag: Arc<AtomicBool>,
    paused_flag: Arc<AtomicBool>,
    events_tx: mpsc::Sender<MusicEvent>,
) {
    let mut cmd = hidden_cmd(ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error"]);
    if is_http {
        cmd.args(["-reconnect", "1", "-reconnect_streamed", "1", "-reconnect_delay_max", "5"]);
    }
    if !start_at.is_zero() {
        cmd.args(["-ss", &format!("{:.2}", start_at.as_secs_f64())]);
    }
    cmd.args([
        "-i",
        media_input,
        "-vn",
        "-sn",
        "-dn",
        "-f",
        "f32le",
        "-ac",
        "2",
        "-ar",
        "48000",
        "pipe:1",
    ]);
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = events_tx.send(MusicEvent::StreamError { gen, error: format!("Failed to start ffmpeg: {e}") });
            eof.store(true, Ordering::Release);
            return;
        }
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        eof.store(true, Ordering::Release);
        return;
    };
    if let Ok(mut slot) = child_slot.lock() {
        *slot = Some(child);
    }

    let mut reader = BufReader::with_capacity(32 * 1024, stdout);
    let mut raw = vec![0u8; PCM_CHUNK_FLOATS * 4];
    let mut carry = [0u8; 4];
    let mut carry_len = 0usize;

    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        let n = match reader.read(&mut raw[carry_len..]) {
            Ok(0) => break,
            Ok(n) => n + carry_len,
            Err(_) => break,
        };
        let aligned = (n / 4) * 4;
        carry_len = n - aligned;
        if carry_len > 0 {
            carry[..carry_len].copy_from_slice(&raw[aligned..n]);
        }
        let mut samples = Vec::with_capacity(aligned / 4);
        for chunk in raw[..aligned].chunks_exact(4) {
            let s = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            samples.push(if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 });
        }
        if !samples.is_empty() {
            if broadcast_flag.load(Ordering::Acquire) && !paused_flag.load(Ordering::Acquire) {
                let mut mono = Vec::with_capacity(samples.len() / 2);
                for lr in samples.chunks_exact(2) {
                    mono.push(((lr[0] + lr[1]) * 0.5).clamp(-1.0, 1.0));
                }
                voice::push_music_pcm(&mono);
            }
            if pcm_tx.send(samples).is_err() {
                break;
            }
        }
        if carry_len > 0 {
            raw[..carry_len].copy_from_slice(&carry[..carry_len]);
        }
    }

    eof.store(true, Ordering::Release);
    if let Ok(mut slot) = child_slot.lock() {
        if let Some(mut c) = slot.take() {
            if stop.load(Ordering::Acquire) {
                let _ = c.kill();
            }
            let _ = c.wait();
        }
    }
}

fn favorites_path(dir: Option<&Path>) -> Option<PathBuf> {
    dir.map(|d| d.join("music-favorites.json"))
}

fn load_favorites(dir: Option<&Path>) -> Vec<Track> {
    favorites_path(dir)
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<Vec<Track>>(&s).ok())
        .unwrap_or_default()
}

fn save_favorites(dir: Option<&Path>, favs: &[Track]) {
    let Some(path) = favorites_path(dir) else { return };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(favs) {
        let _ = std::fs::write(path, json);
    }
}

pub fn format_time(secs: u64) -> String {
    if secs >= 3600 {
        format!("{}:{:02}:{:02}", secs / 3600, (secs / 60) % 60, secs % 60)
    } else {
        format!("{}:{:02}", secs / 60, secs % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::extract_zip_entry;
    use flate2::write::DeflateEncoder;
    use flate2::{Compression, Crc};
    use std::io::Write;

    fn build_test_zip(entries: &[(&str, &[u8], u16)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for &(name, data, method) in entries {
            let mut crc = Crc::new();
            crc.update(data);
            let sum = crc.sum();
            let comp = if method == 8 {
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
                enc.write_all(data).unwrap();
                enc.finish().unwrap()
            } else {
                data.to_vec()
            };
            let lfh_offset = out.len() as u32;
            let name_bytes = name.as_bytes();
            // Local file header
            out.extend_from_slice(b"\x50\x4b\x03\x04");
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&sum.to_le_bytes());
            out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(&comp);

            // Central directory header
            cd.extend_from_slice(b"\x50\x4b\x01\x02");
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&method.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&sum.to_le_bytes());
            cd.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&lfh_offset.to_le_bytes());
            cd.extend_from_slice(name_bytes);
        }
        let cd_offset = out.len() as u32;
        let cd_size = cd.len() as u32;
        out.extend_from_slice(&cd);
        // EOCD
        out.extend_from_slice(b"\x50\x4b\x05\x06");
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn zip_extractor_handles_stored_deflated_and_rejects_bad_paths_and_crc() {
        let dir = std::env::temp_dir().join(format!("rustcord_zip_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let zip_path = dir.join("test.zip");
        let out_path = dir.join("ffmpeg.exe");

        // 1. Deflated nested entry + ignored path traversal entry
        let payload = b"MZ_FAKE_FFMPEG_BINARY_DATA_REPEATED_REPEATED_REPEATED";
        let bytes = build_test_zip(&[
            ("../../evil/ffmpeg.exe", b"BAD", 0),
            ("ffmpeg-build/bin/ffmpeg.exe", payload, 8),
        ]);
        std::fs::write(&zip_path, &bytes).unwrap();
        extract_zip_entry(&zip_path, "ffmpeg.exe", &out_path).unwrap();
        assert_eq!(std::fs::read(&out_path).unwrap(), payload);

        // 2. Stored entry
        let stored_payload = b"MZ_STORED_FFMPEG";
        let bytes = build_test_zip(&[("bin/FFMPEG.EXE", stored_payload, 0)]);
        std::fs::write(&zip_path, &bytes).unwrap();
        extract_zip_entry(&zip_path, "ffmpeg.exe", &out_path).unwrap();
        assert_eq!(std::fs::read(&out_path).unwrap(), stored_payload);

        // 3. Corrupted CRC is rejected
        let mut corrupt = bytes;
        let idx = corrupt.windows(stored_payload.len()).position(|w| w == stored_payload).unwrap();
        corrupt[idx] ^= 0xFF;
        std::fs::write(&zip_path, &corrupt).unwrap();
        assert!(extract_zip_entry(&zip_path, "ffmpeg.exe", &out_path).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
