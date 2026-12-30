//! TinyASR, Telegram's small speech models, run by its own engine (`vendor/tinyasr`): sherpa-onnx
//! 2.0.4 can't load them. A model covers one to seven languages and must be told which one it is
//! hearing, so when the user hasn't said, TinyLID listens for it among the ones the model has.

use super::local::Word;
use anyhow::{anyhow, Result};
use std::path::Path;

pub const MODEL_FILE: &str = "model.tzf";
pub const LID_FILE: &str = "tinylid.bin";

/// Hypotheses kept while decoding, as for the other transducers (vocabulary needs more than one).
const BEAM: usize = 4;
/// A detected language is kept for the rest of the dictation once it is at least this likely...
const SURE: f32 = 0.6;
/// ...in at least this much audio: on 1 s clips TinyLID is often wrong.
pub const SURE_AFTER: usize = crate::audio::SAMPLE_RATE as usize * 2;

/// How strongly the vocabulary is preferred, per token. In `bench_dev_speech`, 1.6 took names from
/// 26% to 64% right; from 2.0 it wrote "Claude" for "cloud" and "clawed".
pub const HOTWORDS_SCORE: f32 = 1.6;

/// The model writes every quote as « »; these languages do too.
const GUILLEMETS: &[&str] = &["fr", "ru", "uk", "be", "el", "es", "it", "pt", "no", "sq", "hy", "am", "ar", "fa", "kk", "ky", "tg", "tt", "ba", "mn"];

pub struct Tiny {
    asr: tinyasr::Recognizer,
    lid: Option<tinyasr::lid::Model>,
    /// The vocabulary prepared last, with the language and phrases it is for.
    bias: Option<(String, String, tinyasr::Bias)>,
}

/// The language one dictation is in, as far as it has been heard.
#[derive(Default)]
pub struct Heard {
    language: Option<(String, f32)>,
    sure: bool,
}

impl Heard {
    /// Takes a guess that is likely in enough audio, and until then the likeliest so far.
    fn update(&mut self, guess: Option<(String, f32)>, samples: usize) {
        let Some((language, p)) = guess else { return };
        self.sure = p >= SURE && samples >= SURE_AFTER;
        if self.sure || self.language.as_ref().is_none_or(|(_, best)| p >= *best) {
            self.language = Some((language, p));
        }
    }
}

impl Tiny {
    pub fn load(dir: &Path, threads: usize) -> Result<Tiny> {
        let asr = tinyasr::Recognizer::load_file(&dir.join(MODEL_FILE), threads).map_err(|e| anyhow!("{e}. Delete the model and download it again."))?;
        let path = dir.join(LID_FILE);
        let lid = if path.exists() {
            let mut lid = tinyasr::lid::Model::from_file(&path).map_err(|e| anyhow!("{LID_FILE}: {e}. Delete the model and download it again."))?;
            lid.set_threads(threads);
            Some(lid)
        } else {
            None
        };
        Ok(Tiny { asr, lid, bias: None })
    }

    /// `langs`: the catalog's codes for this model. `language`: the user's setting, None to detect.
    fn language(&self, langs: &[&str], language: Option<&str>, heard: &mut Heard, audio: &[f32]) -> String {
        let set = language.filter(|l| langs.contains(l));
        let exact = |l: &str| self.asr.langs().contains(&l);
        match (set, &self.lid) {
            // Without TinyLID the engine takes the model's first variant ("zh": Simplified).
            (Some(l), lid) if lid.is_none() || exact(l) => return l.to_string(),
            (_, Some(lid)) if !heard.sure => {
                let one = set.map(|l| [l]);
                heard.update(lid.detect(audio, one.as_ref().map_or(langs, |l| l.as_slice())), audio.len());
            }
            _ => {}
        }
        heard.language.as_ref().map_or(set.unwrap_or(langs[0]), |(l, _)| l).to_string()
    }

    /// One pass over a clip of at most 20 s. `hotwords`: one phrase per line.
    pub fn decode(&mut self, langs: &[&str], language: Option<&str>, heard: &mut Heard, hotwords: &str, score: f32, audio: &[i16]) -> Result<Vec<Word>> {
        let samples: Vec<f32> = audio.iter().map(|s| *s as f32 / 32768.0).collect();
        let lang = self.language(langs, language, heard, &samples);
        if self.bias.as_ref().is_none_or(|(l, h, _)| *l != lang || h != hotwords) {
            let phrases: Vec<&str> = hotwords.lines().collect();
            let bias = self.asr.bias(&lang, &phrases, score).map_err(|e| anyhow!(e))?;
            self.bias = Some((lang.clone(), hotwords.to_string(), bias));
        }
        let bias = &self.bias.as_ref().expect("prepared").2;
        let words = self.asr.decode(&samples, &lang, BEAM, bias).map_err(|e| anyhow!(e))?;
        let text = |w: String| match lang.as_str() {
            "uz" => uzbek_spelling(&w),
            l if GUILLEMETS.contains(&l) => w,
            _ => w.replace(['«', '»'], "\""),
        };
        Ok(words.into_iter().map(|w| Word { start: w.start, text: format!("{}{}", if w.join { "" } else { " " }, text(w.text)) }).collect())
    }
}

/// The Uzbek model writes the proposed one-letter spellings; people write sh, ch, o' and g'.
fn uzbek_spelling(word: &str) -> String {
    let caps = word.chars().filter(|c| c.is_alphabetic()).count() > 1 && !word.chars().any(char::is_lowercase);
    let mut out = String::with_capacity(word.len());
    for c in word.chars() {
        let spelled = match c {
            'ş' => "sh",
            'ç' => "ch",
            'ö' => "o'",
            'ğ' => "g'",
            'Ş' if caps => "SH",
            'Ş' => "Sh",
            'Ç' if caps => "CH",
            'Ç' => "Ch",
            'Ö' => "O'",
            'Ğ' => "G'",
            _ => "",
        };
        if spelled.is_empty() { out.push(c) } else { out.push_str(spelled) }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uzbek_is_spelled_as_people_write_it() {
        assert_eq!(uzbek_spelling("möljallangan."), "mo'ljallangan.");
        assert_eq!(uzbek_spelling("Çunki"), "Chunki");
        assert_eq!(uzbek_spelling("TOŞKENT"), "TOSHKENT");
    }

    #[test]
    fn a_language_is_kept_once_it_is_likely_in_enough_audio() {
        let guess = |l: &str, p| Some((l.to_string(), p));
        let mut h = Heard::default();
        h.update(None, SURE_AFTER);
        assert!(h.language.is_none() && !h.sure);
        h.update(guess("uk", 0.9), SURE_AFTER / 2);
        assert!(!h.sure, "too little audio");
        h.update(guess("en", 0.5), SURE_AFTER);
        assert_eq!(h.language.as_ref().unwrap().0, "uk", "less likely than before");
        h.update(guess("ru", 0.7), SURE_AFTER);
        assert!(h.sure && h.language.unwrap().0 == "ru");
    }
}
