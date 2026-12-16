//! Loki's mouth: Kokoro TTS (offline) streamed sentence by sentence into
//! the default speaker. The first sentence plays while the rest is still
//! being generated. `Speech::stop()` cuts it off at once (barge-in).

use anyhow::{anyhow, bail, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::SampleFormat;
use sherpa_onnx::{GenerationConfig, LinearResampler, OfflineTts, OfflineTtsConfig};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

pub const KOKORO_DIR: &str = "kokoro-multi-lang-v1_0";

/// Kokoro v1.0 English voices, by speaker id (ids 0–27 of the model's
/// table; a = American, b = British; f/m = female/male).
pub const VOICES: &[&str] = &[
    "af_alloy", "af_aoede", "af_bella", "af_heart", "af_jessica", "af_kore", "af_nicole", "af_nova", "af_river", "af_sarah",
    "af_sky", "am_adam", "am_echo", "am_eric", "am_fenrir", "am_liam", "am_michael", "am_onyx", "am_puck", "am_santa",
    "bf_alice", "bf_emma", "bf_isabella", "bf_lily", "bm_daniel", "bm_fable", "bm_george", "bm_lewis",
];

/// Loki's default voice: bm_george, deep, calm, British.
pub const DEFAULT_VOICE: i32 = 26;

#[derive(Debug, Clone)]
pub struct MouthConfig {
    pub models_dir: PathBuf,
    /// Speaker id (see `VOICES`).
    pub voice: i32,
    /// ONNX provider: "cuda" on GPU builds, else "cpu".
    pub provider: String,
    /// Base speed; `Tone` multiplies it.
    pub speed: f32,
    pub num_threads: i32,
}

impl Default for MouthConfig {
    fn default() -> Self {
        Self { models_dir: loki_core::loki_home().join("models"), voice: DEFAULT_VOICE, provider: default_provider().into(), speed: 1.0, num_threads: 4 }
    }
}

/// Loki's two registers. Kokoro has no pitch control, so tone is pacing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// Clipped and decisive: confirmations, warnings, status.
    Hard,
    /// Slower and warmer: explanations, small talk.
    Soft,
}

impl Tone {
    pub fn speed(self) -> f32 {
        match self {
            Tone::Hard => 1.05,
            Tone::Soft => 0.9,
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "hard" => Some(Tone::Hard),
            "soft" => Some(Tone::Soft),
            _ => None,
        }
    }
}

/// "cuda" when built with `--features gpu`.
pub fn default_provider() -> &'static str {
    if cfg!(feature = "gpu") { "cuda" } else { "cpu" }
}

/// GPU builds: put `~/.loki/gpu/cuda` (cudart ≥ 12.5) and `~/.loki/gpu/cudnn`
/// (cuDNN 9) ahead of PATH; cuBLAS/cuFFT come from the CUDA 12 toolkit.
/// Called by `Mouth::new`.
pub fn prepare_gpu_runtime() {
    if !cfg!(feature = "gpu") {
        return;
    }
    // `cuda` holds a newer cudart (the engine needs ≥ 12.5), `cudnn` cuDNN 9.
    let gpu = loki_core::loki_home().join("gpu");
    let mine: Vec<_> = ["cuda", "cudnn"].iter().map(|d| gpu.join(d)).filter(|d| d.is_dir()).collect();
    if !mine.is_empty() {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut dirs = mine;
        dirs.extend(std::env::split_paths(&path));
        if let Ok(joined) = std::env::join_paths(dirs) {
            // Called at startup, before the engine threads exist.
            std::env::set_var("PATH", joined);
        }
    }
}

pub fn voice_id(name: &str) -> Option<i32> {
    VOICES.iter().position(|v| *v == name).map(|i| i as i32)
}

/// Audio queue shared with the output callback.
#[derive(Default)]
struct Queue {
    samples: VecDeque<f32>,
    /// Utterance id whose first sample has not been played yet.
    awaiting_first: Option<u64>,
}

struct Shared {
    queue: Mutex<Queue>,
    /// Wall-clock ms when utterance `n` first reached the speaker.
    first_audio: Mutex<Vec<(u64, u64)>>,
}

pub struct Mouth {
    tts: Arc<OfflineTts>,
    tts_rate: i32,
    out_rate: u32,
    cfg: MouthConfig,
    shared: Arc<Shared>,
    next_id: AtomicU64,
    stop_player: Arc<AtomicBool>,
    player: Option<JoinHandle<()>>,
    pub device: String,
}

impl Mouth {
    /// Load Kokoro and open the default speaker.
    pub fn new(cfg: MouthConfig) -> Result<Self> {
        prepare_gpu_runtime();
        let tts = Arc::new(load_tts(&cfg)?);
        // Warm-up: the first inference pays for graph setup (and cuDNN
        // autotuning on GPU). Pay it now, not on the first reply.
        let warm = GenerationConfig { sid: cfg.voice, ..Default::default() };
        let _ = tts.generate_with_config("Ready.", &warm, None::<fn(&[f32], f32) -> bool>);
        let tts_rate = tts.sample_rate();
        let shared = Arc::new(Shared { queue: Mutex::new(Queue::default()), first_audio: Mutex::new(vec![]) });
        let stop_player = Arc::new(AtomicBool::new(false));
        let (player, out_rate, device) = spawn_player(shared.clone(), stop_player.clone())?;
        Ok(Self { tts, tts_rate, out_rate, cfg, shared, next_id: AtomicU64::new(1), stop_player, player: Some(player), device })
    }

    /// Start speaking in the default tone. Returns immediately.
    pub fn say(&self, text: &str) -> Speech {
        self.say_tone(text, Tone::Hard)
    }

    /// Start speaking in a tone. Returns immediately.
    pub fn say_tone(&self, text: &str, tone: Tone) -> Speech {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let cancel = Arc::new(AtomicBool::new(false));
        let generated = Arc::new(AtomicBool::new(false));
        let started_ms = loki_core::now_ms();
        let text = text.to_string();
        let tts = self.tts.clone();
        let shared = self.shared.clone();
        let (cancel2, generated2) = (cancel.clone(), generated.clone());
        let (tts_rate, out_rate) = (self.tts_rate, self.out_rate as i32);
        let gen = GenerationConfig { sid: self.cfg.voice, speed: self.cfg.speed * tone.speed(), ..Default::default() };
        {
            let mut q = shared.queue.lock().unwrap();
            q.awaiting_first = Some(id);
        }
        std::thread::Builder::new()
            .name("loki-tts".into())
            .spawn(move || {
                let resampler = (tts_rate != out_rate).then(|| LinearResampler::create(tts_rate, out_rate)).flatten();
                let sink = shared.clone();
                let cancel_cb = cancel2.clone();
                let callback = move |chunk: &[f32], _progress: f32| -> bool {
                    if cancel_cb.load(Ordering::SeqCst) {
                        return false;
                    }
                    let audio = match &resampler {
                        Some(r) => r.resample(chunk, false),
                        None => chunk.to_vec(),
                    };
                    sink.queue.lock().unwrap().samples.extend(audio);
                    true
                };
                let _ = tts.generate_with_config(&speakable(&text), &gen, Some(callback));
                generated2.store(true, Ordering::SeqCst);
            })
            .ok();
        Speech { id, cancel, generated, shared: self.shared.clone(), started_ms }
    }

    /// Say something and wait until it has been played.
    pub fn say_and_wait(&self, text: &str) -> Speech {
        let s = self.say(text);
        s.wait();
        s
    }

    /// Render speech to a WAV file instead of the speaker (tests, demos).
    pub fn render_to_wav(&self, text: &str, voice: i32, path: &str) -> Result<()> {
        let gen = GenerationConfig { sid: voice, speed: 1.0, ..Default::default() };
        let audio = self.tts.generate_with_config(text, &gen, None::<fn(&[f32], f32) -> bool>).ok_or_else(|| anyhow!("TTS failed"))?;
        if !sherpa_onnx::write(path, audio.samples(), audio.sample_rate()) {
            bail!("could not write {path}");
        }
        Ok(())
    }

    pub fn voice_name(&self) -> &str {
        VOICES.get(self.cfg.voice as usize).copied().unwrap_or("?")
    }
}

impl Drop for Mouth {
    fn drop(&mut self) {
        self.stop_player.store(true, Ordering::SeqCst);
        if let Some(t) = self.player.take() {
            let _ = t.join();
        }
    }
}

/// One utterance in flight. Clones control the same utterance.
#[derive(Clone)]
pub struct Speech {
    id: u64,
    cancel: Arc<AtomicBool>,
    generated: Arc<AtomicBool>,
    shared: Arc<Shared>,
    pub started_ms: u64,
}

impl Speech {
    /// Stop now: drop queued audio and stop generating.
    pub fn stop(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        let mut q = self.shared.queue.lock().unwrap();
        q.samples.clear();
        if q.awaiting_first == Some(self.id) {
            q.awaiting_first = None;
        }
    }

    pub fn is_done(&self) -> bool {
        (self.generated.load(Ordering::SeqCst) || self.cancel.load(Ordering::SeqCst)) && self.shared.queue.lock().unwrap().samples.is_empty()
    }

    pub fn was_stopped(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// Block until fully played (or stopped).
    pub fn wait(&self) {
        while !self.is_done() {
            std::thread::sleep(Duration::from_millis(20));
        }
        // Let the device drain its own buffer.
        std::thread::sleep(Duration::from_millis(80));
    }

    /// Wall-clock ms when the first sample reached the speaker, waiting up to `timeout`.
    pub fn first_audio_ms(&self, timeout: Duration) -> Option<u64> {
        let until = std::time::Instant::now() + timeout;
        loop {
            if let Some(&(_, t)) = self.shared.first_audio.lock().unwrap().iter().find(|(id, _)| *id == self.id) {
                return Some(t);
            }
            if std::time::Instant::now() > until || self.cancel.load(Ordering::SeqCst) {
                return None;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

fn load_tts(cfg: &MouthConfig) -> Result<OfflineTts> {
    let d = cfg.models_dir.join(KOKORO_DIR);
    if !d.join("voices.bin").exists() {
        bail!("Kokoro voice model missing in {}", d.display());
    }
    let p = |f: &str| Some(d.join(f).to_string_lossy().into_owned());
    let mut c = OfflineTtsConfig::default();
    c.model.kokoro.model = p("model.onnx");
    c.model.kokoro.voices = p("voices.bin");
    c.model.kokoro.tokens = p("tokens.txt");
    // Engine 2.x phonemizes with a word lexicon; pick the accent of the voice.
    let british = VOICES.get(cfg.voice as usize).is_some_and(|v| v.starts_with('b'));
    // First file wins; the other fills its gaps (gb lacks e.g. "systems").
    let (first, second) = if british { ("lexicon-gb-en.txt", "lexicon-us-en.txt") } else { ("lexicon-us-en.txt", "lexicon-gb-en.txt") };
    c.model.kokoro.lexicon = Some(format!("{},{}", d.join(first).display(), d.join(second).display()));
    c.model.kokoro.length_scale = 1.0;
    c.model.num_threads = cfg.num_threads;
    c.model.provider = Some(cfg.provider.clone());
    // One sentence per callback → the first sentence plays sooner.
    c.max_num_sentences = 1;
    OfflineTts::create(&c).ok_or_else(|| anyhow!("could not load Kokoro TTS from {}", d.display()))
}

fn spawn_player(shared: Arc<Shared>, stop: Arc<AtomicBool>) -> Result<(JoinHandle<()>, u32, String)> {
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(u32, String)>>();
    let t = std::thread::Builder::new().name("loki-speaker".into()).spawn(move || {
        let stream = match open_output(shared) {
            Ok((s, rate, name)) => {
                let _ = ready_tx.send(Ok((rate, name)));
                s
            }
            Err(e) => {
                let _ = ready_tx.send(Err(e));
                return;
            }
        };
        while !stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(50));
        }
        drop(stream);
    })?;
    let (rate, name) = ready_rx.recv().map_err(|_| anyhow!("speaker thread died"))??;
    Ok((t, rate, name))
}

fn open_output(shared: Arc<Shared>) -> Result<(cpal::Stream, u32, String)> {
    let host = cpal::default_host();
    let device = host.default_output_device().ok_or_else(|| anyhow!("no speaker found"))?;
    let name = device.description().map(|d| d.name().to_string()).unwrap_or_else(|_| "default speaker".into());
    let supported = device.default_output_config()?;
    let format = supported.sample_format();
    let config = supported.config();
    let channels = config.channels as usize;
    let rate = config.sample_rate;
    let err = |e| eprintln!("[speaker] stream error: {e}");

    // Pull mono samples from the queue and duplicate them to every channel.
    fn fill<T: Copy>(out: &mut [T], channels: usize, shared: &Shared, conv: impl Fn(f32) -> T, silence: T) {
        let mut q = shared.queue.lock().unwrap();
        let had_audio = !q.samples.is_empty();
        for frame in out.chunks_mut(channels) {
            let s = q.samples.pop_front();
            let v = s.map(&conv).unwrap_or(silence);
            frame.iter_mut().for_each(|x| *x = v);
        }
        if had_audio {
            if let Some(id) = q.awaiting_first.take() {
                drop(q);
                shared.first_audio.lock().unwrap().push((id, loki_core::now_ms()));
            }
        }
    }

    let stream = match format {
        SampleFormat::F32 => device.build_output_stream::<f32, _, _>(
            config,
            move |out, _| fill(out, channels, &shared, |s| s, 0.0),
            err,
            None,
        )?,
        SampleFormat::I16 => device.build_output_stream::<i16, _, _>(
            config,
            move |out, _| fill(out, channels, &shared, |s| (s.clamp(-1.0, 1.0) * 32767.0) as i16, 0),
            err,
            None,
        )?,
        other => bail!("unsupported speaker sample format {other:?}"),
    };
    stream.play()?;
    Ok((stream, rate, name))
}

// ------------------------------------------------------------ text → words

const ONES: [&str; 20] = [
    "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven", "twelve", "thirteen",
    "fourteen", "fifteen", "sixteen", "seventeen", "eighteen", "nineteen",
];
const TENS: [&str; 10] = ["", "", "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety"];

/// 0..999_999_999 in words.
pub fn number_words(n: u64) -> String {
    match n {
        0..=19 => ONES[n as usize].into(),
        20..=99 => {
            let t = TENS[(n / 10) as usize];
            if n % 10 == 0 { t.into() } else { format!("{t} {}", ONES[(n % 10) as usize]) }
        }
        100..=999 => {
            let h = format!("{} hundred", ONES[(n / 100) as usize]);
            if n % 100 == 0 { h } else { format!("{h} and {}", number_words(n % 100)) }
        }
        1_000..=999_999 => {
            let k = format!("{} thousand", number_words(n / 1000));
            match n % 1000 {
                0 => k,
                r if r < 100 => format!("{k} and {}", number_words(r)),
                r => format!("{k} {}", number_words(r)),
            }
        }
        1_000_000..=999_999_999 => {
            let m = format!("{} million", number_words(n / 1_000_000));
            if n % 1_000_000 == 0 { m } else { format!("{m} {}", number_words(n % 1_000_000)) }
        }
        _ => n.to_string().chars().map(|c| ONES[c.to_digit(10).unwrap_or(0) as usize]).collect::<Vec<_>>().join(" "),
    }
}

/// The lexicon has words only: spell out times, numbers and a few symbols.
pub fn speakable(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_ascii_digit() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            let a: String = chars[start..i].iter().collect();
            // h:mm → "three oh seven" / "three o'clock"
            if i + 2 < chars.len() && chars[i] == ':' && chars[i + 1].is_ascii_digit() && chars[i + 2].is_ascii_digit() {
                let m: u64 = chars[i + 1..i + 3].iter().collect::<String>().parse().unwrap_or(0);
                out.push_str(&number_words(a.parse().unwrap_or(0)));
                match m {
                    0 => {}
                    1..=9 => out.push_str(&format!(" oh {}", ONES[m as usize])),
                    _ => out.push_str(&format!(" {}", number_words(m))),
                }
                i += 3;
                continue;
            }
            // 1,234 → 1234 ; 3.5 → three point five
            let mut digits = a;
            while i + 4 <= chars.len() && chars[i] == ',' && chars[i + 1..i + 4].iter().all(|c| c.is_ascii_digit()) {
                digits.extend(&chars[i + 1..i + 4]);
                i += 4;
            }
            out.push_str(&number_words(digits.parse().unwrap_or(0)));
            if i + 1 < chars.len() && chars[i] == '.' && chars[i + 1].is_ascii_digit() {
                out.push_str(" point");
                i += 1;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    out.push(' ');
                    out.push_str(ONES[chars[i].to_digit(10).unwrap() as usize]);
                    i += 1;
                }
            }
            continue;
        }
        match c {
            '%' => out.push_str(" percent"),
            '&' => out.push_str(" and "),
            '+' => out.push_str(" plus "),
            '@' => out.push_str(" at "),
            '*' | '#' | '_' | '`' | '~' | '|' | '<' | '>' | '[' | ']' | '{' | '}' => out.push(' '),
            _ => out.push(c),
        }
        i += 1;
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spells_numbers_and_times() {
        assert_eq!(speakable("It's 3:07 PM."), "It's three oh seven PM.");
        assert_eq!(speakable("It's 12:00 AM"), "It's twelve AM");
        assert_eq!(speakable("Wednesday, 16 December"), "Wednesday, sixteen December");
        assert_eq!(speakable("1,250 files, 99% done"), "one thousand two hundred and fifty files, ninety nine percent done");
        assert_eq!(speakable("version 2.5"), "version two point five");
        assert_eq!(number_words(2026), "two thousand and twenty six");
        assert_eq!(speakable("**bold** & co"), "bold and co");
    }

    #[test]
    fn voice_lookup() {
        assert_eq!(voice_id("bm_george"), Some(26));
        assert_eq!(voice_id("am_adam"), Some(11));
        assert_eq!(voice_id("am_onyx"), Some(17));
        assert_eq!(voice_id("nope"), None);
        assert_eq!(VOICES[MouthConfig::default().voice as usize], "bm_george");
    }
}
