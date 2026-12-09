/**
 * The stores' view of the plugin: filled from one snapshot before the first render, then kept up by
 * polling (docs/plugin.md, "One owner for each value"). Only the plugin's editor imports this.
 */
import { engine } from "../audio/AudioEngine.ts";
import { ARTIC_PARAMS, SOURCE_PARAMS, clearGestures, clipboardShortcuts, dbToVolume, gestureOpen, setRevision, type ArticParamMap } from "../audio/pluginBridge.ts";
import { restTip, type ArticKey, type BeatStep, type BodyMix, type HumanArtic, type Syllable, type VoiceSource } from "../wasm/engine.ts";
import { TELE_LABELS, decodeTelemetry } from "../worklet/telemetry.ts";
import { clearPluginNotes, followPluginNote, roll, useSing } from "./singing.ts";
import { followSpoken, useSpeech } from "./speech.ts";
import { useStore } from "./store.ts";

/** Scalars at the head of a `/poll` response: POLL_HEADER in crates/chimera-plugin/src/bridge.rs. */
const POLL_HEADER = 26;
/** Parameters are read every this many frames: about 20 times a second. */
const PARAMS_EVERY = 3;
/** The engine-load readout's window (ms). */
const LOAD_WINDOW = 500;
/** A request gives up after this long (ms): a server that's gone can leave it hanging instead of failing. */
const REQUEST_TIMEOUT = 2000;
/** With no answer for this long (ms), the page says so and polls once a second until there is one. On
 * Linux it's in a browser, and the plugin stops serving it when its window in the DAW closes; elsewhere
 * a host can keep its main thread busy for a while. */
const LOST_AFTER = 3000;
const LOST = "No answer from the plugin. Open its window again.";

type Params = Record<string, number>;

interface Snapshot {
  revision: number;
  syllablesVersion: number;
  settings: { lyrics: string; body: BodyMix; mode: "sing" | "play" | "speak" | "beatbox"; artic: Partial<HumanArtic>; tipFree: boolean; voiced: boolean; f0: number; speech: { text: string; ipa: boolean; rate: number }; beat: { steps: (BeatStep | null)[]; bpm: number; swing: number; preset: string | null; mic: boolean; follow: boolean } };
  params: Params;
  syllables: Syllable[];
  cursor: number;
  speech: SpeechLines;
  speechCursor: number;
  sampleRate: number;
}

interface SpeechLines {
  generation: number;
  lines: string[];
}

/** In a browser, on Linux, the page was opened with a token, which the plugin wants with each request. */
const TOKEN = new URLSearchParams(location.search).get("k");
const HEADERS: HeadersInit = TOKEN ? { "X-Chimera-Token": TOKEN } : {};

/** null: no timeout. Not Infinity, which setTimeout takes as 0. */
async function request(path: string, timeout: number | null = REQUEST_TIMEOUT): Promise<Response> {
  const abort = new AbortController();
  const timer = timeout === null ? undefined : setTimeout(() => abort.abort(), timeout);
  try {
    return await fetch(path, { cache: "no-store", headers: HEADERS, signal: abort.signal });
  } finally {
    clearTimeout(timer);
  }
}

async function getJson<T>(path: string, timeout: number | null = REQUEST_TIMEOUT): Promise<T> {
  const r = await request(path, timeout);
  if (!r.ok) throw new Error(`${path}: HTTP ${r.status}`);
  return (await r.json()) as T;
}

let revision = -1;
let syllablesVersion = -1;
let linesGeneration = -1;

/** The whole state, as a project was saved or restored: nothing the page held survives this. */
function adopt(s: Snapshot): void {
  clearGestures();
  revision = s.revision;
  setRevision(s.revision);
  syllablesVersion = s.syllablesVersion;
  if (s.sampleRate > 0) engine.sampleRate = s.sampleRate;
  const initial = useStore.getInitialState();
  const source = { ...initial.source, f0: s.settings.f0, voiced: s.settings.voiced } as VoiceSource;
  for (const [key, id] of Object.entries(SOURCE_PARAMS)) (source as unknown as Params)[key] = s.params[id];
  // In v2 every Play articulator comes exclusively from host parameters (never `settings.artic`).
  const artic = { ...initial.artic } as HumanArtic;
  for (const [key, map] of Object.entries(ARTIC_PARAMS) as [ArticKey, ArticParamMap][]) {
    if (s.params[map.id] !== undefined) artic[key] = map.fromParam(s.params[map.id]);
  }
  if (s.settings.tipFree) {
    const tip = restTip(artic.jaw, artic.tbX, artic.tbY);
    artic.ttX = tip.x;
    artic.ttY = tip.y;
  }
  const { mic, ...beat } = s.settings.beat;
  useStore.setState({ started: true, mode: s.settings.mode, body: s.settings.body, source, artic, tipFree: s.settings.tipFree, volume: dbToVolume(s.params.gain), hold: false, heldNotes: [], mic, beat: { ...beat, playing: false, following: false, hostBpm: 0 } });
  useSing.setState({ lyrics: s.settings.lyrics, syllables: s.syllables, cursor: s.cursor, vibrato: s.params.vibrato });
  linesGeneration = s.speech.generation;
  const { text, ipa, rate } = s.settings.speech;
  useSpeech.setState({ text, ipa, rate, lines: s.speech.lines, cursor: s.speechCursor });
}

/** Host values, for the parameters not being moved here. */
function followParams(p: Params): void {
  const st = useStore.getState();
  let source: Partial<VoiceSource> | null = null;
  for (const [key, id] of Object.entries(SOURCE_PARAMS)) {
    if (!gestureOpen(id) && p[id] !== (st.source as unknown as Params)[key]) (source ??= {} as Partial<VoiceSource>)[key as "fry"] = p[id];
  }
  let artic: Partial<HumanArtic> | null = null;
  for (const [key, map] of Object.entries(ARTIC_PARAMS) as [ArticKey, ArticParamMap][]) {
    if (st.tipFree && (key === "ttX" || key === "ttY")) continue;
    const raw = p[map.id];
    if (raw === undefined || gestureOpen(map.id)) continue;
    const val = map.fromParam(raw);
    if (val !== st.artic[key]) (artic ??= {} as Partial<HumanArtic>)[key] = val;
  }
  if (st.tipFree) {
    const next = artic ? { ...st.artic, ...artic } : st.artic;
    const tip = restTip(next.jaw, next.tbX, next.tbY);
    if (Math.abs(tip.x - st.artic.ttX) > 1e-6 || Math.abs(tip.y - st.artic.ttY) > 1e-6) {
      (artic ??= {} as Partial<HumanArtic>).ttX = tip.x;
      artic.ttY = tip.y;
    }
  }
  const volume = dbToVolume(p.gain);
  const patch: Partial<ReturnType<typeof useStore.getState>> = {};
  if (source) patch.source = { ...st.source, ...source };
  if (artic) patch.artic = { ...st.artic, ...artic };
  if (!gestureOpen("gain") && volume !== st.volume) patch.volume = volume;
  if (Object.keys(patch).length) useStore.setState(patch);
  if (!gestureOpen("vibrato") && p.vibrato !== useSing.getState().vibrato) useSing.setState({ vibrato: p.vibrato });
}

let analysers: ReturnType<typeof engine.pluginAnalysers> | null = null;
let busy = 0, audio = 0, loadAt = 0;
let frames = 0;
let shownNote = -1;
/** the telemetry's voice clock last seen: it starts again with a new voice */
let lastClock = 0;

async function poll(): Promise<void> {
  const r = await request("/poll");
  const buf = await r.arrayBuffer();
  const h = new Float64Array(buf, 0, POLL_HEADER);
  const [rev, syllables, cursor, sung, note, serial, busyNs, audioNs, , faulted, , female, child, spokenSerial, spokenLine, spokenGeneration, spokenT0, lines, speechCursor, beatStep, beatRunning, beatFollowing, hostBpm, tipFreeNum, samples, n] = h;
  if (n > 0) {
    const { t, nPh, nOr } = decodeTelemetry(new Float64Array(buf, 8 * POLL_HEADER, n), new Uint8Array(buf, 8 * (POLL_HEADER + n), TELE_LABELS));
    // a new voice's clock starts from zero: what's on the roll belongs to the old timeline
    if (t.clock < lastClock) clearPluginNotes();
    lastClock = t.clock;
    engine.receive({ type: "telemetry", t, load: engine.load, body: { female, child }, nPh, nOr, beatStep });
  }
  // the output's samples, after the telemetry and its labels; a slice, because they may not be aligned
  if (samples > 0) {
    const at = 8 * (POLL_HEADER + n) + (n > 0 ? TELE_LABELS : 0);
    analysers?.feed(new Float32Array(buf.slice(at, at + 4 * samples)));
  }
  busy += busyNs;
  audio += audioNs;
  const now = performance.now();
  if (now - loadAt > LOAD_WINDOW && audio > 0) {
    engine.load = busy / audio;
    busy = audio = 0;
    loadAt = now;
  }
  engine.error = faulted ? "The voice engine stopped. Reload the plugin to start it again." : null;

  // a restore replaced everything
  if (rev !== revision) {
    adopt(await getJson<Snapshot>("/state"));
    shownNote = -1;
    return;
  }
  if (syllables !== syllablesVersion) {
    syllablesVersion = syllables;
    useSing.setState({ syllables: await getJson<Syllable[]>("/syllables") });
  }
  if (cursor !== useSing.getState().cursor) useSing.setState({ cursor });
  if (lines !== linesGeneration) {
    linesGeneration = lines;
    useSpeech.setState({ lines: (await getJson<SpeechLines>("/speech")).lines });
  }
  if (speechCursor !== useSpeech.getState().cursor) useSpeech.setState({ cursor: speechCursor });
  void followSpoken(spokenSerial, spokenLine, spokenGeneration, spokenT0);
  const beat = useStore.getState().beat;
  if (beat.playing !== !!beatRunning || beat.following !== !!beatFollowing || beat.hostBpm !== hostBpm) useStore.setState({ beat: { ...beat, playing: !!beatRunning, following: !!beatFollowing, hostBpm } });
  const liveTipFree = tipFreeNum !== 0;
  const curSt = useStore.getState();
  if (liveTipFree !== curSt.tipFree && !gestureOpen("tongue_tip_x") && !gestureOpen("tongue_tip_y")) {
    if (liveTipFree) {
      const tip = restTip(curSt.artic.jaw, curSt.artic.tbX, curSt.artic.tbY);
      useStore.setState({ tipFree: true, artic: { ...curSt.artic, ttX: tip.x, ttY: tip.y } });
    } else {
      useStore.setState({ tipFree: false });
    }
  }
  const clock = engine.voiceClock() ?? 0;
  followPluginNote(note, sung, serial, clock);
  if (note !== shownNote) {
    shownNote = note;
    // the keys set the pitch in Play: the encoder and the readout follow
    const st = useStore.getState();
    if (note >= 0 && st.mode === "play") useStore.setState({ source: { ...st.source, f0: 440 * Math.pow(2, (note - 69) / 12) } });
  }
  if (++frames % PARAMS_EVERY === 0) followParams(await getJson<Params>("/params"));
}

let answered = performance.now();

function loop(): void {
  poll()
    .then(
      () => {
        // a poll sets engine.error itself, which clears LOST
        answered = performance.now();
      },
      (e) => console.error("plugin poll:", e),
    )
    .finally(() => {
      if (performance.now() - answered < LOST_AFTER) {
        requestAnimationFrame(loop);
      } else {
        engine.error = LOST;
        setTimeout(loop, 1000);
      }
    });
}

/** Fill the stores from the plugin and start following it. Await before the first render. */
export async function attachToPlugin(): Promise<void> {
  // for the end-to-end test: what the piano roll holds isn't in the DOM
  (window as unknown as { __chimeraRoll: typeof roll }).__chimeraRoll = roll;
  document.documentElement.classList.add("plugin-page");
  clipboardShortcuts();
  // no timeout: there's no loop yet to try again, and a host busy loading a project may take a while
  adopt(await getJson<Snapshot>("/state", null));
  analysers = engine.pluginAnalysers();
  requestAnimationFrame(loop);
}
