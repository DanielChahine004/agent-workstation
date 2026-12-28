#!/usr/bin/env python3
"""apps/voice/voice_audio.js in the test browser with a stubbed audio device: a frame from the worklet reaches the hooks as 16 kHz
int16 while the call is open; one more frame handed over after close() throws nothing and reaches no hook.

    voice_audio_smoke.py

No server. Runs under a Python with playwright (PAGE_TEST_PYTHON, see run_smoke.sh).
"""
import json, sys
from pathlib import Path

JS = Path(__file__).resolve().parents[2] / "apps" / "voice" / "voice_audio.js"

STUB = """
window.AudioContext = class {
  constructor() { this.sampleRate = 48000; this.currentTime = 0; this.state = "running"; this.audioWorklet = { addModule: async () => {} }; }
  async resume() {} async close() {} createMediaStreamSource() { return { connect() {} }; }
};
window.AudioWorkletNode = class { constructor() { this.port = { onmessage: null }; } };
const track = { stop() {} };
Object.defineProperty(navigator, "mediaDevices", { value: { getUserMedia: async () => ({ getTracks: () => [track], getAudioTracks: () => [track] }) } });
"""

RUN = """async () => {
  const sent = [], levels = [];
  const a = new VoiceAudio({ level: (x) => levels.push(x), send: (b) => sent.push(b.byteLength), start() {}, end() {} });
  await a.open();
  a.capturing = true;
  const hand = a.node.port.onmessage, frame = () => ({ data: new Float32Array(128).fill(0.5) });
  hand(frame());
  const open = { sent: sent.slice(), levels: levels.slice() };
  a.close();
  let late = null;
  try { hand(frame()); } catch (e) { late = e.message; }
  return { open, late, sent_after: sent.length, levels_after: levels.length };
}"""

# 128 samples at 48 kHz are floor(128 / 3) = 42 samples at 16 kHz, 2 bytes each; the RMS of a constant 0.5 is 0.5.
WANT = {"open": {"sent": [84], "levels": [0.5]}, "late": None, "sent_after": 1, "levels_after": 1}


def main():
    from playwright.sync_api import sync_playwright
    with sync_playwright() as p:
        br = p.chromium.launch()
        pg = br.new_page()
        pg.add_script_tag(content=STUB)
        pg.add_script_tag(path=str(JS))
        got = pg.evaluate(RUN)
        br.close()
    print(json.dumps(got))
    return 0 if got == WANT else 1


if __name__ == "__main__":
    sys.exit(main())
