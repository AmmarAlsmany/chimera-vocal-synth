/**
 * The plugin bridge maps all 16 Play mouth, tongue and throat articulators to host parameters
 * (with Rounding = 1 − lipWidth) and leaves only `tipFree` on the `artic` IPC command.
 */
import { afterEach, expect, test } from "bun:test";
import { ARTIC_PARAMS, clearGestures, currentRevision, gestureOpen, sendToPlugin, setRevision } from "../src/audio/pluginBridge.ts";

const prevWindow = globalThis.window;

afterEach(() => {
  clearGestures();
  if (prevWindow === undefined) delete (globalThis as { window?: unknown }).window;
  else globalThis.window = prevWindow;
});

test("sendToPlugin routes all 16 articulator keys to host parameters and only tipFree to artic", async () => {
  const sent: Record<string, unknown>[] = [];
  (globalThis as unknown as { window: { ipc: { postMessage(m: string): void } } }).window = {
    ipc: { postMessage: (m: string) => sent.push(JSON.parse(m)) },
  };
  setRevision(7);
  expect(currentRevision()).toBe(7);

  sendToPlugin({
    type: "artic",
    values: {
      lipWidth: 0.2,
      lipAp: 1.5,
      lipProt: 0.9,
      jaw: 1.8,
      tbX: 3.5,
      tbY: 7.6,
      ttX: 6.6,
      ttY: 8.8,
      root: -0.4,
      ttCurl: 0.6,
      labiodental: 0.9,
      lateral: 0.4,
      velum: 0.5,
      larynx: -0.7,
      epilarynx: 0.8,
      ventricular: 0.3,
    },
    tipFree: false,
  });

  const params = Object.fromEntries(sent.filter((m) => m.type === "param").map((m) => [m.id, m.value]));
  expect(params.rounding).toBeCloseTo(0.8, 6);
  expect(params.lips_open).toBe(1.5);
  expect(params.lip_protrude).toBe(0.9);
  expect(params.jaw).toBe(1.8);
  expect(params.tongue_x).toBe(3.5);
  expect(params.tongue_y).toBe(7.6);
  expect(params.tongue_tip_x).toBe(6.6);
  expect(params.tongue_tip_y).toBe(8.8);
  expect(params.tongue_root).toBe(-0.4);
  expect(params.tip_curl).toBe(0.6);
  expect(params.labiodental).toBe(0.9);
  expect(params.lateral).toBe(0.4);
  expect(params.soft_palate).toBe(0.5);
  expect(params.larynx).toBe(-0.7);
  expect(params.ring).toBe(0.8);
  expect(params.false_folds).toBe(0.3);
  expect(Object.keys(params)).toHaveLength(16);
  expect(gestureOpen("rounding")).toBe(true);
  expect(gestureOpen("tongue_tip_y")).toBe(true);

  const articMsgs = sent.filter((m) => m.type === "artic");
  expect(articMsgs).toEqual([{ rev: 7, type: "artic", values: {}, tipFree: false }]);

  // Let the 300 ms gesture-end timers fire before tearing down window
  await new Promise((r) => setTimeout(r, 360));
  const ended = sent.filter((m) => m.type === "paramEnd").map((m) => m.id);
  expect(ended).toHaveLength(16);
  expect(gestureOpen("rounding")).toBe(false);
  expect(gestureOpen("tongue_tip_y")).toBe(false);
});

test("clearGestures immediately closes open gestures on restore", () => {
  const sent: Record<string, unknown>[] = [];
  (globalThis as unknown as { window: { ipc: { postMessage(m: string): void } } }).window = {
    ipc: { postMessage: (m: string) => sent.push(JSON.parse(m)) },
  };
  setRevision(3);
  sendToPlugin({ type: "artic", values: { jaw: 1.5, ttY: 8.5 } });
  expect(gestureOpen("jaw")).toBe(true);
  expect(gestureOpen("tongue_tip_y")).toBe(true);
  clearGestures();
  expect(gestureOpen("jaw")).toBe(false);
  expect(gestureOpen("tongue_tip_y")).toBe(false);
  const ended = sent.filter((m) => m.type === "paramEnd").map((m) => m.id).sort();
  expect(ended).toEqual(["jaw", "tongue_tip_y"]);
});

test("ARTIC_PARAMS round-trips every key including Rounding inversion", () => {
  expect(Object.keys(ARTIC_PARAMS)).toHaveLength(16);
  for (const [, map] of Object.entries(ARTIC_PARAMS)) {
    for (const x of [0, 0.25, 0.5, 0.8, 1]) {
      expect(map.fromParam(map.toParam(x))).toBeCloseTo(x, 6);
    }
  }
  expect(ARTIC_PARAMS.lipWidth!.toParam(0.2)).toBeCloseTo(0.8, 6);
  expect(ARTIC_PARAMS.lipWidth!.fromParam(0.8)).toBeCloseTo(0.2, 6);
});
