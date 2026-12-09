//! CHIMERA as an audio plugin: MIDI notes sing, speak or beatbox. nih-plug makes it a
//! CLAP plugin and `clap-wrapper` adds VST3 and AUv2 to the same binary. The editor is the system's
//! webview showing the React UI: WKWebView on macOS, WebView2 on Windows, and on Linux the user's web
//! browser. See docs/plugin.md.

use std::io::Read;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LockResult, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Instant;

use chimera::anatomy::human::{ArticKey, NEUTRAL};
use chimera::phonetics::english::EnglishG2P;
use chimera::voice::human_voice::{DEFAULT_SOURCE, SCORE_GLIDE};
use nih_plug::params::persist::PersistentField;
use nih_plug::prelude::*;
use nih_plug::wrapper::state::ParamValue;

pub mod bridge;
#[cfg(target_os = "linux")]
mod browser;
pub mod close_mic;
pub mod core;
#[cfg(any(target_os = "macos", target_os = "windows"))]
mod editor;
pub mod http;
pub mod speech;

use self::core::{BREATH_MAX, Core, Event, MIN_SAMPLE_RATE, Prepared, RING_PARAM_DEF, SETTINGS_VERSION, Settings, Shared, Transport, VoiceParams, artic_param_defs, default_tip};

/// The pronouncing dictionary, parsed once (off the audio thread).
pub fn g2p() -> &'static EnglishG2P {
    static G2P: OnceLock<EnglishG2P> = OnceLock::new();
    G2P.get_or_init(|| {
        static GZ: &[u8] = include_bytes!("../../../public/data/cmudict.txt.gz");
        let mut text = String::new();
        let mut g = EnglishG2P::new();
        if flate2::read::GzDecoder::new(GZ).read_to_string(&mut text).is_ok() {
            g.load_dict(&text);
        }
        g
    })
}

/// `Settings` persisted by nih-plug, paired with a lock-free `AtomicBool` (`tip_pinned`) shared
/// with `Shared`/`Core`.
///
/// Moving `tongue_tip_x` or `tongue_tip_y` from a DAW automation lane can invoke the parameter's
/// callback on the audio thread, where locking `RwLock<Settings>` is forbidden. Sharing one
/// `AtomicBool` (`false` = free, `true` = pinned) between callbacks, `Bridge`, `Core`, `/poll` and
/// `PersistedSettings` ensures save, rendering and editor always observe the same ordered state,
/// and `PersistentField::set` (which nih-plug runs after restoring `state.params`) restores the
/// project's saved `tip_free`.
pub struct PersistedSettings {
    inner: RwLock<Settings>,
    tip_pinned: Arc<AtomicBool>,
}

impl PersistedSettings {
    fn new(tip_pinned: Arc<AtomicBool>) -> Self {
        Self { inner: RwLock::new(Settings::default()), tip_pinned }
    }

    pub fn read(&self) -> LockResult<RwLockReadGuard<'_, Settings>> {
        self.inner.read()
    }

    pub fn write(&self) -> LockResult<RwLockWriteGuard<'_, Settings>> {
        self.inner.write()
    }

    /// Snapshot of `Settings` with the live `tip_free` flag merged in.
    pub fn read_snapshot(&self) -> Settings {
        let mut s = self.inner.read().unwrap_or_else(|e| e.into_inner()).clone();
        s.tip_free = !self.tip_pinned.load(Ordering::Acquire);
        s
    }

    pub fn set_tip_free(&self, free: bool) {
        self.tip_pinned.store(!free, Ordering::Release);
    }

    pub fn tip_free(&self) -> bool {
        !self.tip_pinned.load(Ordering::Acquire)
    }
}

impl PersistentField<'_, Settings> for PersistedSettings {
    fn set(&self, new_value: Settings) {
        let free = new_value.tip_free;
        *self.inner.write().unwrap_or_else(|e| e.into_inner()) = new_value;
        self.tip_pinned.store(!free, Ordering::Release);
    }

    fn map<F, R>(&self, f: F) -> R
    where
        F: Fn(&Settings) -> R,
    {
        let s = self.read_snapshot();
        f(&s)
    }
}

/// Build the instrument from the project, as the host activates or restores it. `None` below
/// [`MIN_SAMPLE_RATE`].
///
/// The transaction comes before reading the settings: a command from the page then either finished
/// first, and is in them, or waits and finds a new revision, and is dropped. Read outside it, an edit
/// landing in between would be saved and shown but never reach the audio thread.
pub fn rebuild(params: &ChimeraParams, shared: &Shared, voice: VoiceParams, fs: f64) -> Option<Core> {
    let _together = shared.transaction();
    let settings = params.settings.read_snapshot();
    let prepared = Prepared::of(&settings, shared);
    shared.restart(fs);
    // below this the airway goes unstable: stay silent rather than refusing to activate, which
    // some hosts' plugin scans treat as an error
    let core = (fs >= MIN_SAMPLE_RATE).then(|| Core::new(fs, &settings, &prepared, voice, shared));
    shared.adopt(prepared);
    core
}

/// The host parameters. Their IDs are permanent once released: saved projects refer to them.
#[derive(Params)]
pub struct ChimeraParams {
    #[id = "gain"]
    pub gain: FloatParam,
    /// vibrato depth on held vowels (cents)
    #[id = "vibrato"]
    pub vibrato: FloatParam,
    #[id = "vibrato_rate"]
    pub vibrato_rate: FloatParam,
    /// lung pressure (cmH2O)
    #[id = "breath"]
    pub breath: FloatParam,
    #[id = "pressed"]
    pub pressed: FloatParam,
    #[id = "bright"]
    pub bright: FloatParam,
    #[id = "breathy"]
    pub breathy: FloatParam,
    #[id = "rough"]
    pub rough: FloatParam,
    #[id = "fry"]
    pub fry: FloatParam,
    #[id = "glide"]
    pub glide: FloatParam,
    /// the singer's ring: the tube narrowed just above the folds
    #[id = "ring"]
    pub ring: FloatParam,
    /// transport start or a loop puts the lyrics back at the start syllable
    #[id = "restart"]
    pub restart: BoolParam,
    /// MIDI channels 1–15 are MPE note channels (lower zone)
    #[id = "mpe"]
    pub mpe: BoolParam,
    /// Play-mode mouth, tongue and throat articulators
    #[id = "rounding"]
    pub rounding: FloatParam,
    #[id = "lips_open"]
    pub lips_open: FloatParam,
    #[id = "lip_protrude"]
    pub lip_protrude: FloatParam,
    #[id = "jaw"]
    pub jaw: FloatParam,
    #[id = "tongue_x"]
    pub tongue_x: FloatParam,
    #[id = "tongue_y"]
    pub tongue_y: FloatParam,
    #[id = "tongue_tip_x"]
    pub tongue_tip_x: FloatParam,
    #[id = "tongue_tip_y"]
    pub tongue_tip_y: FloatParam,
    #[id = "tongue_root"]
    pub tongue_root: FloatParam,
    #[id = "tip_curl"]
    pub tip_curl: FloatParam,
    #[id = "labiodental"]
    pub labiodental: FloatParam,
    #[id = "lateral"]
    pub lateral: FloatParam,
    #[id = "soft_palate"]
    pub soft_palate: FloatParam,
    #[id = "larynx"]
    pub larynx: FloatParam,
    #[id = "false_folds"]
    pub false_folds: FloatParam,
    #[persist = "settings"]
    pub settings: PersistedSettings,
    /// the editor window's size (points)
    #[persist = "window"]
    pub window: RwLock<(u32, u32)>,
}

/// Parse a finite float, rejecting `NaN` and `±inf` (which serialize to JSON `null` and make saved
/// projects unloadable).
fn parse_finite(s: &str) -> Option<f32> {
    s.trim().parse::<f32>().ok().filter(|x| x.is_finite())
}

fn percent(name: &str, default: f64) -> FloatParam {
    FloatParam::new(name, default as f32, FloatRange::Linear { min: 0.0, max: 1.0 })
        .with_unit(" %")
        .with_value_to_string(formatters::v2s_f32_percentage(0))
        .with_string_to_value(Arc::new(|t| parse_finite(t.trim().trim_end_matches(&[' ', '%'])).map(|v| v / 100.0)))
}

fn cm(name: &str, default: f64, min: f32, max: f32, digits: usize) -> FloatParam {
    FloatParam::new(name, default as f32, FloatRange::Linear { min, max })
        .with_unit(" cm")
        .with_value_to_string(formatters::v2s_f32_rounded(digits))
        .with_string_to_value(Arc::new(|t| parse_finite(t.trim().trim_end_matches("cm"))))
}

fn signed_cm(name: &str, default: f64, min: f32, max: f32) -> FloatParam {
    FloatParam::new(name, default as f32, FloatRange::Linear { min, max })
        .with_unit(" cm")
        .with_value_to_string(Arc::new(|v| {
            let r = (v * 10.0).round() / 10.0;
            if r == 0.0 {
                "0.0".to_string()
            } else if r > 0.0 {
                format!("+{r:.1}")
            } else {
                format!("{r:.1}")
            }
        }))
        .with_string_to_value(Arc::new(|t| parse_finite(t.trim().trim_end_matches("cm"))))
}

impl ChimeraParams {
    pub fn with_tip_pinned(tip_pinned: Arc<AtomicBool>) -> Self {
        let s = DEFAULT_SOURCE;
        let (tx, ty) = default_tip();
        let pin_tip = |tp: &Arc<AtomicBool>| {
            let tp = tp.clone();
            Arc::new(move |_: f32| tp.store(true, Ordering::Release))
        };
        Self {
            gain: FloatParam::new("Gain", 0.0, FloatRange::Linear { min: -30.0, max: 12.0 }).with_smoother(SmoothingStyle::Linear(20.0)).with_step_size(0.1).with_unit(" dB"),
            vibrato: FloatParam::new("Vibrato", 35.0, FloatRange::Linear { min: 0.0, max: 120.0 }).with_step_size(1.0).with_unit(" ct"),
            vibrato_rate: FloatParam::new("Vibrato Rate", s.vibrato_rate as f32, FloatRange::Linear { min: 3.5, max: 7.5 }).with_step_size(0.1).with_unit(" Hz"),
            breath: FloatParam::new("Breath", s.pressure as f32, FloatRange::Linear { min: 2.0, max: BREATH_MAX }).with_step_size(0.1).with_unit(" cmH2O"),
            pressed: percent("Pressed", s.tension),
            bright: percent("Bright", s.brightness),
            breathy: percent("Breathy", s.breathiness),
            rough: percent("Rough", s.roughness),
            fry: percent("Fry", s.fry),
            glide: FloatParam::new("Glide", SCORE_GLIDE as f32, FloatRange::Skewed { min: 0.005, max: 0.6, factor: FloatRange::skew_factor(-2.0) }).with_unit(" ms").with_value_to_string(Arc::new(|v| format!("{:.0}", v * 1000.0))).with_string_to_value(Arc::new(|t| t.trim().trim_end_matches("ms").trim().parse::<f32>().ok().map(|v| v / 1000.0))),
            ring: percent("Ring", NEUTRAL.epilarynx),
            restart: BoolParam::new("Restart Lyrics On Play", true),
            mpe: BoolParam::new("MPE", true),
            rounding: percent("Rounding", 1.0 - NEUTRAL.lip_width),
            lips_open: cm("Lips Open", NEUTRAL.lip_ap, -0.4, 2.4, 1),
            lip_protrude: cm("Lip Protrude", NEUTRAL.lip_prot, -0.2, 1.5, 1),
            jaw: cm("Jaw", NEUTRAL.jaw, -0.1, 2.6, 1),
            tongue_x: cm("Tongue X", NEUTRAL.tb_x, 1.0, 4.8, 2),
            tongue_y: cm("Tongue Y", NEUTRAL.tb_y, 4.8, 9.2, 2),
            tongue_tip_x: cm("Tongue Tip X", tx as f64, 3.5, 8.0, 2).with_callback(pin_tip(&tip_pinned)),
            tongue_tip_y: cm("Tongue Tip Y", ty as f64, 5.0, 10.8, 2).with_callback(pin_tip(&tip_pinned)),
            tongue_root: signed_cm("Tongue Root", NEUTRAL.root, -1.0, 1.0),
            tip_curl: percent("Tip Curl", NEUTRAL.tt_curl),
            labiodental: percent("Labiodental", NEUTRAL.labiodental),
            lateral: percent("Lateral", NEUTRAL.lateral),
            soft_palate: FloatParam::new("Soft Palate", NEUTRAL.velum as f32, FloatRange::Linear { min: -0.25, max: 1.4 })
                .with_unit(" cm2")
                .with_value_to_string(formatters::v2s_f32_rounded(2))
                .with_string_to_value(Arc::new(|t| {
                    let s = t.trim();
                    if s.eq_ignore_ascii_case("shut") {
                        Some(NEUTRAL.velum as f32)
                    } else {
                        parse_finite(s.trim_end_matches("cm2").trim_end_matches("cm²"))
                    }
                })),
            larynx: signed_cm("Larynx", NEUTRAL.larynx, -1.6, 1.6),
            false_folds: percent("False Folds", NEUTRAL.ventricular),
            settings: PersistedSettings::new(tip_pinned),
            window: RwLock::new(bridge::WINDOW_DEFAULT),
        }
    }
}

impl Default for ChimeraParams {
    fn default() -> Self {
        Self::with_tip_pinned(Arc::new(AtomicBool::new(false)))
    }
}

impl ChimeraParams {
    pub fn voice(&self) -> VoiceParams {
        VoiceParams {
            vibrato: self.vibrato.value(),
            vibrato_rate: self.vibrato_rate.value(),
            breath: self.breath.value(),
            pressed: self.pressed.value(),
            bright: self.bright.value(),
            breathy: self.breathy.value(),
            rough: self.rough.value(),
            fry: self.fry.value(),
            glide: self.glide.value(),
            ring: self.ring.value(),
            restart: self.restart.value(),
            mpe: self.mpe.value(),
            rounding: self.rounding.value(),
            lips_open: self.lips_open.value(),
            lip_protrude: self.lip_protrude.value(),
            jaw: self.jaw.value(),
            tongue_x: self.tongue_x.value(),
            tongue_y: self.tongue_y.value(),
            tongue_tip_x: self.tongue_tip_x.value(),
            tongue_tip_y: self.tongue_tip_y.value(),
            tongue_root: self.tongue_root.value(),
            tip_curl: self.tip_curl.value(),
            labiodental: self.labiodental.value(),
            lateral: self.lateral.value(),
            soft_palate: self.soft_palate.value(),
            larynx: self.larynx.value(),
            false_folds: self.false_folds.value(),
        }
    }
}

/// Migrate a saved plugin state to the current parameter layout.
///
/// Projects saved with Settings version 1 stored mouth, tongue and throat posture in
/// `Settings.artic`. This moves valid finite entries into the corresponding host parameters
/// (ignoring malformed entries such as `null` without losing sibling fields, and defaulting
/// missing ones to neutral so loading an old project into a modified instance resets to neutral),
/// clears `Settings.artic`, preserves `Settings.tip_free`, and bumps `Settings.version`.
/// Partial states that omit `"settings"` reset `Settings` to default, and out-of-range articulator
/// parameter values are clamped to each parameter's range.
pub fn migrate_state(state: &mut PluginState) {
    let defs = artic_param_defs();
    match state.fields.get("settings").and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok()) {
        Some(serde_json::Value::Object(mut obj)) => {
            let version = obj.get("version").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
            if version < SETTINGS_VERSION {
                let artic_map = obj.get("artic").and_then(|v| v.as_object());
                let read_artic = |key: ArticKey| -> Option<f64> {
                    artic_map.and_then(|m| m.get(ArticKey::NAMES[key.index()])).and_then(|v| v.as_f64()).filter(|x| x.is_finite())
                };
                for def in defs {
                    state.params.entry(def.id.to_string()).or_insert_with(|| {
                        let val = read_artic(def.key).map_or(def.default, |x| def.from_artic(x));
                        ParamValue::F32(val)
                    });
                }
                // `ring` already existed in v1 and always won over `Settings.artic.epilarynx`, so
                // only fall back to `settings.artic` if `ring` was absent from `state.params`.
                state.params.entry(RING_PARAM_DEF.id.to_string()).or_insert_with(|| {
                    let val = read_artic(RING_PARAM_DEF.key).map_or(RING_PARAM_DEF.default, |x| RING_PARAM_DEF.from_artic(x));
                    ParamValue::F32(val)
                });
                obj.insert("artic".to_string(), serde_json::json!({}));
                obj.insert("version".to_string(), serde_json::json!(SETTINGS_VERSION));
                if let Ok(json) = serde_json::to_string(&serde_json::Value::Object(obj)) {
                    state.fields.insert("settings".to_string(), json);
                }
            } else if obj.get("artic").is_some_and(|v| !v.as_object().is_some_and(|m| m.is_empty())) {
                obj.insert("artic".to_string(), serde_json::json!({}));
                if let Ok(json) = serde_json::to_string(&serde_json::Value::Object(obj)) {
                    state.fields.insert("settings".to_string(), json);
                }
            }
        }
        _ => {
            // Absent, non-object, or unparseable `settings` resets `Settings` to default rather
            // than letting a partial load retain the previous project's lyrics, mode or tip pin.
            if let Ok(json) = serde_json::to_string(&Settings::default()) {
                state.fields.insert("settings".to_string(), json);
            }
        }
    }
    // Ensure every new articulator parameter is present (so nih-plug resets omitted params to
    // neutral) and clamp finite out-of-range values to each parameter's range.
    for def in defs {
        match state.params.get_mut(def.id) {
            Some(ParamValue::F32(v)) => {
                *v = if v.is_finite() { v.clamp(def.min, def.max) } else { def.default };
            }
            Some(_) => {}
            None => {
                state.params.insert(def.id.to_string(), ParamValue::F32(def.default));
            }
        }
    }
    if let Some(ParamValue::F32(v)) = state.params.get_mut(RING_PARAM_DEF.id) {
        *v = if v.is_finite() { v.clamp(RING_PARAM_DEF.min, RING_PARAM_DEF.max) } else { RING_PARAM_DEF.default };
    }
}

pub struct Chimera {
    params: Arc<ChimeraParams>,
    shared: Arc<Shared>,
    /// None until active, and below [`MIN_SAMPLE_RATE`]
    core: Option<Core>,
    mono: Vec<f32>,
}

impl Default for Chimera {
    fn default() -> Self {
        let shared = Arc::new(Shared::default());
        shared.callbacks_drive_tip.store(true, Ordering::Relaxed);
        let params = Arc::new(ChimeraParams::with_tip_pinned(shared.tip_pinned.clone()));
        Self { params, shared, core: None, mono: Vec::new() }
    }
}

/// A host note event as the core sees it.
fn core_event(ev: &NoteEvent<()>) -> Option<Event> {
    Some(match *ev {
        NoteEvent::NoteOn { note, velocity, channel, .. } => Event::NoteOn { midi: note, velocity: (velocity * 127.0) as f64, channel },
        NoteEvent::NoteOff { note, .. } => Event::NoteOff { midi: note },
        NoteEvent::Choke { .. } | NoteEvent::MidiCC { cc: 120 | 123, .. } => Event::AllOff,
        NoteEvent::MidiPitchBend { channel, value, .. } => Event::Bend { channel, value },
        NoteEvent::MidiChannelPressure { channel, pressure, .. } => Event::Pressure { channel, value: pressure },
        NoteEvent::PolyPressure { note, pressure, .. } => Event::KeyPressure { midi: note, value: pressure },
        NoteEvent::MidiCC { channel, cc: 74, value, .. } => Event::Slide { channel, value },
        _ => return None,
    })
}

impl Plugin for Chimera {
    const NAME: &'static str = "CHIMERA";
    const VENDOR: &'static str = "CHIMERA";
    const URL: &'static str = "https://github.com/jamesondh/chimera-vocal-synth";
    const EMAIL: &'static str = "";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    const AUDIO_IO_LAYOUTS: &'static [AudioIOLayout] = &[
        AudioIOLayout { main_input_channels: None, main_output_channels: NonZeroU32::new(2), ..AudioIOLayout::const_default() },
        AudioIOLayout { main_input_channels: None, main_output_channels: NonZeroU32::new(1), ..AudioIOLayout::const_default() },
    ];
    const MIDI_INPUT: MidiConfig = MidiConfig::MidiCCs;
    const SAMPLE_ACCURATE_AUTOMATION: bool = false;

    type SysExMessage = ();
    type BackgroundTask = ();

    fn params(&self) -> Arc<dyn Params> {
        self.params.clone()
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn editor(&mut self, _async_executor: AsyncExecutor<Self>) -> Option<Box<dyn Editor>> {
        Some(Box::new(editor::WebEditor::new(self.params.clone(), self.shared.clone())))
    }

    #[cfg(target_os = "linux")]
    fn editor(&mut self, _async_executor: AsyncExecutor<Self>) -> Option<Box<dyn Editor>> {
        Some(Box::new(browser::BrowserEditor::new(self.params.clone(), self.shared.clone())))
    }

    fn filter_state(state: &mut PluginState) {
        migrate_state(state);
    }

    // Runs where the host activates or restores, with `process` held off by nih-plug's plugin lock.
    fn initialize(&mut self, _layout: &AudioIOLayout, config: &BufferConfig, context: &mut impl InitContext<Self>) -> bool {
        let fs = config.sample_rate as f64;
        self.core = rebuild(&self.params, &self.shared, self.params.voice(), fs);
        match &self.core {
            Some(core) => context.set_latency_samples(core.latency_samples()),
            None => nih_error!("CHIMERA needs a sample rate of at least {MIN_SAMPLE_RATE} Hz; it stays silent"),
        }
        self.mono = vec![0.0; config.max_buffer_size as usize];
        true
    }

    fn reset(&mut self) {
        if let Some(core) = self.core.as_mut() {
            core.reset();
        }
    }

    fn process(&mut self, buffer: &mut Buffer, _aux: &mut AuxiliaryBuffers, context: &mut impl ProcessContext<Self>) -> ProcessStatus {
        let started = Instant::now();
        let n = buffer.samples();
        let out = buffer.as_slice();
        let (shared, params) = (self.shared.clone(), self.params.clone());
        let (Some(core), false, true) = (self.core.as_mut(), shared.faulted.load(Ordering::Relaxed), n <= self.mono.len()) else {
            for ch in out.iter_mut() {
                ch.fill(0.0);
            }
            return ProcessStatus::KeepAlive;
        };
        let mono = &mut self.mono[..n];

        let ok = catch_unwind(AssertUnwindSafe(|| {
            let t = context.transport();
            let beats = t.pos_beats();
            let transport = Transport { playing: t.playing, position: beats.or_else(|| t.pos_samples().map(|s| s as f64)), beats, tempo: t.tempo, samples: n };
            core.begin_block(&params.voice(), transport, &shared);
            // Beatbox has latency and the other modes don't: nih-plug tells the host if this changed
            context.set_latency_samples(core.latency_samples());
            // split the block at each event, so notes start on their sample
            let mut at = 0;
            while let Some(ev) = context.next_event() {
                let t = (ev.timing() as usize).min(n);
                if t > at {
                    core.render(&mut mono[at..t]);
                    at = t;
                }
                if let Some(e) = core_event(&ev) {
                    core.event(e);
                }
            }
            if at < n {
                core.render(&mut mono[at..n]);
            }
            core.end_block(n, &shared);
        }));
        // a panic, or a non-finite sample (an unstable airway): silence, for good, rather than
        // sending NaN into the host's mix bus
        if ok.is_err() || !mono.iter().all(|x| x.is_finite()) {
            shared.faulted.store(true, Ordering::Relaxed);
            for ch in out.iter_mut() {
                ch.fill(0.0);
            }
            return ProcessStatus::KeepAlive;
        }

        shared.feed_scope(mono);
        for x in mono.iter_mut() {
            *x *= util::db_to_gain_fast(params.gain.smoothed.next());
        }
        for ch in out.iter_mut() {
            ch.copy_from_slice(mono);
        }
        shared.note_load(started.elapsed().as_nanos() as u64, n);
        ProcessStatus::KeepAlive
    }
}

impl ClapPlugin for Chimera {
    const CLAP_ID: &'static str = "com.github.jamesondh.chimera";
    const CLAP_DESCRIPTION: Option<&'static str> = Some("Physical-modelling singing voice");
    const CLAP_MANUAL_URL: Option<&'static str> = Some(Self::URL);
    const CLAP_SUPPORT_URL: Option<&'static str> = None;
    const CLAP_FEATURES: &'static [ClapFeature] = &[ClapFeature::Instrument, ClapFeature::Synthesizer, ClapFeature::Mono, ClapFeature::Stereo];
}

nih_export_clap!(Chimera);
clap_wrapper::export_vst3!();
clap_wrapper::export_auv2!();
