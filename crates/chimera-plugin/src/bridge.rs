//! What the page can ask of the plugin, with no webview in it: the editor serves this through a
//! custom protocol, and `examples/ui_harness.rs` over HTTP. Everything here runs on the main thread.
//! See docs/plugin.md, "The bridge".

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use chimera::anatomy::human::BodyMix;
use chimera::control::beat_player::BeatPlayer;
use chimera::control::score::Label;
use chimera::engine::{Engine, default_f0};
use chimera::phonetics::beatbox::BeatStep;
use chimera::phonetics::syllables::lyrics_to_syllables;
use chimera::voice::human_voice::{SourcePatch, TELE_LABELS};
use nih_plug::params::internals::ParamPtr;
use nih_plug::prelude::{GuiContext, Params};
use serde::Deserialize;

use crate::core::{MIN_SAMPLE_RATE, Mode, Shared, UiNote};
use crate::speech::{plan_lines, plan_pad};
use crate::{ChimeraParams, g2p};

include!(concat!(env!("OUT_DIR"), "/assets.rs"));

const NOT_BUILT: &str = "<!doctype html><body style='background:#000;color:#fff;font:14px sans-serif;padding:2em'>The UI wasn't built into this plugin. Run <code>bun run build</code> before building it.</body>";

/// Scalars at the head of a `/poll` response (f64, little-endian), in order: revision,
/// syllablesVersion, cursor, sung, note, noteSerial, busyNs, audioNs, loadPeak, faulted, playing, the
/// telemetry's female, child, spokenSerial, spokenLine, spokenGeneration, spokenT0, linesGeneration,
/// speechCursor, beatStep, beatRunning, beatFollowing, hostBpm, the number of output samples, and the
/// number of telemetry values. Those follow (see
/// `TELE_HEADER`), then the `TELE_LABELS` bytes of active labels if there was telemetry, then the
/// samples as f32. Keep in step with `src/ui/pluginState.ts`.
pub const POLL_HEADER: usize = 25;

/// The editor window's first size, and the limits of its grip (points).
pub const WINDOW_DEFAULT: (u32, u32) = (1280, 800);
pub const WINDOW_MIN: (u32, u32) = (720, 500);
pub const WINDOW_MAX: (u32, u32) = (3840, 2160);
/// The smallest viewport the page's layout fits without scrolling. A window smaller than this shows
/// the same layout scaled down. Checked by `tools/layout-lint.ts --plugin`.
pub const LAYOUT_MIN: (u32, u32) = (1120, 800);

/// The page zoom for a window of this size.
pub fn page_zoom((width, height): (u32, u32)) -> f64 {
    (width as f64 / LAYOUT_MIN.0 as f64).min(height as f64 / LAYOUT_MIN.1 as f64).min(1.0)
}

/// What the window's grip did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GripAction {
    Begin,
    /// the pointer moved: the editor reads where to
    Move,
    End,
    /// back to the first size
    Reset,
}

/// A clipboard shortcut in a text field. A host's menu bar normally sends these to the webview, and in
/// a host without an Edit menu (Bitwig's plugin process, for one) nothing does, so the page asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EditAction {
    Cut,
    Copy,
    Paste,
    SelectAll,
}

/// How the page's parameter changes and the window's grip reach the host, and the parameters' values.
pub trait ParamHost: Send + Sync {
    fn begin(&self, id: &str);
    fn set(&self, id: &str, plain: f32);
    fn end(&self, id: &str);
    /// Every parameter's plain value (a bool as 0 or 1).
    fn values(&self) -> Vec<(String, f32)>;
    /// The editor needs the host's view for this: see `editor.rs`.
    fn grip(&self, _action: GripAction) {}
    /// The editor needs the webview for this: see `editor/macos.rs`.
    fn edit(&self, _action: EditAction) {}
    /// Called for every poll, on the main thread.
    fn tick(&self) {}
}

/// [`ParamHost`] through nih-plug's connection to the host.
pub struct GuiHost {
    pub context: Arc<dyn GuiContext>,
    map: HashMap<String, ParamPtr>,
    /// `map`'s pointers point into this
    _params: Arc<ChimeraParams>,
}

impl GuiHost {
    pub fn new(params: Arc<ChimeraParams>, context: Arc<dyn GuiContext>) -> GuiHost {
        let map = params.param_map().into_iter().map(|(id, ptr, _group)| (id, ptr)).collect();
        GuiHost { context, map, _params: params }
    }
}

impl ParamHost for GuiHost {
    fn begin(&self, id: &str) {
        if let Some(p) = self.map.get(id) {
            // SAFETY: `_params` keeps the parameter alive
            unsafe { self.context.raw_begin_set_parameter(*p) };
        }
    }
    fn set(&self, id: &str, plain: f32) {
        if let Some(p) = self.map.get(id) {
            // SAFETY: `_params` keeps the parameter alive
            unsafe { self.context.raw_set_parameter_normalized(*p, p.preview_normalized(plain)) };
        }
    }
    fn end(&self, id: &str) {
        if let Some(p) = self.map.get(id) {
            // SAFETY: `_params` keeps the parameter alive
            unsafe { self.context.raw_end_set_parameter(*p) };
        }
    }
    fn values(&self) -> Vec<(String, f32)> {
        // SAFETY: `_params` keeps the parameters alive
        self.map.iter().map(|(id, p)| (id.clone(), unsafe { p.unmodulated_plain_value() })).collect()
    }
}

/// A command from the page, and the state revision the page had when it sent it: a command from
/// before a restore was meant for a project that's gone.
#[derive(Debug, Deserialize)]
struct Envelope {
    rev: u32,
    #[serde(flatten)]
    command: Command,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum Command {
    Note { midi: u8, on: bool, velocity: Option<f64> },
    Lyrics { text: String },
    Cursor { index: usize },
    Body { body: BodyMix },
    Mode { mode: Mode },
    Artic { #[serde(rename = "tipFree")] tip_free: Option<bool> },
    /// the voice settings that aren't host parameters (`voiced`, `f0`)
    Source { values: SourcePatch },
    Hold { on: bool },
    /// a host parameter moved (the gesture begins with its first value)
    Param { id: String, value: f32 },
    ParamEnd { id: String },
    Grip { action: GripAction },
    Edit { action: EditAction },
    Speech { text: Option<String>, ipa: Option<bool>, rate: Option<f64> },
    SpeechCursor { index: usize },
    /// say the next line
    Speak,
    StopSpeech,
    /// say this once (the consonant chart)
    SayIpa { ipa: String },
    Beat { steps: Option<Vec<Option<BeatStep>>>, preset: Option<String>, bpm: Option<f64>, swing: Option<f64>, playing: Option<bool> },
    BeatHit { id: String, note: Option<f64>, accent: Option<f64> },
    Mic { on: bool },
    FollowHost { on: bool },
}

/// A response to a request.
pub struct Reply {
    pub status: u16,
    pub mime: &'static str,
    pub body: Cow<'static, [u8]>,
}

impl Reply {
    fn json(value: &impl serde::Serialize) -> Reply {
        Reply { status: 200, mime: "application/json", body: Cow::Owned(serde_json::to_vec(value).unwrap_or_default()) }
    }
}

pub struct Bridge {
    params: Arc<ChimeraParams>,
    shared: Arc<Shared>,
    host: Box<dyn ParamHost>,
    /// `(revision, ids)` of parameters with an open host gesture: ended when the window closes or
    /// when a state restore bumps `revision` (re-asserting the restored value so it wins over any
    /// pre-restore event still in nih-plug's output parameter queue).
    open_gestures: Mutex<(u32, Vec<String>)>,
}

impl Bridge {
    pub fn new(params: Arc<ChimeraParams>, shared: Arc<Shared>, host: Box<dyn ParamHost>) -> Bridge {
        let rev = shared.revision.load(Ordering::Relaxed);
        Bridge { params, shared, host, open_gestures: Mutex::new((rev, Vec::new())) }
    }

    /// If a state restore bumped `revision` while editor gestures were open, re-assert each
    /// parameter's restored plain value and close its gesture so the restore wins over any
    /// pre-restore value still queued in nih-plug's output parameter buffer.
    fn flush_stale_gestures(&self) {
        let rev = self.shared.revision.load(Ordering::Relaxed);
        let stale = {
            let mut open = self.open_gestures.lock().unwrap_or_else(|e| e.into_inner());
            if open.0 == rev {
                return;
            }
            open.0 = rev;
            std::mem::take(&mut open.1)
        };
        if stale.is_empty() {
            return;
        }
        let restored: HashMap<String, f32> = self.shared.restored_params.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect();
        for id in stale {
            if let Some(&val) = restored.get(&id) {
                self.host.set(&id, val);
            }
            self.host.end(&id);
        }
    }

    /// Answer a request for this path.
    pub fn request(&self, path: &str) -> Reply {
        match path {
            "/poll" => Reply { status: 200, mime: "application/octet-stream", body: Cow::Owned(self.poll()) },
            "/state" => self.state(),
            "/params" => Reply::json(&self.param_values()),
            "/syllables" => Reply::json(&*self.shared.syllables.lock().unwrap_or_else(|e| e.into_inner())),
            "/speech" => Reply::json(&self.speech_lines()),
            _ if path.starts_with("/speech/") => self.spoken(&path["/speech/".len()..]),
            _ => Self::asset(path),
        }
    }

    /// The lines' texts, and the generation of their plans.
    fn speech_lines(&self) -> serde_json::Value {
        let doc = self.shared.speech.lock().unwrap_or_else(|e| e.into_inner());
        serde_json::json!({ "generation": doc.lines_generation, "lines": doc.lines.iter().map(|l| &l.text).collect::<Vec<_>>() })
    }

    /// One plan (a line's number, or `pad`), and its generation, to compare with what's sounding.
    fn spoken(&self, which: &str) -> Reply {
        let doc = self.shared.speech.lock().unwrap_or_else(|e| e.into_inner());
        let (line, generation) = if which == "pad" { (doc.pad.as_ref(), doc.pad_generation) } else { (which.parse::<usize>().ok().and_then(|i| doc.lines.get(i)), doc.lines_generation) };
        match line {
            Some(l) => Reply::json(&serde_json::json!({ "generation": generation, "phrases": l.phrases, "plan": l.plan })),
            None => Reply { status: 404, mime: "text/plain; charset=utf-8", body: Cow::Borrowed(b"no such plan") },
        }
    }

    /// Whether a path is one of the page's own files: the open-source site, not the plugin's state.
    pub fn is_asset(path: &str) -> bool {
        path == "/" || ASSETS.iter().any(|(p, _, _)| *p == path)
    }

    fn asset(path: &str) -> Reply {
        let path = if path == "/" { "/index.html" } else { path };
        match ASSETS.iter().find(|(p, _, _)| *p == path) {
            Some((_, mime, bytes)) => Reply { status: 200, mime, body: Cow::Borrowed(bytes) },
            None if ASSETS.is_empty() => Reply { status: 200, mime: "text/html; charset=utf-8", body: Cow::Borrowed(NOT_BUILT.as_bytes()) },
            None => Reply { status: 404, mime: "text/plain; charset=utf-8", body: Cow::Borrowed(b"not found") },
        }
    }

    fn param_values(&self) -> HashMap<String, f32> {
        self.host.values().into_iter().collect()
    }

    /// The whole state, for the page to start from.
    fn state(&self) -> Reply {
        self.flush_stale_gestures();
        let s = &self.shared;
        // read the revision first: a restore during this reply then shows as a change to read again
        let revision = s.revision.load(Ordering::Relaxed);
        let version = s.syllables_version.load(Ordering::Relaxed);
        Reply::json(&serde_json::json!({
            "revision": revision,
            "syllablesVersion": version,
            "settings": self.params.settings.read_snapshot(),
            "params": self.param_values(),
            "syllables": *s.syllables.lock().unwrap_or_else(|e| e.into_inner()),
            "cursor": s.cursor.load(Ordering::Relaxed),
            "speech": self.speech_lines(),
            "speechCursor": s.speech_cursor.load(Ordering::Relaxed),
            "sampleRate": s.sample_rate(),
        }))
    }

    fn poll(&self) -> Vec<u8> {
        self.flush_stale_gestures();
        self.host.tick();
        let s = &self.shared;
        s.watch();
        let lines_generation = s.speech.lock().unwrap_or_else(|e| e.into_inner()).lines_generation;
        let mut scope = s.scope.lock().unwrap_or_else(|e| e.into_inner());
        let mut frame = s.telemetry.lock().unwrap_or_else(|e| e.into_inner());
        let n = if frame.fresh { frame.block.len() } else { 0 };
        let mut out = Vec::with_capacity(8 * (POLL_HEADER + n) + TELE_LABELS + 4 * scope.len());
        let header: [f64; POLL_HEADER] = [
            s.revision.load(Ordering::Relaxed) as f64,
            s.syllables_version.load(Ordering::Relaxed) as f64,
            s.cursor.load(Ordering::Relaxed) as f64,
            s.sung.load(Ordering::Relaxed) as f64,
            s.note.load(Ordering::Relaxed) as f64,
            s.note_serial.load(Ordering::Relaxed) as f64,
            s.busy_ns.swap(0, Ordering::Relaxed) as f64,
            s.audio_ns.swap(0, Ordering::Relaxed) as f64,
            s.load_peak.swap(0.0) as f64,
            s.faulted.load(Ordering::Relaxed) as u8 as f64,
            s.playing.load(Ordering::Relaxed) as u8 as f64,
            frame.body.female,
            frame.body.child,
            // the serial first: the audio thread writes it last
            s.spoken_serial.load(Ordering::Acquire) as f64,
            s.spoken_line.load(Ordering::Relaxed) as f64,
            s.spoken_generation.load(Ordering::Relaxed) as f64,
            f64::from_bits(s.spoken_t0.load(Ordering::Relaxed)),
            lines_generation as f64,
            s.speech_cursor.load(Ordering::Relaxed) as f64,
            s.beat_step.load(Ordering::Relaxed) as f64,
            s.beat_running.load(Ordering::Relaxed) as u8 as f64,
            s.beat_following.load(Ordering::Relaxed) as u8 as f64,
            f64::from_bits(s.host_bpm.load(Ordering::Relaxed)),
            scope.len() as f64,
            n as f64,
        ];
        for x in header {
            out.extend_from_slice(&x.to_le_bytes());
        }
        if n > 0 {
            for x in &frame.block {
                out.extend_from_slice(&x.to_le_bytes());
            }
            out.extend_from_slice(&frame.labels);
            frame.fresh = false;
        }
        for x in scope.iter() {
            out.extend_from_slice(&x.to_le_bytes());
        }
        scope.clear();
        out
    }

    /// A command from the page (JSON). One that doesn't parse is ignored.
    pub fn command(&self, json: &str) {
        self.flush_stale_gestures();
        let Ok(Envelope { rev, command }) = serde_json::from_str::<Envelope>(json) else { return };
        let current = rev == self.shared.revision.load(Ordering::Relaxed);
        match command {
            // the host's, so outside the transaction; an open gesture must end even if stale
            Command::Param { id, value } => {
                if current && value.is_finite() {
                    let mut open = self.open_gestures.lock().unwrap_or_else(|e| e.into_inner());
                    if open.0 == rev && rev == self.shared.revision.load(Ordering::Relaxed) {
                        if !open.1.contains(&id) {
                            self.host.begin(&id);
                            open.1.push(id.clone());
                        }
                        drop(open);
                        self.host.set(&id, value);
                    }
                }
            }
            Command::ParamEnd { id } => {
                let mut open = self.open_gestures.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(i) = open.1.iter().position(|x| *x == id) {
                    open.1.remove(i);
                    drop(open);
                    self.host.end(&id);
                }
            }
            // the host's too; it isn't part of a project, so a restore doesn't make it stale
            Command::Grip { action } => self.host.grip(action),
            Command::Edit { action } => self.host.edit(action),
            command => {
                let _together = self.shared.transaction();
                // checked again now that no restore can be under way
                if rev == self.shared.revision.load(Ordering::Relaxed) {
                    self.apply(command);
                }
            }
        }
    }

    /// A command that changes the project: its settings and what the audio thread takes next.
    fn apply(&self, cmd: Command) {
        let shared = &self.shared;
        let settings = || self.params.settings.write().unwrap_or_else(|e| e.into_inner());
        match cmd {
            Command::Note { midi, on, velocity } => shared.ui_note(UiNote { midi: midi.min(127), velocity: velocity.unwrap_or(96.0), on }),
            Command::Lyrics { text } => {
                let syllables = lyrics_to_syllables(&text, g2p());
                {
                    let mut s = settings();
                    s.lyrics = text;
                    s.start_syllable = 0;
                }
                shared.send_lyrics(syllables);
            }
            Command::Cursor { index } => {
                if !shared.playing.load(Ordering::Relaxed) {
                    settings().start_syllable = index;
                }
                shared.edit(|p| p.cursor = Some(index));
            }
            Command::Body { body } => {
                let body = BodyMix::new(body.female, body.child);
                {
                    let mut s = settings();
                    s.body = body;
                    s.f0 = default_f0(body);
                }
                let fs = shared.sample_rate();
                if fs >= MIN_SAMPLE_RATE {
                    shared.send_voice(Engine::prepare_voice(fs, body), body);
                }
                // what a line says depends on the airway saying it
                let speech = settings().speech.clone();
                shared.send_speech(plan_lines(&speech, body, g2p()), false);
            }
            Command::Mode { mode } => {
                settings().mode = mode;
                // Beatbox's ready posture lives in `Core::apply_artic` so switching modes never
                // overwrites Play's host parameters or `Settings.artic`.
                shared.edit(|p| p.mode = Some(mode));
            }
            Command::Artic { tip_free } => {
                // Every Play articulator is a host parameter; only `tip_free` travels here.
                let Some(t) = tip_free else { return };
                settings().tip_free = t;
                self.params.settings.set_tip_free(t);
                shared.edit(|p| p.tip_free = Some(t));
            }
            Command::Source { values } => {
                {
                    let mut s = settings();
                    if let Some(f) = values.f0 {
                        s.f0 = f;
                    }
                    if let Some(v) = values.voiced {
                        s.voiced = v;
                    }
                }
                shared.edit(|p| p.source.merge(&values));
            }
            Command::Hold { on } => shared.edit(|p| p.hold = Some(on)),
            Command::Speech { text, ipa, rate } => {
                // new words start from the first line; a new rate carries on where it was
                let reset = text.is_some() || ipa.is_some();
                let (speech, body) = {
                    let mut s = settings();
                    if let Some(t) = text {
                        s.speech.text = t;
                    }
                    if let Some(i) = ipa {
                        s.speech.ipa = i;
                    }
                    if let Some(r) = rate {
                        s.speech.rate = r.clamp(0.25, 3.0);
                    }
                    if reset {
                        s.speech.start_line = 0;
                    }
                    (s.speech.clone(), s.body)
                };
                shared.send_speech(plan_lines(&speech, body, g2p()), reset);
            }
            Command::SpeechCursor { index } => {
                if !shared.playing.load(Ordering::Relaxed) {
                    settings().speech.start_line = index;
                }
                shared.edit(|p| p.speech_cursor = Some(index));
            }
            Command::Speak => shared.edit(|p| p.speak_next = true),
            Command::StopSpeech => shared.edit(|p| p.stop_speech = true),
            Command::Beat { steps, preset, bpm, swing, playing } => {
                let steps = steps.map(|mut st| {
                    st.truncate(BeatPlayer::MAX_STEPS);
                    st
                });
                {
                    let mut s = settings();
                    if let Some(st) = &steps {
                        s.beat.steps = st.clone();
                        s.beat.preset = preset;
                    }
                    if let Some(b) = bpm {
                        s.beat.bpm = b;
                    }
                    if let Some(w) = swing {
                        s.beat.swing = w;
                    }
                }
                if let Some(st) = steps {
                    shared.send_beat_steps(st);
                }
                shared.edit(|p| {
                    p.beat_bpm = bpm.or(p.beat_bpm);
                    p.beat_swing = swing.or(p.beat_swing);
                    p.beat_playing = playing.or(p.beat_playing);
                });
            }
            Command::BeatHit { id, note, accent } => shared.ui_hit(BeatStep { id: Label::new(&id), note, accent }),
            Command::Mic { on } => {
                settings().beat.mic = on;
                shared.edit(|p| p.mic = Some(on));
            }
            Command::FollowHost { on } => {
                settings().beat.follow = on;
                shared.edit(|p| p.follow_host = Some(on));
            }
            Command::SayIpa { ipa } => {
                let (body, rate) = {
                    let s = settings();
                    (s.body, s.speech.rate)
                };
                shared.send_pad(plan_pad(&ipa, body, rate));
            }
            Command::Param { .. } | Command::ParamEnd { .. } | Command::Grip { .. } | Command::Edit { .. } => {}
        }
    }

    /// The window closed: end what the page can no longer end.
    pub fn close(&self) {
        let open = std::mem::take(&mut self.open_gestures.lock().unwrap_or_else(|e| e.into_inner()).1);
        for id in open {
            self.host.end(&id);
        }
        self.shared.clear_ui_keys();
    }
}
