//! Loki's ears: microphone → "Hey Loki" keyword spotter → streaming
//! speech-to-text with endpoint detection. Everything runs offline
//! (sherpa-onnx), on a dedicated thread, and reports `EarEvent`s.
//!
//! Modes:
//! * **Sleeping**: only the keyword spotter runs (cheap). "Hey Loki" → Listening.
//! * **Listening**: streaming STT; partial text as you speak; an endpoint
//!   (trailing silence) produces `Final`.
//!
//! `EarCmd::ListenNow` skips the wake word (used for spoken yes/no).

mod bpe;
mod mic;
mod models;

pub use mic::spawn_mic;
pub use models::Models;

use anyhow::{anyhow, Result};
use sherpa_onnx::{KeywordSpotter, OnlineRecognizer, OnlineStream};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

/// The last keyword timestamp marks the start of its last token; add its length.
const KEYWORD_TAIL_S: f32 = 0.2;

/// Sample rate every model here expects.
pub const SAMPLE_RATE: i32 = 16_000;

#[derive(Debug, Clone)]
pub struct EarsConfig {
    pub models: Models,
    /// Wake phrase in plain words (tokenised by the model's BPE).
    pub wake_phrase: String,
    /// Lower = more sensitive (more false wakes).
    pub wake_threshold: f32,
    /// Higher = easier to trigger.
    pub wake_boost: f32,
    /// Silence after speech that ends an utterance.
    pub endpoint_silence_s: f32,
    /// Give up listening if nothing is said for this long.
    pub listen_timeout_ms: u64,
    pub num_threads: i32,
}

impl EarsConfig {
    pub fn new(models: Models) -> Self {
        Self {
            models,
            wake_phrase: "HEY LOKI".into(),
            wake_threshold: 0.2,
            wake_boost: 1.5,
            endpoint_silence_s: 0.5,
            listen_timeout_ms: 6_000,
            num_threads: 2,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum EarEvent {
    /// The ears are running (device name or "file").
    Ready { source: String },
    /// "Hey Loki" heard.
    Wake { keyword: String, at_ms: u64 },
    /// Now transcribing (after wake word or `ListenNow`).
    Listening,
    /// Text so far.
    Partial(String),
    /// Utterance finished. `speech_end_ms` estimates when you stopped
    /// talking; `final_ms` is when the endpoint fired (both wall clock).
    Final { text: String, speech_end_ms: u64, final_ms: u64 },
    /// Listened but heard nothing.
    NoSpeech,
    /// Input level 0..1 (≈ every 100 ms), for the orb.
    Level(f32),
    /// Audio source ended (file mode).
    Ended,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EarCmd {
    ListenNow { timeout_ms: u64 },
    Sleep,
    Stop,
}

pub struct Ears {
    cmd: Sender<EarCmd>,
    pub events: Receiver<EarEvent>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl Ears {
    /// Listen to the default microphone.
    pub fn start_mic(cfg: EarsConfig) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let (audio_tx, audio_rx) = mpsc::channel();
        let (mic_thread, device) = spawn_mic(audio_tx, stop.clone())?;
        let mut ears = Self::start(cfg, audio_rx, device, stop)?;
        ears.threads.push(mic_thread);
        Ok(ears)
    }

    /// Listen to 16 kHz mono chunks from any source (tests, WAV files).
    pub fn start_source(cfg: EarsConfig, audio: Receiver<Vec<f32>>, name: &str) -> Result<Self> {
        Self::start(cfg, audio, name.to_string(), Arc::new(AtomicBool::new(false)))
    }

    fn start(cfg: EarsConfig, audio: Receiver<Vec<f32>>, source: String, stop: Arc<AtomicBool>) -> Result<Self> {
        let kws = cfg.models.keyword_spotter(&cfg)?;
        let stt = cfg.models.recognizer(&cfg)?;
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let stop2 = stop.clone();
        let t = std::thread::Builder::new().name("loki-ears".into()).spawn(move || {
            let _ = ev_tx.send(EarEvent::Ready { source });
            Pipeline::new(cfg, kws, stt).run(audio, cmd_rx, ev_tx, stop2);
        })?;
        Ok(Self { cmd: cmd_tx, events: ev_rx, stop, threads: vec![t] })
    }

    pub fn command(&self, c: EarCmd) {
        let _ = self.cmd.send(c);
    }

    /// A clone of the command channel (to control the ears from elsewhere).
    pub fn commander(&self) -> Sender<EarCmd> {
        self.cmd.clone()
    }
}

impl Drop for Ears {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.cmd.send(EarCmd::Stop);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

enum Mode {
    Sleeping,
    Listening { deadline_ms: u64, heard: bool },
}

struct Pipeline {
    cfg: EarsConfig,
    kws: KeywordSpotter,
    kws_stream: OnlineStream,
    stt: OnlineRecognizer,
    stt_stream: OnlineStream,
    mode: Mode,
    /// Audio samples fed so far (audio clock).
    fed: u64,
    /// Audio clock when the transcript last changed (≈ last speech).
    last_change: u64,
    text: String,
    level_acc: (f32, usize),
    /// Last ~2 s of audio, so speech right after the wake word isn't lost.
    history: std::collections::VecDeque<f32>,
    /// `fed` when the keyword stream was last reset.
    kws_base: u64,
}

const HISTORY: usize = 2 * SAMPLE_RATE as usize;

fn now_ms() -> u64 {
    loki_core::now_ms()
}

impl Pipeline {
    fn new(cfg: EarsConfig, kws: KeywordSpotter, stt: OnlineRecognizer) -> Self {
        let kws_stream = kws.create_stream();
        let stt_stream = stt.create_stream();
        Self { cfg, kws, kws_stream, stt, stt_stream, mode: Mode::Sleeping, fed: 0, last_change: 0, text: String::new(), level_acc: (0.0, 0), history: Default::default(), kws_base: 0 }
    }

    fn run(mut self, audio: Receiver<Vec<f32>>, cmds: Receiver<EarCmd>, ev: Sender<EarEvent>, stop: Arc<AtomicBool>) {
        loop {
            while let Ok(c) = cmds.try_recv() {
                match c {
                    EarCmd::Stop => return,
                    EarCmd::Sleep => self.sleep(),
                    EarCmd::ListenNow { timeout_ms } => self.listen(&ev, timeout_ms),
                }
            }
            if stop.load(Ordering::SeqCst) {
                return;
            }
            let chunk = match audio.recv_timeout(Duration::from_millis(50)) {
                Ok(c) => c,
                Err(RecvTimeoutError::Timeout) => {
                    self.check_timeout(&ev);
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => {
                    // Source ended: flush whatever was being said.
                    if matches!(self.mode, Mode::Listening { .. }) {
                        self.stt_stream.input_finished();
                        self.decode_stt(&ev);
                        self.finish(&ev);
                    }
                    let _ = ev.send(EarEvent::Ended);
                    return;
                }
            };
            self.fed += chunk.len() as u64;
            self.history.extend(chunk.iter().copied());
            let excess = self.history.len().saturating_sub(HISTORY);
            self.history.drain(..excess);
            self.level(&chunk, &ev);
            match self.mode {
                Mode::Sleeping => self.feed_kws(&chunk, &ev),
                Mode::Listening { .. } => {
                    self.stt_stream.accept_waveform(SAMPLE_RATE, &chunk);
                    self.decode_stt(&ev);
                    if self.stt.is_endpoint(&self.stt_stream) {
                        self.finish(&ev);
                    } else {
                        self.check_timeout(&ev);
                    }
                }
            }
        }
    }

    fn level(&mut self, chunk: &[f32], ev: &Sender<EarEvent>) {
        let sum: f32 = chunk.iter().map(|s| s * s).sum();
        self.level_acc.0 += sum;
        self.level_acc.1 += chunk.len();
        if self.level_acc.1 >= (SAMPLE_RATE as usize) / 10 {
            let rms = (self.level_acc.0 / self.level_acc.1 as f32).sqrt();
            let _ = ev.send(EarEvent::Level((rms * 6.0).min(1.0)));
            self.level_acc = (0.0, 0);
        }
    }

    fn feed_kws(&mut self, chunk: &[f32], ev: &Sender<EarEvent>) {
        self.kws_stream.accept_waveform(SAMPLE_RATE, chunk);
        while self.kws.is_ready(&self.kws_stream) {
            self.kws.decode(&self.kws_stream);
            if let Some(r) = self.kws.get_result(&self.kws_stream) {
                if !r.keyword.is_empty() {
                    if std::env::var_os("LOKI_EARS_DEBUG").is_some() {
                        eprintln!("[kws] fed {:.3}s start {:.3} ts {:?}", self.fed as f32 / SAMPLE_RATE as f32, r.start_time, r.timestamps);
                    }
                    // Where the keyword ended, in samples. Timestamps are
                    // relative to the last reset (fallback: absolute).
                    let last = r.timestamps.last().copied().unwrap_or(0.0) + KEYWORD_TAIL_S;
                    let rel = (last * SAMPLE_RATE as f32) as u64;
                    let end = if self.kws_base + rel <= self.fed { self.kws_base + rel } else { rel.min(self.fed) };
                    self.kws.reset(&self.kws_stream);
                    self.kws_base = self.fed;
                    let _ = ev.send(EarEvent::Wake { keyword: r.keyword, at_ms: now_ms() });
                    self.listen(ev, self.cfg.listen_timeout_ms);
                    // Replay what was said after the keyword (the detector lags ~0.4 s).
                    let hist_start = self.fed - self.history.len() as u64;
                    let from = end.max(hist_start);
                    let tail: Vec<f32> = self.history.iter().skip((from - hist_start) as usize).copied().collect();
                    if !tail.is_empty() {
                        self.stt_stream.accept_waveform(SAMPLE_RATE, &tail);
                        self.decode_stt(ev);
                    }
                    return;
                }
            }
        }
    }

    fn listen(&mut self, ev: &Sender<EarEvent>, timeout_ms: u64) {
        self.stt.reset(&self.stt_stream);
        self.text.clear();
        self.last_change = self.fed;
        self.mode = Mode::Listening { deadline_ms: now_ms() + timeout_ms, heard: false };
        let _ = ev.send(EarEvent::Listening);
    }

    fn sleep(&mut self) {
        self.mode = Mode::Sleeping;
        self.kws.reset(&self.kws_stream);
        self.kws_base = self.fed;
    }

    fn decode_stt(&mut self, ev: &Sender<EarEvent>) {
        while self.stt.is_ready(&self.stt_stream) {
            self.stt.decode(&self.stt_stream);
        }
        let text = self.stt.get_result(&self.stt_stream).map(|r| clean(&r.text)).unwrap_or_default();
        if text != self.text {
            self.last_change = self.fed;
            if let Mode::Listening { heard, .. } = &mut self.mode {
                *heard = !text.is_empty();
            }
            self.text = text.clone();
            if !text.is_empty() {
                let _ = ev.send(EarEvent::Partial(text));
            }
        }
    }

    fn finish(&mut self, ev: &Sender<EarEvent>) {
        let now = now_ms();
        let text = std::mem::take(&mut self.text);
        if text.is_empty() {
            let _ = ev.send(EarEvent::NoSpeech);
        } else {
            // Audio since the last transcript change was (mostly) silence.
            let silence_ms = (self.fed.saturating_sub(self.last_change)) * 1000 / SAMPLE_RATE as u64;
            let _ = ev.send(EarEvent::Final { text, speech_end_ms: now.saturating_sub(silence_ms), final_ms: now });
        }
        self.stt.reset(&self.stt_stream);
        self.sleep();
    }

    fn check_timeout(&mut self, ev: &Sender<EarEvent>) {
        if let Mode::Listening { deadline_ms, heard } = self.mode {
            if !heard && now_ms() > deadline_ms {
                self.text.clear();
                self.finish(ev);
            }
        }
    }
}

/// Model output is upper-case BPE text; make it readable.
fn clean(s: &str) -> String {
    let t = s.trim().to_lowercase();
    t.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Feed a WAV file (any rate) as if it were a live microphone: real-time
/// pacing, 20 ms chunks, resampled to 16 kHz. Optional silence padding.
pub fn wav_source(path: &str, lead_silence_ms: u64, tail_silence_ms: u64, realtime: bool) -> Result<Receiver<Vec<f32>>> {
    let wave = sherpa_onnx::Wave::read(path).ok_or_else(|| anyhow!("cannot read WAV {path}"))?;
    let mut samples = wave.samples().to_vec();
    if wave.sample_rate() != SAMPLE_RATE {
        let r = sherpa_onnx::LinearResampler::create(wave.sample_rate(), SAMPLE_RATE)
            .ok_or_else(|| anyhow!("resampler"))?;
        samples = r.resample(&samples, true);
    }
    let pad = |ms: u64| vec![0.0f32; (ms * SAMPLE_RATE as u64 / 1000) as usize];
    let mut all = pad(lead_silence_ms);
    all.extend(samples);
    all.extend(pad(tail_silence_ms));
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new().name("loki-wav".into()).spawn(move || {
        let chunk = (SAMPLE_RATE / 50) as usize; // 20 ms
        let start = std::time::Instant::now();
        for (i, c) in all.chunks(chunk).enumerate() {
            if realtime {
                let due = Duration::from_millis(i as u64 * 20);
                if let Some(wait) = due.checked_sub(start.elapsed()) {
                    std::thread::sleep(wait);
                }
            }
            if tx.send(c.to_vec()).is_err() {
                return;
            }
        }
    })?;
    Ok(rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_model_text() {
        assert_eq!(clean("  WHAT TIME   IS IT "), "what time is it");
    }
}
