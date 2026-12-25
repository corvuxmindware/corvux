// @vitest-environment happy-dom
/**
 * Closing the voice memo sheet.
 *
 * Two rules: the microphone never stays on after the sheet is gone, also when
 * it is closed while the phone is still switching the microphone on; and the
 * Android Back button never throws a recording away.
 */
import { render } from "solid-js/web";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const back = vi.hoisted(() => ({ press: () => {} }));
vi.mock("../../src/app/android-back-close", () => ({
  createAndroidBackClose: (_open: () => boolean, close: () => void) => {
    back.press = close;
  },
}));
const saveAudio = vi.hoisted(() => vi.fn());
vi.mock("../../src/lib/attachments", () => ({ saveAudio }));
vi.mock("../../src/components/Toast/Toast", () => ({ toastStore: { show: vi.fn() } }));
vi.mock("../../src/components/Recorder/RecorderBubble", () => ({ default: () => null }));
vi.mock("../../src/stores/roost", () => ({ roostStore: { roostPath: () => "/notes" } }));
vi.mock("../../src/stores/tabs", () => ({
  tabStore: { tabs: () => [], activeTabPath: () => null },
}));

import RecorderSheet from "../../src/components/Recorder/RecorderSheet";
import { createAudioRecorder } from "../../src/lib/audio-recorder";
import { createWavRecorder } from "../../src/lib/wav-recorder";

class Mic {
  live = true;
  getTracks() {
    return [{ stop: () => (this.live = false) }];
  }
}

/** Every microphone handed out, and the requests still waiting for one. */
let mics: Mic[] = [];
let waiting: { allow: () => void; deny: () => void }[] = [];
const liveMics = () => mics.filter((mic) => mic.live).length;
const settle = () => new Promise((done) => setTimeout(done, 0));

class FakeMediaRecorder {
  static isTypeSupported = () => true;
  mimeType = "audio/webm";
  state = "inactive";
  ondataavailable: ((ev: { data: Blob }) => void) | null = null;
  onstop: (() => void) | null = null;
  start() {
    this.state = "recording";
  }
  stop() {
    if (this.state === "inactive") throw new Error("InvalidStateError");
    this.state = "inactive";
    queueMicrotask(() => {
      this.ondataavailable?.({ data: new Blob(["sound"]) });
      this.onstop?.();
    });
  }
}

class FakeAudioContext {
  sampleRate = 48000;
  destination = {};
  node = () => ({
    connect() {},
    disconnect() {},
    gain: { value: 1 },
    frequencyBinCount: 8,
    getByteFrequencyData() {},
  });
  createMediaStreamSource = this.node;
  createAnalyser = this.node;
  createScriptProcessor = this.node;
  createGain = this.node;
  close = async () => {};
}

beforeEach(() => {
  mics = [];
  waiting = [];
  vi.stubGlobal("MediaRecorder", FakeMediaRecorder);
  vi.stubGlobal("AudioContext", FakeAudioContext);
  Object.defineProperty(navigator, "mediaDevices", {
    configurable: true,
    value: {
      getUserMedia: () =>
        new Promise((resolve, reject) => {
          waiting.push({
            allow: () => {
              const mic = new Mic();
              mics.push(mic);
              resolve(mic);
            },
            deny: () => reject(new Error("denied")),
          });
        }),
    },
  });
  saveAudio.mockReset().mockResolvedValue("memo.webm");
});
afterEach(() => vi.unstubAllGlobals());

for (const [name, create] of [
  ["Android and desktop recorder", createAudioRecorder],
  ["iPhone and Mac recorder", createWavRecorder],
] as const) {
  describe(name, () => {
    it("switches the microphone off again when cancelled before it was ready", async () => {
      const recorder = create();
      const started = recorder.start();
      recorder.cancel();
      expect(recorder.state()).toBe("idle");
      waiting[0].allow();
      await started;
      expect([recorder.state(), liveMics()]).toEqual(["idle", 0]);
    });

    it("stays quiet when the microphone is refused after a cancel", async () => {
      const recorder = create();
      const started = recorder.start();
      recorder.cancel();
      waiting[0].deny();
      await started;
      expect([recorder.state(), recorder.error()]).toEqual(["idle", null]);
    });

    it("a late microphone does not disturb the recording started after it", async () => {
      const recorder = create();
      const first = recorder.start();
      recorder.cancel();
      const second = recorder.start();
      waiting[1].allow();
      await second;
      waiting[0].allow();
      await first;
      expect([recorder.state(), mics.map((mic) => mic.live)]).toEqual([
        "recording",
        [true, false],
      ]);
      recorder.cancel();
      await settle();
      expect([recorder.state(), liveMics()]).toEqual(["idle", 0]);
    });
  });
}

describe("voice memo sheet", () => {
  const onClose = vi.fn();
  let host: HTMLElement;
  let unmount = () => {};
  const tap = (label: string) =>
    [...host.querySelectorAll("button")].find((b) => b.textContent!.trim() === label)!.click();

  beforeEach(() => {
    onClose.mockReset().mockImplementation(() => unmount());
    host = document.body.appendChild(document.createElement("div"));
    unmount = render(() => <RecorderSheet onClose={onClose} />, host);
  });
  afterEach(() => {
    unmount();
    host.remove();
  });

  it("Back while the microphone starts closes the sheet and leaves it off", async () => {
    back.press();
    expect(onClose).toHaveBeenCalledOnce();
    waiting[0].allow();
    await settle();
    expect([mics.length, liveMics()]).toEqual([1, 0]);
  });

  it("the sheet going away by itself while the microphone starts leaves it off", async () => {
    unmount();
    waiting[0].allow();
    await settle();
    expect([mics.length, liveMics()]).toEqual([1, 0]);
  });

  it("Back while recording changes nothing", async () => {
    waiting[0].allow();
    await settle();
    back.press();
    expect(onClose).not.toHaveBeenCalled();
    expect(liveMics()).toBe(1);
  });

  it("Back while saving does not close the sheet, and the memo is kept", async () => {
    waiting[0].allow();
    await settle();
    let saved = (_name: string) => {};
    saveAudio.mockReturnValue(new Promise((done) => (saved = done)));
    tap("Stop & Save");
    back.press();
    await settle();
    back.press();
    expect(onClose).not.toHaveBeenCalled();
    saved("memo.webm");
    await settle();
    expect(saveAudio).toHaveBeenCalledOnce();
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("Back closes the sheet when the microphone was refused", async () => {
    waiting[0].deny();
    await settle();
    back.press();
    expect(onClose).toHaveBeenCalledOnce();
  });
});
