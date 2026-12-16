//! Raw Kokoro timing, no speaker: `cargo run --release -p loki-mouth --example tts_time`.
use sherpa_onnx::{GenerationConfig, OfflineTts, OfflineTtsConfig};
use std::time::Instant;

fn main() {
    loki_mouth::prepare_gpu_runtime();
    let d = loki_core::loki_home().join("models").join(loki_mouth::KOKORO_DIR);
    let p = |f: &str| Some(d.join(f).to_string_lossy().into_owned());
    let mut c = OfflineTtsConfig::default();
    c.model.kokoro.model = p(&std::env::args().nth(1).unwrap_or("model.onnx".into()));
    c.model.kokoro.voices = p("voices.bin");
    c.model.kokoro.tokens = p("tokens.txt");
    c.model.kokoro.lexicon = Some(format!("{},{}", d.join("lexicon-gb-en.txt").display(), d.join("lexicon-us-en.txt").display()));
    c.model.kokoro.length_scale = 1.0;
    c.model.num_threads = 4;
    c.model.provider = Some(loki_mouth::default_provider().into());
    let t = Instant::now();
    let tts = OfflineTts::create(&c).expect("load");
    println!("load {:?} provider {}", t.elapsed(), loki_mouth::default_provider());
    let g = GenerationConfig { sid: loki_mouth::DEFAULT_VOICE, ..Default::default() };
    for text in ["Ready.", "Yes.", "It's three oh seven PM.", "It is three oh seven PM on Wednesday, the sixteenth of December, and all systems are online."] {
        for _ in 0..2 {
            let t = Instant::now();
            let a = tts.generate_with_config(text, &g, None::<fn(&[f32], f32) -> bool>).unwrap();
            let secs = a.samples().len() as f32 / a.sample_rate() as f32;
            println!("{:>6} ms  audio {:.2}s  {text}", t.elapsed().as_millis(), secs);
        }
    }
}
