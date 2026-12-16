//! Locating the downloaded models under `~/.loki/models` and building the
//! sherpa-onnx engines from them.

use crate::EarsConfig;
use anyhow::{anyhow, Context, Result};
use sherpa_onnx::{KeywordSpotter, KeywordSpotterConfig, OnlineRecognizer, OnlineRecognizerConfig};
use std::path::{Path, PathBuf};

pub const KWS_DIR: &str = "sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01";
pub const STT_DIR: &str = "sherpa-onnx-nemo-streaming-fast-conformer-ctc-en-80ms-int8";

#[derive(Debug, Clone)]
pub struct Models {
    pub dir: PathBuf,
}

impl Default for Models {
    fn default() -> Self {
        Self { dir: loki_core::loki_home().join("models") }
    }
}

fn s(p: &Path) -> Option<String> {
    Some(p.to_string_lossy().into_owned())
}

/// First file in `dir` whose name starts with `prefix`, ends with `suffix`,
/// preferring names that contain `prefer` (e.g. "int8").
pub(crate) fn find(dir: &Path, prefix: &str, suffix: &str, prefer: &str) -> Result<PathBuf> {
    let mut hits: Vec<PathBuf> = std::fs::read_dir(dir)
        .with_context(|| format!("model folder missing: {}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            let n = p.file_name().unwrap_or_default().to_string_lossy();
            n.starts_with(prefix) && n.ends_with(suffix)
        })
        .collect();
    hits.sort_by_key(|p| !p.file_name().unwrap_or_default().to_string_lossy().contains(prefer));
    hits.into_iter().next().ok_or_else(|| anyhow!("no {prefix}*{suffix} in {}", dir.display()))
}

impl Models {
    pub fn kws_dir(&self) -> PathBuf {
        self.dir.join(KWS_DIR)
    }
    pub fn stt_dir(&self) -> PathBuf {
        self.dir.join(STT_DIR)
    }

    pub(crate) fn keyword_spotter(&self, cfg: &EarsConfig) -> Result<KeywordSpotter> {
        let d = self.kws_dir();
        let mut c = KeywordSpotterConfig::default();
        c.model_config.transducer.encoder = s(&find(&d, "encoder", ".onnx", "int8")?);
        c.model_config.transducer.decoder = s(&find(&d, "decoder", ".onnx", "int8")?);
        c.model_config.transducer.joiner = s(&find(&d, "joiner", ".onnx", "int8")?);
        c.model_config.tokens = s(&d.join("tokens.txt"));
        c.model_config.num_threads = 1;
        c.keywords_threshold = cfg.wake_threshold;
        c.keywords_score = cfg.wake_boost;
        c.keywords_buf = Some(self.keyword_line(&cfg.wake_phrase, cfg.wake_boost, cfg.wake_threshold)?);
        KeywordSpotter::create(&c).ok_or_else(|| anyhow!("could not load the wake-word model from {}", d.display()))
    }

    /// `▁HE Y ▁LO K I :1.5 #0.2 @HEY_LOKI` — the spotter's keyword format.
    pub fn keyword_line(&self, phrase: &str, boost: f32, threshold: f32) -> Result<String> {
        let pieces = crate::bpe::Pieces::load(&self.kws_dir().join("bpe.model"))?.encode(phrase)?;
        let label = phrase.split_whitespace().map(|w| w.to_uppercase()).collect::<Vec<_>>().join("_");
        Ok(format!("{} :{boost} #{threshold} @{label}\n", pieces.join(" ")))
    }

    pub(crate) fn recognizer(&self, cfg: &EarsConfig) -> Result<OnlineRecognizer> {
        let d = self.stt_dir();
        let mut c = OnlineRecognizerConfig::default();
        c.model_config.nemo_ctc.model = s(&find(&d, "model", ".onnx", "int8")?);
        c.model_config.tokens = s(&d.join("tokens.txt"));
        c.model_config.num_threads = cfg.num_threads;
        c.decoding_method = Some("greedy_search".into());
        c.enable_endpoint = true;
        c.rule1_min_trailing_silence = 2.4;
        c.rule2_min_trailing_silence = cfg.endpoint_silence_s;
        c.rule3_min_utterance_length = 20.0;
        OnlineRecognizer::create(&c).ok_or_else(|| anyhow!("could not load the speech-to-text model from {}", d.display()))
    }

    /// Which required files are missing (for a friendly `loki voice doctor`).
    pub fn missing(&self) -> Vec<String> {
        let mut out = vec![];
        for (dir, what) in [(self.kws_dir(), "wake word"), (self.stt_dir(), "speech-to-text")] {
            if !dir.join("tokens.txt").exists() {
                out.push(format!("{what}: {}", dir.display()));
            }
        }
        out
    }
}
