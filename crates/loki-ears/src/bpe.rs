//! Minimal SentencePiece reader: parses `bpe.model` (protobuf) and splits a
//! phrase into the model's pieces with a Viterbi search over piece scores.
//! Used to turn any wake phrase ("HEY LOKI") into keyword-spotter tokens,
//! so the wake word can be changed without retraining.

use anyhow::{anyhow, bail, Result};
use std::collections::HashMap;
use std::path::Path;

pub struct Pieces {
    score: HashMap<String, f32>,
    max_len: usize,
}

fn varint(buf: &[u8], i: &mut usize) -> Result<u64> {
    let mut v = 0u64;
    let mut shift = 0;
    loop {
        let b = *buf.get(*i).ok_or_else(|| anyhow!("truncated varint"))?;
        *i += 1;
        v |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            return Ok(v);
        }
        shift += 7;
        if shift > 63 {
            bail!("bad varint");
        }
    }
}

/// Iterate (field, wire_type, payload) over one protobuf message.
fn fields(buf: &[u8]) -> Result<Vec<(u64, u8, &[u8], u64)>> {
    let mut out = vec![];
    let mut i = 0;
    while i < buf.len() {
        let key = varint(buf, &mut i)?;
        let (field, wt) = (key >> 3, (key & 7) as u8);
        match wt {
            0 => {
                let v = varint(buf, &mut i)?;
                out.push((field, wt, &buf[0..0], v));
            }
            1 => {
                out.push((field, wt, buf.get(i..i + 8).ok_or_else(|| anyhow!("truncated"))?, 0));
                i += 8;
            }
            2 => {
                let len = varint(buf, &mut i)? as usize;
                out.push((field, wt, buf.get(i..i + len).ok_or_else(|| anyhow!("truncated"))?, 0));
                i += len;
            }
            5 => {
                out.push((field, wt, buf.get(i..i + 4).ok_or_else(|| anyhow!("truncated"))?, 0));
                i += 4;
            }
            other => bail!("unsupported protobuf wire type {other}"),
        }
    }
    Ok(out)
}

impl Pieces {
    pub fn load(path: &Path) -> Result<Self> {
        let buf = std::fs::read(path)?;
        let mut score = HashMap::new();
        for (field, wt, payload, _) in fields(&buf)? {
            if field != 1 || wt != 2 {
                continue; // not a SentencePiece entry
            }
            let mut piece = None;
            let mut sc = 0.0f32;
            let mut kind = 1u64; // NORMAL
            for (f, w, p, v) in fields(payload)? {
                match (f, w) {
                    (1, 2) => piece = Some(String::from_utf8_lossy(p).into_owned()),
                    (2, 5) => sc = f32::from_le_bytes([p[0], p[1], p[2], p[3]]),
                    (3, 0) => kind = v,
                    _ => {}
                }
            }
            // Only NORMAL (1) and USER_DEFINED (4) pieces can appear in text.
            if let Some(p) = piece.filter(|_| kind == 1 || kind == 4) {
                score.insert(p, sc);
            }
        }
        if score.is_empty() {
            bail!("no pieces found in {}", path.display());
        }
        let max_len = score.keys().map(|k| k.chars().count()).max().unwrap_or(1);
        Ok(Self { score, max_len })
    }

    /// Best segmentation of `phrase` (upper-cased, words prefixed with ▁).
    pub fn encode(&self, phrase: &str) -> Result<Vec<String>> {
        let text: String = phrase.split_whitespace().map(|w| format!("\u{2581}{}", w.to_uppercase())).collect();
        let chars: Vec<char> = text.chars().collect();
        let n = chars.len();
        // best[i] = (score, start of last piece) for prefix of length i
        let mut best: Vec<Option<(f32, usize)>> = vec![None; n + 1];
        best[0] = Some((0.0, 0));
        for end in 1..=n {
            for start in end.saturating_sub(self.max_len)..end {
                let Some((prev, _)) = best[start] else { continue };
                let piece: String = chars[start..end].iter().collect();
                if let Some(&s) = self.score.get(&piece) {
                    let total = prev + s;
                    if best[end].is_none_or(|(b, _)| total > b) {
                        best[end] = Some((total, start));
                    }
                }
            }
        }
        if best[n].is_none() {
            bail!("'{phrase}' cannot be spelled with this model's pieces");
        }
        let mut out = vec![];
        let mut end = n;
        while end > 0 {
            let (_, start) = best[end].unwrap();
            out.push(chars[start..end].iter().collect());
            end = start;
        }
        out.reverse();
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_roundtrip() {
        let mut i = 0;
        assert_eq!(varint(&[0xac, 0x02], &mut i).unwrap(), 300);
        assert_eq!(i, 2);
    }

    #[test]
    fn matches_the_models_own_keyword_list() {
        // Uses the real downloaded model when present.
        let d = crate::Models::default().kws_dir();
        let Ok(p) = Pieces::load(&d.join("bpe.model")) else { return };
        assert_eq!(p.encode("hey siri").unwrap().join(" "), "▁HE Y ▁S I RI");
        assert_eq!(p.encode("hello world").unwrap().join(" "), "▁HE LL O ▁WORLD");
        assert!(!p.encode("hey loki").unwrap().is_empty());
    }
}
