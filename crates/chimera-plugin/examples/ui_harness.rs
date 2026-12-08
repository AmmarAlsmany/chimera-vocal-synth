//! The plugin's UI without a DAW: the same [`Bridge`] over HTTP, with a real [`Core`] running on a
//! timer (its audio goes nowhere). This is how the UI gets tested on a machine with no Mac and no
//! host: see `tools/plugin-e2e.ts`. Run `bun run build` first, then
//! `cargo run -p chimera-plugin --release --example ui_harness -- 8549`.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chimera_plugin::bridge::{Bridge, GripAction, ParamHost};
use chimera_plugin::core::{Event, SETTINGS_VERSION, Settings, Shared, Transport, VoiceParams, artic_param_defs};
use chimera_plugin::http::{IPC_SHIM, answer};
use chimera_plugin::{ChimeraParams, migrate_state, rebuild};
use nih_plug::params::internals::ParamPtr;
use nih_plug::params::persist::PersistentField;
use nih_plug::prelude::{Params, PluginState};
use nih_plug::wrapper::state::ParamValue;

/// Stands in for a host: parameter values, kept here, and a log the test can read.
struct FakeHost {
    values: Arc<Mutex<HashMap<String, f32>>>,
    /// what the host saw, as "begin id", "end id" or "grip Move"
    log: Arc<Mutex<Vec<String>>>,
    map: HashMap<String, ParamPtr>,
    /// `map`'s pointers point into this
    params: Arc<ChimeraParams>,
}

impl ParamHost for FakeHost {
    fn begin(&self, id: &str) {
        self.log.lock().unwrap().push(format!("begin {id}"));
    }
    fn set(&self, id: &str, plain: f32) {
        // Clamp and snap just as `GuiHost` does through nih-plug.
        // SAFETY: `params` keeps the parameter pointers alive
        let clamped = self.map.get(id).map_or(plain, |p| unsafe { p.preview_plain(p.preview_normalized(plain)) });
        self.values.lock().unwrap().insert(id.to_string(), clamped);
        if id == "tongue_tip_x" || id == "tongue_tip_y" {
            self.params.settings.set_tip_free(false);
        }
    }
    fn end(&self, id: &str) {
        self.log.lock().unwrap().push(format!("end {id}"));
    }
    fn values(&self) -> Vec<(String, f32)> {
        self.values.lock().unwrap().iter().map(|(k, v)| (k.clone(), *v)).collect()
    }
    fn grip(&self, action: GripAction) {
        self.log.lock().unwrap().push(format!("grip {action:?}"));
    }
}

fn voice_params(v: &HashMap<String, f32>) -> VoiceParams {
    let g = |id: &str| v.get(id).copied().unwrap_or(0.0);
    VoiceParams {
        vibrato: g("vibrato"),
        vibrato_rate: g("vibrato_rate"),
        breath: g("breath"),
        pressed: g("pressed"),
        bright: g("bright"),
        breathy: g("breathy"),
        rough: g("rough"),
        fry: g("fry"),
        glide: g("glide"),
        ring: g("ring"),
        restart: g("restart") > 0.5,
        mpe: g("mpe") > 0.5,
        rounding: g("rounding"),
        lips_open: g("lips_open"),
        lip_protrude: g("lip_protrude"),
        jaw: g("jaw"),
        tongue_x: g("tongue_x"),
        tongue_y: g("tongue_y"),
        tongue_tip_x: g("tongue_tip_x"),
        tongue_tip_y: g("tongue_tip_y"),
        tongue_root: g("tongue_root"),
        tip_curl: g("tip_curl"),
        labiodental: g("labiodental"),
        lateral: g("lateral"),
        soft_palate: g("soft_palate"),
        larynx: g("larynx"),
        false_folds: g("false_folds"),
    }
}

/// `seek`'s value when there's nothing to do (a negative f64's bits).
const NO_SEEK: u64 = 0xBFF0_0000_0000_0000;

fn main() {
    let port = std::env::args().nth(1).unwrap_or_else(|| "8549".into());
    let fs = 44100.0;
    let params = Arc::new(ChimeraParams::default());
    let shared = Arc::new(Shared::default());
    // the parameters' defaults, as a host would report them
    // SAFETY: `params` outlives the map
    let param_map: HashMap<String, ParamPtr> = params.param_map().into_iter().map(|(id, p, _)| (id, p)).collect();
    let defaults: HashMap<String, f32> = param_map.iter().map(|(id, p)| (id.clone(), unsafe { p.unmodulated_plain_value() })).collect();
    let log = Arc::new(Mutex::new(Vec::new()));
    let values = Arc::new(Mutex::new(defaults));
    let host = FakeHost { values: values.clone(), log: log.clone(), map: param_map, params: params.clone() };
    let initial = values.lock().unwrap().clone();

    let mut core = rebuild(&params, &shared, voice_params(&initial), fs).expect("a rate the engine runs at");
    let bridge = Arc::new(Bridge::new(params.clone(), shared.clone(), Box::new(host)));
    // a project the test restores (raw Settings JSON), for the audio thread to migrate & rebuild as `initialize` does
    let restore: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    // host-side notes and automation the test sends in, and whether the transport is playing
    let host_events: Arc<Mutex<Vec<Event>>> = Arc::new(Mutex::new(Vec::new()));
    let playing = Arc::new(AtomicBool::new(false));
    // the transport's tempo, and where the test last moved it to (f64 bits)
    let bpm = Arc::new(AtomicU64::new(120f64.to_bits()));
    let seek = Arc::new(AtomicU64::new(NO_SEEK));

    // the audio thread: blocks of 256, in real time
    {
        let (shared, values, host_events, playing, restore, params, bpm, seek) = (shared.clone(), values.clone(), host_events.clone(), playing.clone(), restore.clone(), params.clone(), bpm.clone(), seek.clone());
        std::thread::spawn(move || {
            let mut buf = vec![0.0f32; 256];
            let block = Duration::from_secs_f64(buf.len() as f64 / fs);
            let mut next = Instant::now();
            let mut position = 0.0;
            loop {
                let started = Instant::now();
                if let Some(raw) = restore.lock().unwrap().take()
                    && let Ok(parsed) = serde_json::from_str::<Settings>(&raw)
                {
                    let mut state = PluginState { version: String::new(), params: BTreeMap::new(), fields: BTreeMap::from([("settings".to_string(), raw)]) };
                    let defs = artic_param_defs();
                    {
                        let vals = values.lock().unwrap();
                        for (id, v) in vals.iter() {
                            // A v1 project didn't save the new articulator host parameters: omit them so
                            // `migrate_state` populates them from `settings.artic` (or neutral).
                            if parsed.version < SETTINGS_VERSION && defs.iter().any(|d| d.id == id) {
                                continue;
                            }
                            state.params.insert(id.clone(), ParamValue::F32(*v));
                        }
                    }
                    migrate_state(&mut state);
                    let restored_list: Vec<(String, f32)> = {
                        let mut vals = values.lock().unwrap();
                        for (id, v) in &state.params {
                            if let ParamValue::F32(x) = v {
                                vals.insert(id.clone(), *x);
                            }
                        }
                        vals.iter().map(|(k, v)| (k.clone(), *v)).collect()
                    };
                    if let Some(migrated) = state.fields.get("settings").and_then(|j| serde_json::from_str::<Settings>(j).ok()) {
                        params.settings.set(migrated);
                    }
                    let voice = voice_params(&values.lock().unwrap());
                    if let Some(rebuilt) = rebuild(&params, &shared, voice, fs) {
                        *shared.restored_params.lock().unwrap() = restored_list;
                        core = rebuilt;
                    }
                }
                let voice = voice_params(&values.lock().unwrap());
                let on = playing.load(Ordering::Relaxed);
                let tempo = f64::from_bits(bpm.load(Ordering::Relaxed));
                let jump = f64::from_bits(seek.swap(NO_SEEK, Ordering::Relaxed));
                if jump >= 0.0 {
                    position = jump;
                }
                if !on {
                    position = 0.0;
                }
                core.begin_block(&voice, Transport { playing: on, position: Some(position), beats: Some(position), tempo: Some(tempo), samples: buf.len() }, &shared);
                if on {
                    position += buf.len() as f64 / fs * tempo / 60.0;
                }
                for e in host_events.lock().unwrap().drain(..) {
                    core.event(e);
                }
                core.render(&mut buf);
                core.end_block(buf.len(), &shared);
                shared.feed_scope(&buf);
                shared.note_load(started.elapsed().as_nanos() as u64, buf.len());
                next += block;
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
            }
        });
    }

    let server = tiny_http::Server::http(format!("127.0.0.1:{port}")).expect("port in use?");
    println!("ui harness on http://127.0.0.1:{port}/");
    for mut req in server.incoming_requests() {
        let url = req.url().split('?').next().unwrap_or("/").to_string();
        match url.as_str() {
            // the test acting as the host
            "/test/note" | "/test/off" | "/test/bend" => {
                let mut body = String::new();
                let _ = req.as_reader().read_to_string(&mut body);
                let x: f64 = body.trim().parse().unwrap_or(60.0);
                let ev = match url.as_str() {
                    "/test/note" => Event::NoteOn { midi: x as u8, velocity: 96.0, channel: 0 },
                    "/test/off" => Event::NoteOff { midi: x as u8 },
                    _ => Event::Bend { channel: 0, value: x as f32 },
                };
                host_events.lock().unwrap().push(ev);
                let _ = req.respond(tiny_http::Response::empty(204));
            }
            "/test/play" | "/test/stop" => {
                playing.store(url == "/test/play", Ordering::Relaxed);
                let _ = req.respond(tiny_http::Response::empty(204));
            }
            "/test/tempo" | "/test/seek" => {
                let mut body = String::new();
                let _ = req.as_reader().read_to_string(&mut body);
                let x: f64 = body.trim().parse().unwrap_or(0.0);
                if url == "/test/tempo" { &bpm } else { &seek }.store(x.to_bits(), Ordering::Relaxed);
                let _ = req.respond(tiny_http::Response::empty(204));
            }
            "/test/param" => {
                let mut body = String::new();
                let _ = req.as_reader().read_to_string(&mut body);
                if let Some((id, v)) = body.split_once('=') {
                    values.lock().unwrap().insert(id.to_string(), v.parse().unwrap_or(0.0));
                    if id == "tongue_tip_x" || id == "tongue_tip_y" {
                        params.settings.set_tip_free(false);
                    }
                }
                let _ = req.respond(tiny_http::Response::empty(204));
            }
            "/test/restore" => {
                let mut body = String::new();
                let _ = req.as_reader().read_to_string(&mut body);
                if serde_json::from_str::<Settings>(&body).is_ok() {
                    *restore.lock().unwrap() = Some(body);
                }
                let _ = req.respond(tiny_http::Response::empty(204));
            }
            "/test/gestures" => {
                let text = log.lock().unwrap().join("\n");
                let _ = req.respond(tiny_http::Response::from_string(text));
            }
            "/test/close" => {
                bridge.close();
                let _ = req.respond(tiny_http::Response::empty(204));
            }
            // `/ipc` and the page, as the editor on Linux serves them
            _ => answer(&bridge, req, IPC_SHIM, None),
        }
    }
}
