// synced from the voice repo's voice/audio.js at commit c153e929df90412025db23cfc03cce04ac148d48; sha256 8fc9ed7fa9bd7f99b06194c15a0f8b9ce54060d7364bd6d7d4c21a2dc8682eaf; tools/sync_voice_audio.py writes this file, do not edit it here
// Microphone capture and speech playback for one voice call; served at /audio.js for page.html. The workstation dashboard serves
// its own stamped copy (its tools/sync_voice_audio.py), so both pages capture and play the same way.
//   const a = new VoiceAudio({ level(rms), send(buf), start(), end() });   await a.open();   ...   a.close();
// Capture: the device's frames, downsampled to 16 kHz int16 mono; send(buf) gets each frame while a.capturing is true.
// Open mic (a.mode = "open"): an energy threshold calls start() after 6 loud frames and end() after 40 quiet ones; the last 15
// frames before start() are kept (a.takePreroll()). Playback: play(buf) queues 24 kHz int16 mono chunks in order; stop() silences at once.
// Leaving the page (another app in front, screen locked): the optional hook note(what, detail) reports what the phone does to the
// call, what = "page" (hidden | visible), "audio" (the AudioContext's state) or "mic" (muted | unmuted | ended); a stopped
// AudioContext is resumed when the page is visible again. On return, one "mic" report says how long the page was hidden, how many
// microphone frames arrived meanwhile and their peak level (0 frames: the phone froze the capture; level 0: it silenced the microphone). An ended microphone is reported, not replaced.
(() => {
  "use strict";
  const IN_RATE = 16000, OUT_RATE = 24000;
  const WORKLET = `class Tap extends AudioWorkletProcessor { process(i) { if (i[0] && i[0][0]) this.port.postMessage(i[0][0].slice(0)); return true; } }
registerProcessor("tap", Tap);`;

  class VoiceAudio {
    constructor(hooks) {
      for (const k of ["level", "send", "start", "end"]) if (typeof hooks[k] !== "function") throw new Error("VoiceAudio: hook " + k + " is missing");
      if ("note" in hooks && typeof hooks.note !== "function") throw new Error("VoiceAudio: hook note must be a function");
      this.hooks = hooks; this.note = hooks.note || (() => {}); this.mode = "ptt"; this.capturing = false;
      this.ctx = null; this.mic = null; this.node = null; this.sources = []; this.next = 0; this.preroll = []; this.loud = 0; this.quiet = 0;
    }
    async open() {   // throws the browser's own error (e.g. NotAllowedError when the microphone is refused)
      this.ctx = new AudioContext(); await this.ctx.resume();
      this.mic = await navigator.mediaDevices.getUserMedia({ audio: { echoCancellation: true, noiseSuppression: true, channelCount: 1 } });
      await this.ctx.audioWorklet.addModule(URL.createObjectURL(new Blob([WORKLET], { type: "text/javascript" })));
      this.node = new AudioWorkletNode(this.ctx, "tap"); this.node.port.onmessage = (ev) => this.frame(ev.data);
      this.ctx.createMediaStreamSource(this.mic).connect(this.node);
      const ctx = this.ctx, track = this.mic.getAudioTracks()[0];
      this.wake = () => { if (this.ctx === ctx && ctx.state !== "running" && !document.hidden) ctx.resume().catch((e) => this.note("audio", "resume failed: " + e)); };
      ctx.onstatechange = () => { this.note("audio", ctx.state); this.wake(); };
      track.onmute = () => this.note("mic", "muted"); track.onunmute = () => this.note("mic", "unmuted"); track.onended = () => this.note("mic", "ended");
      this.away = null;   // while the page is hidden: { t, frames, peak }, so the report on return says whether the microphone kept delivering sound
      this.seen = () => {
        this.note("page", document.hidden ? "hidden" : "visible");
        if (document.hidden) this.away = { t: performance.now(), frames: 0, peak: 0 };
        else if (this.away) { const w = this.away; this.away = null;
          this.note("mic", "while hidden " + ((performance.now() - w.t) / 1000).toFixed(1) + " s: " + w.frames + " frames, peak level " + w.peak.toFixed(4)); }
        this.wake();
      };
      document.addEventListener("visibilitychange", this.seen);
    }
    close() {
      this.stop();
      if (this.seen) document.removeEventListener("visibilitychange", this.seen);
      if (this.ctx) this.ctx.onstatechange = null;
      if (this.mic) this.mic.getTracks().forEach((t) => { t.onmute = t.onunmute = t.onended = null; });
      this.seen = this.wake = null;
      if (this.mic) this.mic.getTracks().forEach((t) => t.stop());
      if (this.ctx) this.ctx.close();
      this.ctx = this.mic = this.node = null; this.capturing = false; this.preroll = [];
    }
    // ---- playback: chunks play in order; barge-in stops them at once
    playing() { return !!this.ctx && this.next > this.ctx.currentTime; }
    stop() { for (const s of this.sources) { try { s.stop(); } catch (e) {} } this.sources = []; this.next = 0; }
    play(buf) {
      const pcm = new Int16Array(buf), f = new Float32Array(pcm.length);
      for (let i = 0; i < pcm.length; i++) f[i] = pcm[i] / 32768;
      const ab = this.ctx.createBuffer(1, f.length, OUT_RATE); ab.copyToChannel(f, 0);
      const src = this.ctx.createBufferSource(); src.buffer = ab; src.connect(this.ctx.destination);
      const t = Math.max(this.ctx.currentTime + 0.02, this.next); src.start(t); this.next = t + ab.duration;
      this.sources.push(src); src.onended = () => { this.sources = this.sources.filter((x) => x !== src); };
    }
    // ---- capture: the worklet hands 48 kHz (or the device rate) frames; downsample to 16 kHz int16
    to16k(f) {
      const r = this.ctx.sampleRate / IN_RATE, n = Math.floor(f.length / r), out = new Int16Array(n);
      for (let i = 0; i < n; i++) { let s = 0, a = Math.floor(i * r), b = Math.floor((i + 1) * r); for (let j = a; j < b; j++) s += f[j]; out[i] = Math.max(-1, Math.min(1, s / (b - a))) * 32767; }
      return out.buffer;
    }
    takePreroll() { const p = this.preroll; this.preroll = []; return p; }
    frame(f) {
      if (!this.ctx) return;   // one more frame can arrive after close(): nothing to measure it against
      let e = 0; for (const x of f) e += x * x; const rms = Math.sqrt(e / f.length);
      this.hooks.level(rms);
      if (this.away) { this.away.frames++; if (rms > this.away.peak) this.away.peak = rms; }
      const buf = this.to16k(f);
      if (this.capturing) this.hooks.send(buf);
      if (this.mode !== "open") return;
      // Frames are 128 samples (about 2.7 ms at 48 kHz), so every limit below is a time, turned into frames here.
      const fps = this.ctx.sampleRate / f.length;
      const START_S = 0.06, END_S = 1.5, PREROLL_S = 0.4;   // speech starts after 60 ms of sound; ends after 1.5 s of quiet
      this.env = Math.max(rms, (this.env || 0) * Math.pow(0.5, 1 / (0.05 * fps)));   // peak-hold level, halving every 50 ms: gaps inside a word do not count as quiet
      const thr = this.playing() ? 0.06 : 0.02;   // higher while the PC speaks, so its own voice does not barge in
      if (!this.capturing) { this.preroll.push(buf); if (this.preroll.length > PREROLL_S * fps) this.preroll.shift(); }
      if (this.env > thr) { this.loud++; this.quiet = 0; if (!this.capturing && this.loud >= START_S * fps) this.hooks.start(); }
      else { this.loud = 0; this.quiet++; if (this.capturing && this.quiet >= END_S * fps) this.hooks.end(); }
    }
  }
  window.VoiceAudio = VoiceAudio;
})();
