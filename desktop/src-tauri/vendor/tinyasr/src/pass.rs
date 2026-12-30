//! Not upstream: one full-context pass over a clip, for hosts that cut the audio themselves.
//!
//! [`crate::Transcription`] and [`crate::Session`] find the sentences on their own, ending each with a mark ("." or
//! "..."). A host that already cuts at pauses and stitches the pieces by word times needs the bare pass.

use alloc::string::String;
use alloc::vec::Vec;

use crate::context::{BpeEncoder, ContextGraph};
use crate::model::Model;
use crate::session::TAIL;
use crate::text::{show_quotes, spans, units, words};
use crate::{Word, one_lang, par};

/// A recognizer without voice or sentence detection.
pub struct Recognizer {
    asr: Model,
    exec: Option<alloc::sync::Arc<par::Exec>>,
}

/// Phrases to prefer, prepared for one language of one [`Recognizer`].
pub struct Bias(Option<ContextGraph>);

impl Recognizer {
    /// Loads an uncompressed `.tzf`; passes run on up to `threads` threads.
    pub fn load_file(path: &std::path::Path, threads: usize) -> Result<Recognizer, &'static str> {
        let exec = (threads > 1).then(|| alloc::sync::Arc::new(par::Exec::Pool(par::Pool::new(threads))));
        Ok(Recognizer { asr: Model::from_file(path)?, exec })
    }

    /// The codes of the languages the model file names, in its order.
    pub fn langs(&self) -> Vec<&str> {
        self.asr.langs.iter().map(|l| l.code.as_str()).collect()
    }

    /// Upstream's `set_context_phrases` also prefers lower-case and title-case forms and takes 64 phrases; a
    /// dictionary's entries are preferred as they are written, and all of them. A phrase the model's pieces can't spell,
    /// or that is one piece and so well known, is left out. `score`: how strongly, per token.
    pub fn bias(&self, lang: &str, phrases: &[&str], score: f32) -> Result<Bias, String> {
        let lang = one_lang(&self.langs(), lang)?;
        let pieces = &self.asr.pieces;
        if phrases.is_empty() {
            return Ok(Bias(None));
        }
        let bpe = BpeEncoder::new(pieces, self.asr.allowed(lang));
        let mut seqs: Vec<Vec<u32>> = phrases.iter().filter_map(|p| bpe.encode_phrase(p)).filter(|ids| ids.len() > 1).collect();
        seqs.sort_unstable();
        seqs.dedup();
        Ok(Bias((!seqs.is_empty()).then(|| ContextGraph::from_token_seqs(&seqs, pieces.len(), score))))
    }

    /// The words of `audio` (16 kHz mono, at most about 30 s) in `lang`, exactly as the model wrote them.
    /// `bias` must have been made for the same language.
    pub fn decode(&self, audio: &[f32], lang: &str, beam: usize, bias: &Bias) -> Result<Vec<Word>, String> {
        let k = one_lang(&self.langs(), lang)?;
        let info = &self.asr.langs[k];
        // The model writes the last word only once it has heard some silence after it.
        let mut x = Vec::with_capacity(audio.len() + TAIL);
        x.extend_from_slice(audio);
        x.resize(audio.len() + TAIL, 0.0);
        let tokens = par::enter(self.exec.as_ref(), || self.asr.full(&x, k, beam, false, bias.0.as_ref()));
        crate::pool::clear();
        let ws = units(words(&self.asr.pieces, &tokens, 0.0), info.units);
        let times = spans(&ws, 0.0, |_| None);
        Ok(ws.into_iter().zip(times).map(|(w, (start, end))| Word { text: show_quotes(w.w, info), start, end, join: w.join }).collect())
    }
}
