//! Offline speech recognition with sherpa-onnx, and with TinyASR's own engine for its models
//! (`tiny`). Models are downloaded on demand, mostly from the sherpa-onnx GitHub releases, and kept
//! loaded after first use (loading takes 0.1–10 s).

use super::tiny::{self, Tiny};
use super::Request;
use crate::audio::SAMPLE_RATE;
use anyhow::{anyhow, Context, Result};
use futures_util::StreamExt;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// How a model's files map onto sherpa-onnx's recognizer settings.
#[derive(Clone, Copy)]
enum Family {
    /// sherpa-onnx's four-file int8 export of Moonshine.
    Moonshine,
    /// File prefix, e.g. "turbo" for turbo-encoder.int8.onnx.
    Whisper(&'static str),
    SenseVoice,
    /// NVIDIA NeMo transducers: Parakeet TDT, FastConformer, GigaAM.
    NemoTransducer,
    /// icefall Zipformer transducers; the files carry a checkpoint suffix like "epoch-99-avg-1".
    Zipformer(&'static str),
    NemoCtc,
    Dolphin,
    Omnilingual,
    Canary,
    Qwen3,
    Cohere,
    /// Telegram's TinyASR, not run by sherpa-onnx: the model's file name on Hugging Face.
    TinyAsr(&'static str),
}

pub struct ModelInfo {
    pub id: &'static str,
    pub name: &'static str,
    pub archive: &'static str,
    /// Download size.
    pub size_mb: u32,
    pub languages: &'static str,
    pub description: &'static str,
    /// ISO 639-1 codes (639-3 when there is none; Cantonese is "yue"), matched against the spoken-language setting.
    pub langs: &'static [&'static str],
    /// Languages this model is a top pick for.
    pub recommended: &'static [&'static str],
    /// Where the `<archive>.tar.bz2` is hosted, when not on sherpa-onnx's GitHub releases.
    pub host: Option<&'static str>,
    family: Family,
    /// SHA-256 of the archive: GitHub's release asset digest, or for older uploads the release's checksum.txt.
    /// TinyASR: of its compressed model file.
    sha256: &'static str,
}

const NONE: &[&str] = &[];
const EN: &[&str] = &["en"];
const EUROPEAN: &[&str] = &["bg", "hr", "cs", "da", "nl", "en", "et", "fi", "fr", "de", "el", "hu", "it", "lv", "lt", "mt", "pl", "pt", "ro", "sk", "sl", "es", "sv", "ru", "uk"];
/// Where Parakeet Ultra is the pick: its languages without a dedicated or better small model.
const ULTRA_PICKS: &[&str] = &["hr", "cs", "da", "nl", "et", "fi", "fr", "de", "it", "mt", "pl", "pt", "ro", "es", "sv", "uk"];
const WHISPER: &[&str] = &[
    "en", "zh", "de", "es", "ru", "ko", "fr", "ja", "pt", "tr", "pl", "ca", "nl", "ar", "sv", "it", "id", "hi", "fi", "vi", "he", "uk", "el", "ms", "cs",
    "ro", "da", "hu", "ta", "no", "th", "ur", "hr", "bg", "lt", "la", "mi", "ml", "cy", "sk", "te", "fa", "lv", "bn", "sr", "az", "sl", "kn", "et", "mk",
    "br", "eu", "is", "hy", "ne", "mn", "bs", "kk", "sq", "sw", "gl", "mr", "pa", "si", "km", "sn", "yo", "so", "af", "oc", "ka", "be", "tg", "sd", "gu",
    "am", "yi", "lo", "uz", "fo", "ht", "ps", "tk", "nn", "mt", "sa", "lb", "my", "bo", "tl", "mg", "as", "tt", "haw", "ln", "ha", "ba", "jv", "su",
];
const EAST_ASIAN: &[&str] = &["zh", "en", "ja", "ko", "yue"];
const CANARY: &[&str] = &["en", "de", "es", "fr"];
const COHERE: &[&str] = &["en", "fr", "de", "it", "es", "pt", "el", "nl", "pl", "zh", "ja", "ko", "vi", "ar"];
const QWEN3: &[&str] = &[
    "zh", "en", "yue", "ar", "de", "fr", "es", "pt", "id", "it", "ko", "ru", "th", "vi", "ja", "tr", "hi", "ms", "nl", "sv", "da", "fi", "pl", "cs", "tl",
    "fa", "el", "hu", "mk", "ro",
];
const DOLPHIN: &[&str] = &[
    "zh", "ja", "th", "ru", "ko", "id", "vi", "yue", "hi", "ur", "ms", "uz", "ar", "fa", "bn", "ta", "te", "ug", "gu", "my", "tl", "kk", "or", "ne", "mn",
    "km", "jv", "lo", "si", "ps", "pa", "kab", "ba", "ks", "tg", "su", "mr", "ky", "az",
];
/// The best-known of Omnilingual's 1,600+ languages.
const OMNILINGUAL: &[&str] = &[
    "en", "zh", "yue", "ja", "ko", "vi", "th", "id", "ms", "tl", "ar", "fa", "ur", "hi", "bn", "ta", "te", "mr", "gu", "kn", "ml", "pa", "or", "as", "ne",
    "sd", "ks", "ps", "tr", "az", "uz", "kk", "ky", "tg", "tk", "mn", "ug", "ru", "uk", "be", "bg", "sr", "hr", "sl", "sk", "cs", "pl", "de", "fr", "es",
    "pt", "it", "nl", "sv", "da", "no", "fi", "et", "lv", "lt", "hu", "ro", "el", "mt", "is", "ga", "cy", "eu", "ca", "gl", "he", "am", "ha", "yo", "ig",
    "zu", "xh", "so", "sw", "my", "km", "lo", "si", "jv", "su", "ceb", "tt", "ba", "ka", "hy", "mai", "bho", "brx", "kok", "doi", "mni",
];
/// Where Whisper Turbo is the pick: languages with no stronger model here.
const TURBO_PICKS: &[&str] = &["tr", "ms", "tl", "ca"];
/// Indian languages where Omnilingual 1B is the pick.
const OMNILINGUAL_PICKS: &[&str] = &["ta", "kn", "ml", "ne"];

/// Scripts Whisper spells with many tokens per second of speech; see `transcribe_blocking`.
const TOKEN_HEAVY: &[&str] = &["hi", "bn", "ta", "te", "kn", "ml", "mr", "gu", "pa", "ur", "ne", "as", "or", "sa", "si", "my", "km", "lo", "th", "am", "ka", "hy", "bo"];

/// Our int8 ONNX export of Trelis/tara, pinned to the uploaded revision.
const TARA_HOST: &str = "https://huggingface.co/mtr1920/sherpa-onnx-whisper-tara-int8/resolve/fac80907a471779e9012c121df5a2464635f0da8";

/// TinyASR's models at the revision that put them under Apache-2.0; they were GPL-3.0 before.
const TINYASR_HOST: &str = "https://huggingface.co/TelegramMessenger/TinyASR/resolve/0b8ad96c026b90e3d47e20fa2b3d7b0c87a68239/models";
/// TinyLID, which tells a TinyASR model's languages apart, with its SHA-256.
const TINYLID: (&str, &str) = ("tinylid.bin.gz", "40237963d6012b31ac8a62a3efe887f0a1a1a07ed6dd99bf0b3e48b739029876");

const RELEASES: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models";

const TINYASR: &str = "Telegram's 2026 model: small, very fast and light on memory, with punctuation.";

#[allow(clippy::too_many_arguments)]
const fn tiny(id: &'static str, name: &'static str, file: &'static str, size_mb: u32, languages: &'static str, langs: &'static [&'static str], recommended: &'static [&'static str], sha256: &'static str) -> ModelInfo {
    ModelInfo { id, name, archive: id, size_mb, languages, description: TINYASR, langs, recommended, host: Some(TINYASR_HOST), family: Family::TinyAsr(file), sha256 }
}

/// Only models whose licences allow commercial use: Moonshine's non-English models and some
/// NVIDIA ones (e.g. Portuguese FastConformer) are non-commercial and must not be added.
pub const MODELS: &[ModelInfo] = &[
    // English
    ModelInfo { id: "moonshine-tiny-en", name: "Moonshine Tiny", archive: "sherpa-onnx-moonshine-tiny-en-int8", size_mb: 103, languages: "English", description: "Fastest. Good for short English dictation on any CPU.", langs: EN, recommended: NONE, host: None, family: Family::Moonshine, sha256: "d5fe6ec4334fef36255b2a4010412cad4c007e33103fec62fb5d17cad88086f2" },
    ModelInfo { id: "moonshine-base-en", name: "Moonshine Base", archive: "sherpa-onnx-moonshine-base-en-int8", size_mb: 251, languages: "English", description: "More accurate English, still faster than real time on laptops.", langs: EN, recommended: NONE, host: None, family: Family::Moonshine, sha256: "21870cecaa2e44e4e2bf63e02d1072bed183ccd10284871353bd9d24dad14e5e" },
    ModelInfo { id: "parakeet-110m-en", name: "Parakeet TDT 110M", archive: "sherpa-onnx-nemo-parakeet_tdt_transducer_110m-en-36000-int8", size_mb: 108, languages: "English", description: "Small, very fast English with punctuation and capitalization.", langs: EN, recommended: NONE, host: None, family: Family::NemoTransducer, sha256: "f628312e9fdf8686374cb01a69425c41732529d540860311f16f37cbc32cfe9b" },
    ModelInfo { id: "parakeet-v2-en", name: "Parakeet TDT 0.6B v2", archive: "sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8", size_mb: 482, languages: "English", description: "Very accurate English with punctuation and capitalization.", langs: EN, recommended: NONE, host: None, family: Family::NemoTransducer, sha256: "6fc4426b54aa549a0019b8a75b8dea59164e71790a37ac56a045ad57f915f714" },
    ModelInfo { id: "parakeet-unified-en", name: "Parakeet Unified 0.6B", archive: "sherpa-onnx-nemo-parakeet-unified-en-0.6b-int8-non-streaming", size_mb: 501, languages: "English", description: "NVIDIA's 2026 English model: very accurate, with punctuation and capitalization.", langs: EN, recommended: EN, host: None, family: Family::NemoTransducer, sha256: "99f63605b3a85a54c250c0869670a687b7d6598a47bf2421515e1f839a76e150" },
    ModelInfo { id: "distil-whisper-v3.5", name: "Distil-Whisper Large v3.5", archive: "sherpa-onnx-whisper-distil-large-v3.5", size_mb: 528, languages: "English", description: "Whisper Large accuracy on English at a fraction of the cost; robust to accents and noise.", langs: EN, recommended: NONE, host: None, family: Family::Whisper("distil-large-v3.5"), sha256: "ec874c7346d24ef8063e05430ede616d66d80a410360283099d0bdf659187b1d" },
    ModelInfo { id: "canary-180m", name: "Canary 180M Flash", archive: "sherpa-onnx-nemo-canary-180m-flash-en-es-de-fr-int8", size_mb: 153, languages: "English, German, Spanish, French", description: "Small NVIDIA model with punctuation. Set your spoken language; it uses English otherwise.", langs: CANARY, recommended: NONE, host: None, family: Family::Canary, sha256: "7a38ed8b13f014ad632b09ff8d22e0c6f1359dd046af9235d281dfae841b9ab9" },
    ModelInfo { id: "cohere-transcribe", name: "Cohere Transcribe 2B", archive: "sherpa-onnx-cohere-transcribe-14-lang-int8-2026-04-01", size_mb: 1699, languages: "14 languages", description: "Very accurate. Large and slow on CPU; set your spoken language (English otherwise).", langs: COHERE, recommended: NONE, host: None, family: Family::Cohere, sha256: "bd582588d50685a795dcd2807ab77e11361b8312d96c53884682def45ab4206d" },
    // European
    ModelInfo { id: "parakeet-v3", name: "Parakeet TDT 0.6B v3", archive: "sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8", size_mb: 488, languages: "25 European languages", description: "Multilingual European model with automatic language detection.", langs: EUROPEAN, recommended: NONE, host: None, family: Family::NemoTransducer, sha256: "a2bc508667e1016024d4a335627c1f3d866a0b9e70a2279fed299b18e756e3d1" },
    ModelInfo { id: "parakeet-ultra", name: "Parakeet Ultra 0.6B", archive: "sherpa-onnx-nemo-parakeet-tdt-0.6b-ultra-int8", size_mb: 487, languages: "25 European languages", description: "Moondream's retrained Parakeet v3 (2026): more accurate than v3 in every language tested.", langs: EUROPEAN, recommended: ULTRA_PICKS, host: None, family: Family::NemoTransducer, sha256: "d216b71d7f628b3f2f2a20ee7ead39ff0b075984959eb4bf6ddf8dc8da737c09" },
    ModelInfo { id: "fastconformer-de", name: "FastConformer German", archive: "sherpa-onnx-nemo-transducer-stt_de_fastconformer_hybrid_large_pc-int8", size_mb: 108, languages: "German", description: "Small dedicated German model with punctuation.", langs: &["de"], recommended: NONE, host: None, family: Family::NemoTransducer, sha256: "73b3cce9f94a19fc04bc54b55abd576b622e3925a84ddd554a95e5984bc11677" },
    ModelInfo { id: "fastconformer-es", name: "FastConformer Spanish", archive: "sherpa-onnx-nemo-fast-conformer-transducer-es-1424-int8", size_mb: 107, languages: "Spanish", description: "Small dedicated Spanish model.", langs: &["es"], recommended: NONE, host: None, family: Family::NemoTransducer, sha256: "d6d29ffd560c366da1b177b71e79d8733a9a9910dd1ace282d9bfae94e056210" },
    ModelInfo { id: "gigaam-v3-ru", name: "GigaAM v3", archive: "sherpa-onnx-nemo-transducer-punct-giga-am-v3-russian-2025-12-16", size_mb: 170, languages: "Russian", description: "Sber's Russian model with punctuation; preferred over Whisper Large v3 in blind tests.", langs: &["ru"], recommended: NONE, host: None, family: Family::NemoTransducer, sha256: "f9620a0099019c6afcee26525ef9ed3297fa50dd5691c1902af0c948fc1a470b" },
    ModelInfo { id: "gigaam-v4-ru", name: "GigaAM v4", archive: "sherpa-onnx-nemo-transducer-punct-giga-am-v4-ru-en-2026-11-28", size_mb: 167, languages: "Russian, English", description: "Sber's late-2026 Russian model with punctuation: fewer mistakes than v3, and it keeps English words.", langs: &["ru", "en"], recommended: &["ru"], host: None, family: Family::NemoTransducer, sha256: "e4221f872c942dd8b552df3c855eb7a7a01ab11893a0aceae7578bef2b5b2b23" },
    // Many languages
    ModelInfo { id: "whisper-tiny", name: "Whisper Tiny", archive: "sherpa-onnx-whisper-tiny", size_mb: 116, languages: "99 languages", description: "Smallest multilingual Whisper: a quick way to try any language.", langs: WHISPER, recommended: NONE, host: None, family: Family::Whisper("tiny"), sha256: "c46116994e539aa165266d96b325252728429c12535eb9d8b6a2b10f129e66b1" },
    ModelInfo { id: "whisper-base", name: "Whisper Base", archive: "sherpa-onnx-whisper-base", size_mb: 208, languages: "99 languages", description: "Multilingual Whisper, small and quick.", langs: WHISPER, recommended: NONE, host: None, family: Family::Whisper("base"), sha256: "911b2083efd7c0dca2ac3b358b75222660dc09fb716d64fbfc417ba6c99ff3de" },
    ModelInfo { id: "whisper-small", name: "Whisper Small", archive: "sherpa-onnx-whisper-small", size_mb: 639, languages: "99 languages", description: "Multilingual Whisper with better accuracy.", langs: WHISPER, recommended: NONE, host: None, family: Family::Whisper("small"), sha256: "486a46afbb7ba798507190ffe02fea2dd726049af212e774537efac6afb210a6" },
    ModelInfo { id: "whisper-turbo", name: "Whisper Large v3 Turbo", archive: "sherpa-onnx-whisper-turbo", size_mb: 564, languages: "99 languages", description: "Best speed-to-accuracy of the Whisper models; needs a fast CPU.", langs: WHISPER, recommended: TURBO_PICKS, host: None, family: Family::Whisper("turbo"), sha256: "b11acbbcd660b44a8e0df33724feb5aaa709cf65668f2823d59f656312544f22" },
    ModelInfo { id: "whisper-large-v3", name: "Whisper Large v3", archive: "sherpa-onnx-whisper-large-v3", size_mb: 1068, languages: "99 languages", description: "The most accurate Whisper, and the slowest: best on a fast desktop CPU.", langs: WHISPER, recommended: NONE, host: None, family: Family::Whisper("large-v3"), sha256: "2d0e134b3b5fc4a0533baf24a0c9d473b629aa47f030af0a165a05f461df7a03" },
    ModelInfo { id: "qwen3-asr", name: "Qwen3-ASR 0.6B", archive: "sherpa-onnx-qwen3-asr-0.6B-int8-2026-03-25", size_mb: 878, languages: "30 languages", description: "Alibaba's 2026 model: detects the language and adds punctuation. Slower on CPU.", langs: QWEN3, recommended: &["zh"], host: None, family: Family::Qwen3, sha256: "393f8a14e2f5fb96746aaab342997a40641001fbd5bf9592a080a8329178ee96" },
    ModelInfo { id: "omnilingual-300m", name: "Omnilingual ASR 300M", archive: "sherpa-onnx-omnilingual-asr-1600-languages-300M-ctc-v2-int8-2026-02-05", size_mb: 292, languages: "1,600+ languages", description: "Meta's model for over 1,600 languages, including Indian and African languages most models miss.", langs: OMNILINGUAL, recommended: NONE, host: None, family: Family::Omnilingual, sha256: "951b32409aade32bd525310bb39e9666773ba3fc611a39e817f620936d76c631" },
    ModelInfo { id: "omnilingual-1b", name: "Omnilingual ASR 1B", archive: "sherpa-onnx-omnilingual-asr-1600-languages-1B-ctc-v2-int8-2026-02-05", size_mb: 787, languages: "1,600+ languages", description: "The larger, more accurate Omnilingual: about 1% character errors on Tamil, Telugu and Kannada in our tests.", langs: OMNILINGUAL, recommended: OMNILINGUAL_PICKS, host: None, family: Family::Omnilingual, sha256: "f4deae6e6cbf4ca785b89eaa3836156581208bf977ea2e6d7ae84d7efcfc3a40" },
    // Asian languages
    ModelInfo { id: "tara", name: "Tara by Trelis", archive: "sherpa-onnx-whisper-tara-int8", size_mb: 1043, languages: "Hindi, English", description: "Trelis Research's 2026 Hindi model built on Whisper Large v3: state of the art on Hindi benchmarks and strong on English. Hinglish comes out in Devanagari. Slow on CPU.", langs: &["hi", "en"], recommended: &["hi"], host: Some(TARA_HOST), family: Family::Whisper("tara"), sha256: "222520da0687a5847ff5157cf7cc7a9d218efdf44b3119e4c22732b6833f6efb" },
    ModelInfo { id: "dolphin-small", name: "Dolphin Small", archive: "sherpa-onnx-dolphin-small-ctc-multi-lang-int8-2025-04-02", size_mb: 191, languages: "40 Asian languages", description: "Built for Asian languages: Hindi, Bengali, Tamil, Telugu, Marathi, Urdu, Thai and more. No English.", langs: DOLPHIN, recommended: NONE, host: None, family: Family::Dolphin, sha256: "7346b00ffe42396fff5c96d11892f0d4d72ac11418d47c5a8ada2b0f6ac8d27b" },
    ModelInfo { id: "dolphin-base", name: "Dolphin Base", archive: "sherpa-onnx-dolphin-base-ctc-multi-lang-int8-2025-04-02", size_mb: 80, languages: "40 Asian languages", description: "Smaller, faster Dolphin.", langs: DOLPHIN, recommended: NONE, host: None, family: Family::Dolphin, sha256: "6f23da2303c3c2e5fa6445c450fa2a7133cd57e3da070ae5f97ab9e0dfbb4a54" },
    ModelInfo { id: "sense-voice", name: "SenseVoice Small", archive: "sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2024-07-17", size_mb: 163, languages: "Chinese, English, Japanese, Korean, Cantonese", description: "Very fast multilingual model for East Asian languages.", langs: EAST_ASIAN, recommended: &["yue"], host: None, family: Family::SenseVoice, sha256: "7d1efa2138a65b0b488df37f8b89e3d91a60676e416f515b952358d83dfd347e" },
    ModelInfo { id: "parakeet-ja", name: "Parakeet TDT-CTC 0.6B Japanese", archive: "sherpa-onnx-nemo-parakeet-tdt_ctc-0.6b-ja-35000-int8", size_mb: 489, languages: "Japanese", description: "NVIDIA's dedicated Japanese model with punctuation.", langs: &["ja"], recommended: &["ja"], host: None, family: Family::NemoCtc, sha256: "4b0a800ef29f4f4c8667339bf6f60d5bfdc2852ddc9dc5741aea65b6f8d1306b" },
    ModelInfo { id: "zipformer-vi", name: "Zipformer Vietnamese", archive: "sherpa-onnx-zipformer-vi-int8-2025-04-20", size_mb: 60, languages: "Vietnamese", description: "Small dedicated Vietnamese model trained on 70,000 hours. Writes capitals only, without punctuation.", langs: &["vi"], recommended: NONE, host: None, family: Family::Zipformer("epoch-12-avg-8"), sha256: "48d0fdc9b3515eb9b00c4dfec2883207ee5ebe5c95b1959e7afce87fc3391938" },
    // TinyASR (`tiny`): 37 of its 38 models; en-fa made twice the word errors of fa in Persian. Picks: docs/TESTING.md.
    tiny("tinyasr-en-ru-uk", "TinyASR English, Russian, Ukrainian", "en-ru-uk.tzf.gz", 38, "3 languages", &["en", "ru", "uk"], NONE, "5215d4e6c90b9c119f1267862d83833ba5b6ea9c28c5df4ebefe4265e26f2f53"),
    tiny("tinyasr-en-es-it-pt", "TinyASR English, Spanish, Italian, Portuguese", "en-es-it-pt.tzf.gz", 37, "4 languages", &["en", "es", "it", "pt"], NONE, "7f2dcfcf16abd076769291aff538afa48ae08697c1ec69b90c7b9896f28b2e20"),
    tiny("tinyasr-fr-de", "TinyASR French, German", "fr-de.tzf.gz", 37, "2 languages", &["fr", "de"], NONE, "bad824503ae2250abab9004e36e863746e540209e01200a2294314e185a6b226"),
    tiny("tinyasr-pl-cs-sk", "TinyASR Polish, Czech, Slovak", "pl-cs-sk.tzf.gz", 36, "3 languages", &["pl", "cs", "sk"], &["sk"], "66ecf9a7b787e9dc77e8b1eb56357e38f309101ea8c531825b34961f8da891fd"),
    tiny("tinyasr-nl-sv-no-da-is-af", "TinyASR Dutch, Swedish, Norwegian, Danish, Icelandic, Afrikaans", "nl-sv-no-da-is-af.tzf.gz", 43, "6 languages", &["nl", "sv", "no", "da", "is", "af"], &["is", "af"], "f3953e13b986071c11fc333ae6d9ca973fc0a67e9364fb5203e4ac7082e8d234"),
    tiny("tinyasr-bg-sr-hr-bs-sl-mk", "TinyASR Bulgarian, Serbian, Croatian, Bosnian, Slovenian, Macedonian", "bg-sr-hr-bs-sl-mk.tzf.gz", 41, "6 languages", &["bg", "sr", "hr", "bs", "sl", "mk"], &["bg", "sr", "bs", "sl", "mk"], "5a0818f88129b4ca15a6e5684901329a056661d9b8b8025d69ac8bb242d9d189"),
    tiny("tinyasr-hu-fi-et", "TinyASR Hungarian, Finnish, Estonian", "hu-fi-et.tzf.gz", 42, "3 languages", &["hu", "fi", "et"], &["hu"], "1a9748a89206e1dd0d34111d36e9c26e6ce81118da9258287601adcaaebca353"),
    tiny("tinyasr-lt-lv", "TinyASR Lithuanian, Latvian", "lt-lv.tzf.gz", 41, "2 languages", &["lt", "lv"], &["lt", "lv"], "908d833e27a77289c20ff114b9567e45836d33eb7b79af037df649906b7d6991"),
    tiny("tinyasr-ro-sq", "TinyASR Romanian, Albanian", "ro-sq.tzf.gz", 41, "2 languages", &["ro", "sq"], NONE, "3ded1e7a2330cf38ebabbf1521d90f91ab6f3c32fbf01be009910fc190546d91"),
    tiny("tinyasr-el", "TinyASR Greek", "el.tzf.gz", 36, "Greek", &["el"], &["el"], "d3f8672c1908d2bcc34c92ee33b32ea89deea0c0e94559b923d5b4a7f3cc2361"),
    tiny("tinyasr-be", "TinyASR Belarusian", "be.tzf.gz", 37, "Belarusian", &["be"], &["be"], "550c75a2e67f7d9a8f9a294a30d174ea3d4e6823035ce7905581f034c406f744"),
    tiny("tinyasr-tr-az", "TinyASR Turkish, Azerbaijani", "tr-az.tzf.gz", 36, "2 languages", &["tr", "az"], &["az"], "8c24de3262e4615cb0734a32be7ebf9e48eaddf60d9a9bfd4f95d16bb0691a78"),
    tiny("tinyasr-ar", "TinyASR Arabic", "ar.tzf.gz", 32, "Arabic", &["ar"], &["ar"], "ab77dcb6a17fd2b4b0d0ecf1534f6b1147ab28dbabcd6e5a4c4340bdd5eeb4e3"),
    tiny("tinyasr-he", "TinyASR Hebrew", "he.tzf.gz", 38, "Hebrew", &["he"], &["he"], "dcda824d137c690816796803af6dfccaab82beb3a1d9387e446803b12aa2d365"),
    tiny("tinyasr-fa", "TinyASR Persian", "fa.tzf.gz", 36, "Persian", &["fa"], &["fa"], "88dce8f9af55e337f325834222808017fe5764a35e5a8ac52375b4779808e71f"),
    tiny("tinyasr-ku", "TinyASR Kurdish", "ku.tzf.gz", 41, "Kurdish", &["ku"], NONE, "142e1985f19571e75761fecd7d40d27d67f6c21090e4245cdebbb28205b08ae8"),
    tiny("tinyasr-ka-hy", "TinyASR Georgian, Armenian", "ka-hy.tzf.gz", 41, "2 languages", &["ka", "hy"], &["ka", "hy"], "28977ea8f4dae34968e1bc8f717dc8c34773fdbad97e5991c4fa369e22e5d73b"),
    tiny("tinyasr-kk-ky", "TinyASR Kazakh, Kyrgyz", "kk-ky.tzf.gz", 42, "2 languages", &["kk", "ky"], &["kk", "ky"], "9af0bc3bb49824d7c5e02a9f81118b19d5d8984af75479a8ab18e8e0ccc7bd12"),
    tiny("tinyasr-uz", "TinyASR Uzbek", "uz.tzf.gz", 35, "Uzbek", &["uz"], &["uz"], "28593eb4d94907077162a508c3953913e25ee1ae7e1c49888812e86e4a955546"),
    tiny("tinyasr-tg", "TinyASR Tajik", "tg.tzf.gz", 37, "Tajik", &["tg"], &["tg"], "362f72d70df36b7c7dfeb78b440165d2c3035468dcb39eed0997aa371ebe2f69"),
    tiny("tinyasr-tk", "TinyASR Turkmen", "tk.tzf.gz", 37, "Turkmen", &["tk"], NONE, "17c8a03f92f6a80f3d20536fea81b685b8fe801f7b2226c767cf0f27fb27c967"),
    tiny("tinyasr-tt-ba", "TinyASR Tatar, Bashkir", "tt-ba.tzf.gz", 42, "2 languages", &["tt", "ba"], NONE, "3417ec872ce7cd9fff0935534a01d788d05b66d5c3e1b6c84f2b46d020442052"),
    tiny("tinyasr-mn", "TinyASR Mongolian", "mn.tzf.gz", 37, "Mongolian", &["mn"], &["mn"], "4ad0c074a4996f2e7de27a96504b5967fb53dc218b1c701c7c7b34d87f50f295"),
    tiny("tinyasr-hi-mr-ur", "TinyASR Hindi, Marathi, Urdu", "hi-mr-ur.tzf.gz", 36, "3 languages", &["hi", "mr", "ur"], &["mr", "ur"], "e3e961db0dfb0fc7508b70015280a1e7aae97d5a458840ca08b7d475e59a94ed"),
    tiny("tinyasr-bn", "TinyASR Bengali", "bn.tzf.gz", 36, "Bengali", &["bn"], &["bn"], "acf676cdf33b97072f83224a5af7af105f1a4d86d7e448b6a4afc5d387cba791"),
    tiny("tinyasr-gu-bn-pa-si-or-as", "TinyASR Gujarati, Bengali, Punjabi, Sinhala, Odia, Assamese", "gu-bn-pa-si-or-as.tzf.gz", 43, "6 languages", &["gu", "bn", "pa", "si", "or", "as"], &["gu", "pa", "or", "as"], "5199fb8981ed019731d7baa1b078043607814b9c10ee76f0ef741a4583d9c83d"),
    tiny("tinyasr-ta-te-kn-ml", "TinyASR Tamil, Telugu, Kannada, Malayalam", "ta-te-kn-ml.tzf.gz", 43, "4 languages", &["ta", "te", "kn", "ml"], &["te"], "650a602c38c3472f0edc7aed79419fa059dc1b8887dc2e49e2333503add04853"),
    tiny("tinyasr-zh", "TinyASR Chinese", "zh.tzf.gz", 38, "Chinese", &["zh"], NONE, "533cd1ccf30fc6f4e0308dfa81f80f0323bacc51a927c1850a24e7a8e176bb59"),
    tiny("tinyasr-yue", "TinyASR Cantonese", "yue.tzf.gz", 40, "Cantonese", &["yue"], NONE, "8e7cce5aed5c546930259bb7f0eb5073b72194c2a403775b5b30e00c32fec29e"),
    tiny("tinyasr-ja", "TinyASR Japanese", "ja.tzf.gz", 39, "Japanese", &["ja"], NONE, "a45ae9ceefd835f445129186d305162ee40a2c7603b2c8bd762e4a51cbb303d7"),
    tiny("tinyasr-ko", "TinyASR Korean", "ko.tzf.gz", 38, "Korean", &["ko"], &["ko"], "90628502ceb88b0d06f7d47a0d01f2a2c5be7ff5df940050c8a58837396a24f0"),
    tiny("tinyasr-vi", "TinyASR Vietnamese", "vi.tzf.gz", 37, "Vietnamese", &["vi"], &["vi"], "57435cb0ccc03aabd571b15fe550dcb5474f7abc75d4e7f541aaa7d5cf6d25fe"),
    tiny("tinyasr-th-lo", "TinyASR Thai, Lao", "th-lo.tzf.gz", 41, "2 languages", &["th", "lo"], &["th", "lo"], "0293cfe94a3a344c308365e348570427d6436f7bcc737da961d69eedc4c2b7d8"),
    tiny("tinyasr-id-ms", "TinyASR Indonesian, Malay", "id-ms.tzf.gz", 36, "2 languages", &["id", "ms"], &["id"], "5f4dc3a9a59b4ffbac3dfcef3cbd487c1859cb3967f38c1400e7a85230ae7eac"),
    tiny("tinyasr-en-km", "TinyASR Khmer, English", "en-km.tzf.gz", 35, "2 languages", &["km", "en"], &["km"], "3c967ecf85208ef859f8610084df306b844f01a82f072aeda1413f960774d590"),
    tiny("tinyasr-my", "TinyASR Burmese", "my.tzf.gz", 36, "Burmese", &["my"], &["my"], "d0deec7b8c745e5f66424c3b98e745d300b0c5f881372a040216dfcbdffda7ce"),
    tiny("tinyasr-am", "TinyASR Amharic", "am.tzf.gz", 37, "Amharic", &["am"], &["am"], "51a75b6df8bdc1b1d220015c5a9849499dfe63b8e1c59b7e9d4fa5777f6bb827"),
];

pub fn info(id: &str) -> Option<&'static ModelInfo> {
    MODELS.iter().find(|m| m.id == id)
}

/// sherpa-onnx pads every Whisper clip with 10 s of silence, so a short clip costs nearly as much
/// as a long one: cutting a dictation into phrases only adds passes and loses context at every cut.
fn fixed_window(id: &str) -> bool {
    info(id).is_some_and(|m| matches!(m.family, Family::Whisper(_)))
}

/// NVIDIA transducers and TinyASR give a timestamp per token and words that start with a space,
/// and take hotwords (with beam search).
fn has_words(m: &ModelInfo) -> bool {
    matches!(m.family, Family::NemoTransducer | Family::TinyAsr(_))
}

/// TinyASR needs TinyLID when it has several languages, or variants of one that sound different.
fn needs_lid(m: &ModelInfo) -> bool {
    matches!(m.family, Family::TinyAsr(_)) && (m.langs.len() > 1 || m.langs == ["ku"])
}

/// How a dictation with this model is cut into pieces (see `live`).
pub fn plan(id: &str, language: Option<&str>) -> super::live::Plan {
    const RATE: usize = SAMPLE_RATE as usize;
    let max = RATE * max_segment_secs(id, language);
    // Whisper: one pass on release unless the recording outgrows its window, except for scripts
    // that need short pieces to fit its token budget.
    // Moonshine decodes fast and loses words at every cut (it has no context), so its pieces are
    // long: 8 s scored best of 1–16 s in bench_live_dictation.
    let moonshine = info(id).is_some_and(|m| matches!(m.family, Family::Moonshine));
    let min_commit = if fixed_window(id) && max >= RATE * 30 {
        RATE * 20
    } else if moonshine {
        RATE * 8
    } else if language.is_none() && info(id).is_some_and(needs_lid) {
        // The first piece must be long enough to tell its language.
        tiny::SURE_AFTER
    } else {
        super::live::MIN_COMMIT
    };
    let words = info(id).is_some_and(has_words);
    let (context, lookahead) = if words { (super::live::CONTEXT, super::live::LOOKAHEAD) } else { (0, 0) };
    let min_pause = if words { super::live::MIN_PAUSE } else { super::live::MIN_PAUSE_PLAIN };
    #[cfg(test)]
    let (min_commit, min_pause, context, lookahead) = {
        let ms = |var: &str, v: usize| std::env::var(var).ok().and_then(|s| s.parse::<usize>().ok()).map_or(v, |ms| ms * RATE / 1000);
        let w = |var: &str, v: usize| if words { ms(var, v) } else { 0 };
        (ms("OPSTRELLIS_MIN_COMMIT_MS", min_commit), ms("OPSTRELLIS_MIN_PAUSE_MS", min_pause), w("OPSTRELLIS_CONTEXT_MS", context), w("OPSTRELLIS_LOOKAHEAD_MS", lookahead))
    };
    super::live::Plan { min_commit, min_pause, max, context, lookahead }
}

/// Whether Whisper will spell this dictation with many tokens per second (see `transcribe_blocking`).
/// Tara is a Hindi model, so it counts unless the language is English.
fn token_heavy(m: &ModelInfo, language: &str) -> bool {
    TOKEN_HEAVY.contains(&language) || (m.id == "tara" && language != "en")
}

/// The longest audio, in seconds, a model gets in one pass. Whisper and the LLM-style decoders
/// see about 30 s, Omnilingual rejects clips over 40 s, Parakeet degrades past 20 s, TinyASR's own
/// engine never gives it more than 20 s, and Whisper
/// writing a token-heavy script must stay short enough for its padded token budget.
fn max_segment_secs(id: &str, language: Option<&str>) -> usize {
    match info(id) {
        Some(m) if matches!(m.family, Family::Whisper(_)) && token_heavy(m, language.unwrap_or("")) => 10,
        Some(m) if matches!(m.family, Family::NemoTransducer | Family::TinyAsr(_)) => 20,
        _ => 30,
    }
}

pub fn model_dir(models_dir: &Path, m: &ModelInfo) -> PathBuf {
    models_dir.join(m.archive)
}

pub fn is_installed(models_dir: &Path, m: &ModelInfo) -> bool {
    model_dir(models_dir, m).join(".complete").exists()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalModel {
    pub id: &'static str,
    pub name: &'static str,
    pub languages: &'static str,
    pub size_mb: u32,
    pub installed: bool,
    pub downloading: bool,
    pub description: &'static str,
    pub langs: &'static [&'static str],
    pub recommended: &'static [&'static str],
}

pub fn list(models_dir: &Path) -> Vec<LocalModel> {
    MODELS
        .iter()
        .map(|m| LocalModel {
            id: m.id,
            name: m.name,
            languages: m.languages,
            size_mb: m.size_mb,
            installed: is_installed(models_dir, m),
            downloading: downloading().contains_key(m.id),
            description: m.description,
            langs: m.langs,
            recommended: m.recommended,
        })
        .collect()
}

/// Models downloading now, each with whether the user asked to cancel it. Two downloads of one
/// model would write the same `.part` file, so a model downloads at most once at a time.
static DOWNLOADING: Mutex<std::collections::BTreeMap<&'static str, bool>> = Mutex::new(std::collections::BTreeMap::new());

fn downloading() -> std::sync::MutexGuard<'static, std::collections::BTreeMap<&'static str, bool>> {
    DOWNLOADING.lock().unwrap_or_else(|e| e.into_inner())
}

/// The error a download returns when the user cancelled it.
#[derive(Debug)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("download cancelled")
    }
}

impl std::error::Error for Cancelled {}

struct DownloadGuard(&'static str);

impl Drop for DownloadGuard {
    fn drop(&mut self) {
        downloading().remove(self.0);
    }
}

/// Stops a running download before it unpacks; it then fails with [`Cancelled`] and leaves nothing behind.
pub fn cancel_download(id: &str) {
    if let Some(flag) = downloading().get_mut(id) {
        *flag = true;
    }
}

/// Downloads and unpacks a model; `progress(downloaded, total)` is called as bytes arrive.
/// `allow_unverified`: install even when the archive is no longer the one this version pinned.
pub async fn download(models_dir: &Path, id: &str, allow_unverified: bool, progress: impl Fn(u64, u64)) -> Result<()> {
    let m = info(id).ok_or_else(|| anyhow!("Unknown model {id}"))?;
    if downloading().insert(m.id, false).is_some() {
        return Err(anyhow!("{} is already downloading", m.name));
    }
    let _guard = DownloadGuard(m.id);
    std::fs::create_dir_all(models_dir)?;
    let (source, base) = match m.host {
        Some(host) => ("huggingface", host),
        None => ("github", RELEASES),
    };
    if let Family::TinyAsr(file) = m.family {
        return download_tiny(models_dir, m, &format!("{base}/{file}"), &format!("{base}/{}", TINYLID.0), allow_unverified, progress).await;
    }
    let url = format!("{base}/{}.tar.bz2", m.archive);
    let tmp = models_dir.join(format!("{}.tar.bz2.part", m.archive));
    let cancelled = || downloading().get(m.id) == Some(&true);
    fetch(source, &url, &tmp, m.size_mb, cancelled, progress).await?;
    if cancelled() {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(Cancelled.into());
    }
    let dest = models_dir.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let installed = check_digest(&tmp, m, m.sha256, allow_unverified).and_then(|()| install(&tmp, &dest, m.archive, unpacked_limit(m)));
        let _ = std::fs::remove_file(&tmp);
        installed
    })
    .await??;
    Ok(())
}

/// A TinyASR model is one gzipped file, with TinyLID next to it where the language must be told apart.
async fn download_tiny(models_dir: &Path, m: &'static ModelInfo, model_url: &str, lid_url: &str, allow_unverified: bool, progress: impl Fn(u64, u64)) -> Result<()> {
    use std::sync::atomic::Ordering::Relaxed;
    let cancelled = || downloading().get(m.id) == Some(&true);
    let mut files = vec![(model_url, tiny::MODEL_FILE, m.sha256)];
    if needs_lid(m) {
        files.push((lid_url, tiny::LID_FILE, TINYLID.1));
    }
    let parts: Vec<(PathBuf, &str, &str)> = files.iter().map(|(_, name, sha)| (models_dir.join(format!("{}.{name}.gz.part", m.archive)), *name, *sha)).collect();
    let fetched = async {
        let before = std::sync::atomic::AtomicU64::new(0);
        for ((url, ..), (tmp, ..)) in files.iter().zip(&parts) {
            let base = before.load(Relaxed);
            // The model comes first and is nearly all of it: count the rest from the listed size.
            fetch("huggingface", url, tmp, m.size_mb, cancelled, |done, _| {
                before.store(base + done, Relaxed);
                progress(base + done, (m.size_mb as u64 * 1_000_000).max(base + done));
            })
            .await?;
        }
        if cancelled() { Err(Cancelled.into()) } else { Ok(()) }
    }
    .await;
    let dest = models_dir.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let installed = fetched.and_then(|()| {
            for (part, _, sha) in &parts {
                check_digest(part, m, sha, allow_unverified)?;
            }
            install_with(&dest, m.archive, |folder| {
                std::fs::create_dir(folder)?;
                parts.iter().try_for_each(|(part, name, _)| gunzip(part, &folder.join(name), unpacked_limit(m)))
            })
        });
        for (part, ..) in &parts {
            let _ = std::fs::remove_file(part);
        }
        installed
    })
    .await?
}

/// Unpacks a `.gz` of one file, of at most `limit` bytes.
fn gunzip(archive: &Path, dest: &Path, limit: u64) -> Result<()> {
    use std::io::Read;
    let gz = flate2::read::GzDecoder::new(std::io::BufReader::new(std::fs::File::open(archive)?));
    let written = std::io::copy(&mut gz.take(limit + 1), &mut std::fs::File::create(dest)?).context("unpacking model")?;
    anyhow::ensure!(written <= limit, "the archive is larger than a model can be");
    Ok(())
}

/// The archive isn't the one this version of OpsTrellis pinned: it was replaced upstream since.
#[derive(Debug)]
pub struct Changed(pub &'static str);

impl std::fmt::Display for Changed {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{} has changed on GitHub since this version of OpsTrellis was released, so it can't be verified. Download it anyway, or update OpsTrellis.", self.0)
    }
}

impl std::error::Error for Changed {}

fn check_digest(archive: &Path, m: &ModelInfo, sha256: &str, allow_unverified: bool) -> Result<()> {
    if crate::polish::sha256_hex(archive)? == sha256 {
        return Ok(());
    }
    anyhow::ensure!(allow_unverified, Changed(m.name));
    log::warn!("installing {} although it doesn't match the pinned checksum (the user chose to)", m.id);
    Ok(())
}

/// Removes what an interrupted install left behind (unpack folders, partial downloads), except
/// for models downloading right now.
pub fn clean_staging(models_dir: &Path) {
    let busy: Vec<&str> = downloading().keys().filter_map(|id| info(id)).map(|m| m.archive).collect();
    for entry in std::fs::read_dir(models_dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(stem) = name.strip_prefix(".unpack-").or_else(|| name.strip_suffix(".tar.bz2.part")).or_else(|| name.strip_suffix(".gz.part")) else { continue };
        if busy.iter().any(|a| stem.starts_with(a)) {
            continue;
        }
        let path = entry.path();
        let _ = if path.is_dir() { std::fs::remove_dir_all(&path) } else { std::fs::remove_file(&path) };
    }
}

/// Room for what an archive may unpack to: model weights barely compress, so a few times the
/// download is plenty, and anything bigger is not a model.
fn unpacked_limit(m: &ModelInfo) -> u64 {
    m.size_mb as u64 * 4_000_000
}

/// Installs the `name` folder of `archive` (see `install_with`).
fn install(archive: &Path, models_dir: &Path, name: &str, limit: u64) -> Result<()> {
    install_with(models_dir, name, |folder| {
        unpack(archive, folder.parent().expect("inside staging"), name, limit).context("unpacking model")?;
        anyhow::ensure!(std::fs::symlink_metadata(folder).is_ok_and(|m| m.is_dir()), "the download doesn't contain the model folder {name}");
        Ok(())
    })
}

/// Has `fill` make the `name` folder inside a fresh folder in `models_dir`, and moves only that
/// into place, marked complete. Nothing else in `models_dir` (other models, the polish model) can
/// be touched, and on any failure nothing is left behind.
fn install_with(models_dir: &Path, name: &str, fill: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    // One install per model at a time (`DOWNLOADING`), so any folder of this model's is left from a killed one.
    let prefix = format!(".unpack-{name}-");
    for entry in std::fs::read_dir(models_dir)?.flatten() {
        if entry.file_name().to_string_lossy().starts_with(&prefix) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
    let staging = models_dir.join(format!("{prefix}{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&staging)?;
    let result = (|| -> Result<()> {
        let unpacked = staging.join(name);
        fill(&unpacked)?;
        std::fs::write(unpacked.join(".complete"), b"")?;
        let dest = models_dir.join(name);
        if dest.exists() {
            std::fs::remove_dir_all(&dest)?;
        }
        std::fs::rename(&unpacked, &dest)?;
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&staging);
    result
}

/// Everything in the archive, inside `dest` and `limit` bytes in all; links only within the `model`
/// folder. Anything else fails the install: a model with a missing part is never marked complete.
fn unpack(archive: &Path, dest: &Path, model: &str, limit: u64) -> Result<()> {
    const MAX_ENTRIES: usize = 10_000;
    let file = std::io::BufReader::new(std::fs::File::open(archive)?);
    let mut tar = tar::Archive::new(bzip2::read::BzDecoder::new(file));
    let (mut total, mut count) = (0u64, 0usize);
    for entry in tar.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        // Archive-wide metadata, not a file.
        if kind.is_pax_global_extensions() {
            continue;
        }
        let path = entry.path()?.into_owned();
        if kind.is_symlink() || kind.is_hard_link() {
            let target = entry.link_name()?.map(|t| t.into_owned()).unwrap_or_default();
            anyhow::ensure!(link_inside(model, &path, &target, kind.is_symlink()), "the archive has a link out of the model folder ({})", path.display());
        } else {
            anyhow::ensure!(kind.is_file() || kind.is_dir(), "the archive has something that isn't a file or folder ({})", path.display());
        }
        count += 1;
        total = total.saturating_add(entry.size());
        anyhow::ensure!(total <= limit && count <= MAX_ENTRIES, "the archive is larger than a model can be");
        anyhow::ensure!(entry.unpack_in(dest)?, "the archive has a path outside its folder ({})", path.display());
    }
    Ok(())
}

/// A link at `path` (archive path) is kept only when it and what it points to stay inside the
/// `model` folder. A symlink's target is relative to its own folder, a hard link's to the archive.
fn link_inside(model: &str, path: &Path, target: &Path, symbolic: bool) -> bool {
    use std::path::Component;
    let normalize = |p: &Path| -> Option<Vec<String>> {
        let mut out = Vec::new();
        for c in p.components() {
            match c {
                Component::Normal(s) => out.push(s.to_string_lossy().into_owned()),
                Component::CurDir => {}
                Component::ParentDir => {
                    out.pop()?;
                }
                Component::RootDir | Component::Prefix(_) => return None,
            }
        }
        Some(out)
    };
    let inside = |p: Option<Vec<String>>| p.is_some_and(|p| p.len() > 1 && p[0] == model);
    let resolved = if symbolic { path.parent().map(|dir| dir.join(target)) } else { Some(target.to_path_buf()) };
    !target.as_os_str().is_empty() && inside(normalize(path)) && inside(resolved.as_deref().and_then(normalize))
}

/// Awaits `fut`, giving up with [`Cancelled`] within 200 ms of `cancelled()` turning true, even
/// while the network is stalled.
async fn unless_cancelled<T>(cancelled: &impl Fn() -> bool, fut: impl std::future::Future<Output = T>) -> Result<T> {
    tokio::pin!(fut);
    loop {
        if cancelled() {
            return Err(Cancelled.into());
        }
        if let Ok(v) = tokio::time::timeout(std::time::Duration::from_millis(200), &mut fut).await {
            return Ok(v);
        }
    }
}

/// Streams `url` into `tmp`, reporting progress about every megabyte. A failed, cancelled or
/// interrupted download leaves nothing behind.
pub(crate) async fn fetch(source: &str, url: &str, tmp: &Path, size_mb: u32, cancelled: impl Fn() -> bool, progress: impl Fn(u64, u64)) -> Result<()> {
    let result = async {
        let resp = unless_cancelled(&cancelled, super::DOWNLOAD.get(url).timeout(std::time::Duration::from_secs(3600)).send()).await??;
        let resp = super::check(source, resp).await?;
        let known = resp.content_length();
        let total = known.unwrap_or(size_mb as u64 * 1_000_000);
        // Twice the listed size: room for a re-upload, not for filling the disk.
        let cap = size_mb as u64 * 2_000_000;
        anyhow::ensure!(known.is_none_or(|t| t <= cap), "the download is much larger than expected ({total} bytes)");
        let mut file = tokio::fs::File::create(tmp).await?;
        let mut stream = resp.bytes_stream();
        let (mut done, mut last_report) = (0u64, 0u64);
        while let Some(chunk) = unless_cancelled(&cancelled, stream.next()).await? {
            let chunk = chunk?;
            tokio::io::AsyncWriteExt::write_all(&mut file, &chunk).await?;
            done += chunk.len() as u64;
            anyhow::ensure!(done <= cap, "the download is much larger than expected (over {cap} bytes)");
            if done - last_report > 1_000_000 || done == total {
                progress(done, total);
                last_report = done;
            }
        }
        tokio::io::AsyncWriteExt::flush(&mut file).await?;
        anyhow::ensure!(known.is_none_or(|t| t == done), "the download was cut off ({done} of {total} bytes)");
        Ok(())
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(tmp).await;
    }
    result
}

pub fn delete(models_dir: &Path, id: &str) -> Result<()> {
    let m = info(id).ok_or_else(|| anyhow!("Unknown model {id}"))?;
    unload();
    let dir = model_dir(models_dir, m);
    if dir.exists() {
        std::fs::remove_dir_all(dir)?;
    }
    Ok(())
}

/// One loaded model at a time: (model id, language it was loaded for, recognizer).
enum Engine {
    Sherpa(sherpa_onnx::OfflineRecognizer),
    Tiny(Box<Tiny>),
}

static LOADED: Mutex<Option<(String, String, Engine)>> = Mutex::new(None);

pub fn unload() {
    *LOADED.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn threads() -> i32 {
    std::thread::available_parallelism().map(|n| n.get().min(8) as i32).unwrap_or(4)
}

/// The recognizer settings for a model unpacked in `dir`. Fails when a file it needs is missing,
/// because the C library only reports "could not create" for a bad path.
fn config(dir: &Path, m: &ModelInfo, language: &str) -> Result<sherpa_onnx::OfflineRecognizerConfig> {
    use sherpa_onnx::*;
    let mut files = Vec::new();
    let mut p = |f: &str| {
        let path = dir.join(f);
        let s = path.to_string_lossy().into_owned();
        files.push(path);
        Some(s)
    };
    // Prefer the int8 file when a package ships both precisions.
    let int8 = |base: &str| if dir.join(format!("{base}.int8.onnx")).exists() { format!("{base}.int8.onnx") } else { format!("{base}.onnx") };
    let mut model = OfflineModelConfig { num_threads: threads(), provider: Some("cpu".into()), ..Default::default() };
    match m.family {
        Family::Moonshine => {
            model.moonshine = OfflineMoonshineModelConfig {
                preprocessor: p("preprocess.onnx"),
                encoder: p("encode.int8.onnx"),
                uncached_decoder: p("uncached_decode.int8.onnx"),
                cached_decoder: p("cached_decode.int8.onnx"),
                ..Default::default()
            };
            model.tokens = p("tokens.txt");
        }
        Family::Whisper(size) => {
            model.whisper = OfflineWhisperModelConfig {
                encoder: p(&int8(&format!("{size}-encoder"))),
                decoder: p(&int8(&format!("{size}-decoder"))),
                language: Some(language.to_string()),
                task: Some("transcribe".into()),
                ..Default::default()
            };
            model.tokens = p(&format!("{size}-tokens.txt"));
        }
        Family::SenseVoice => {
            model.sense_voice = OfflineSenseVoiceModelConfig {
                model: p("model.int8.onnx"),
                language: Some(if language.is_empty() { "auto".into() } else { language.to_string() }),
                use_itn: true,
            };
            model.tokens = p("tokens.txt");
        }
        Family::NemoTransducer => {
            model.transducer = OfflineTransducerModelConfig {
                encoder: p(&int8("encoder")),
                decoder: p(&int8("decoder")),
                joiner: p(&int8("joiner")),
            };
            model.tokens = p("tokens.txt");
            model.model_type = Some("nemo_transducer".into());
            // Hotwords are optional: a model folder that can't take the file still loads.
            match bpe_vocab(dir) {
                Ok(vocab) => {
                    model.modeling_unit = Some("bpe".into());
                    model.bpe_vocab = Some(vocab.to_string_lossy().into_owned());
                }
                Err(e) => log::warn!("no hotwords for {}: {e:#}", m.id),
            }
        }
        Family::Zipformer(suffix) => {
            // icefall ships an int8 decoder that loses accuracy; its examples use the float one.
            model.transducer = OfflineTransducerModelConfig {
                encoder: p(&int8(&format!("encoder-{suffix}"))),
                decoder: p(&format!("decoder-{suffix}.onnx")),
                joiner: p(&int8(&format!("joiner-{suffix}"))),
            };
            model.tokens = p("tokens.txt");
            model.model_type = Some("transducer".into());
        }
        Family::NemoCtc => {
            model.nemo_ctc = OfflineNemoEncDecCtcModelConfig { model: p(&int8("model")) };
            model.tokens = p("tokens.txt");
        }
        Family::Dolphin => {
            model.dolphin = OfflineDolphinModelConfig { model: p(&int8("model")) };
            model.tokens = p("tokens.txt");
        }
        Family::Omnilingual => {
            model.omnilingual = OfflineOmnilingualAsrCtcModelConfig { model: p(&int8("model")) };
            model.tokens = p("tokens.txt");
        }
        Family::Canary => {
            let lang = Some(if CANARY.contains(&language) { language } else { "en" }.to_string());
            model.canary = OfflineCanaryModelConfig {
                encoder: p(&int8("encoder")),
                decoder: p(&int8("decoder")),
                src_lang: lang.clone(),
                tgt_lang: lang,
                use_pnc: true,
            };
            model.tokens = p("tokens.txt");
        }
        Family::Qwen3 => {
            model.qwen3_asr = OfflineQwen3ASRModelConfig {
                conv_frontend: p("conv_frontend.onnx"),
                encoder: p(&int8("encoder")),
                decoder: p(&int8("decoder")),
                tokenizer: p("tokenizer"),
                // Room for a 30 s phrase of fast speech.
                max_total_len: 1024,
                max_new_tokens: 512,
                ..Default::default()
            };
        }
        Family::Cohere => {
            model.cohere_transcribe = OfflineCohereTranscribeModelConfig {
                encoder: p(&int8("encoder")),
                decoder: p(&int8("decoder")),
                language: Some(if COHERE.contains(&language) { language } else { "en" }.to_string()),
                use_punct: true,
                use_itn: true,
            };
            model.tokens = p("tokens.txt");
        }
        Family::TinyAsr(_) => return Err(anyhow!("{} doesn't run on sherpa-onnx", m.name)),
    }
    if let Some(missing) = files.iter().find(|f| !f.exists()) {
        return Err(anyhow!("{} is incomplete: {} is missing. Delete it and download it again.", m.name, missing.display()));
    }
    // Hotwords need beam search, which costs about 10% more than greedy with Parakeet.
    let beam = has_words(m);
    Ok(OfflineRecognizerConfig {
        model_config: model,
        decoding_method: Some(if beam { "modified_beam_search" } else { "greedy_search" }.into()),
        max_active_paths: 4,
        hotwords_score: hotwords_score(m),
        ..Default::default()
    })
}

fn hotwords_score(m: &ModelInfo) -> f32 {
    #[cfg(test)]
    if let Some(score) = std::env::var("OPSTRELLIS_HOTWORDS_SCORE").ok().and_then(|s| s.parse().ok()) {
        return score;
    }
    if matches!(m.family, Family::TinyAsr(_)) { tiny::HOTWORDS_SCORE } else { HOTWORDS_SCORE }
}

/// How strongly hotwords are preferred, per token. Stronger made Parakeet repeat a hotword
/// ("Claude Claude Claude"), write one for a similar word, or drop the rest of a sentence.
const HOTWORDS_SCORE: f32 = 1.0;

/// sherpa-onnx encodes hotwords with a SentencePiece vocabulary, which NeMo exports don't ship.
/// Their tokens.txt lists the BPE pieces in merge order, which is what the scores encode.
fn bpe_vocab(dir: &Path) -> Result<PathBuf> {
    let path = dir.join("bpe.vocab");
    if !path.exists() {
        let tokens = std::fs::read_to_string(dir.join("tokens.txt")).context("reading tokens.txt")?;
        let vocab: String = tokens.lines().filter_map(|l| l.rsplit_once(' ')).map(|(piece, id)| format!("{piece}\t-{id}\n")).collect();
        let tmp = dir.join("bpe.vocab.part");
        std::fs::write(&tmp, vocab)?;
        std::fs::rename(&tmp, &path)?;
    }
    Ok(path)
}

/// The vocabulary entries a transducer can be biased toward, one per line: words and names as they
/// are spoken and written alike. Code identifiers (`getUserById`, `snake_case`), paths and flags
/// are left to the text rules, which map their spoken words. sherpa-onnx drops every hotword of a
/// stream when one has a character no token spells (`C#`, an accented name), so those are left
/// out; TinyASR skips just the ones it can't spell.
fn hotwords(dir: &Path, m: &ModelInfo, vocabulary: &[String]) -> String {
    const MAX: usize = 200;
    let tiny = matches!(m.family, Family::TinyAsr(_));
    if !has_words(m) || (!tiny && bpe_vocab(dir).is_err()) {
        return String::new();
    }
    let tokens = if tiny { String::new() } else { std::fs::read_to_string(dir.join("tokens.txt")).unwrap_or_default() };
    let spelled: std::collections::HashSet<char> = tokens.lines().filter_map(|l| l.rsplit_once(' ')).flat_map(|(piece, _)| piece.chars()).collect();
    let word = |w: &str| {
        let first = w.chars().next().is_some_and(char::is_alphanumeric);
        let camel = w.starts_with(char::is_lowercase) && w.chars().any(char::is_uppercase);
        first && !camel && w.chars().any(char::is_alphabetic) && w.chars().all(|c| c.is_alphanumeric() || ".'+#&-".contains(c))
    };
    let speakable = |t: &&str| t.len() <= 40 && (1..=4).contains(&t.split_whitespace().count()) && t.split_whitespace().all(word) && t.chars().all(|c| tiny || c == ' ' || spelled.contains(&c));
    vocabulary.iter().map(|t| t.trim()).filter(speakable).take(MAX).collect::<Vec<_>>().join("\n")
}

fn load(dir: &Path, m: &ModelInfo, language: &str) -> Result<Engine> {
    if matches!(m.family, Family::TinyAsr(_)) {
        let tiny = Tiny::load(dir, threads().min(4) as usize).with_context(|| format!("could not load {}", m.name))?;
        return Ok(Engine::Tiny(Box::new(tiny)));
    }
    sherpa_onnx::OfflineRecognizer::create(&config(dir, m, language)?).map(Engine::Sherpa).ok_or_else(|| anyhow!("could not load {}", m.name))
}

/// Models whose output depends on the language they were loaded for.
fn language_bound(m: &ModelInfo) -> bool {
    matches!(m.family, Family::Whisper(_) | Family::SenseVoice | Family::Canary | Family::Cohere)
}

/// A word of a decoded clip.
pub struct Word {
    /// With its leading space; punctuation stays with the word before it.
    pub text: String,
    /// Seconds from the clip's start.
    pub start: f32,
}

#[derive(Default)]
pub struct Decoded {
    pub text: String,
    /// For models with word timestamps (`has_words`).
    pub words: Option<Vec<Word>>,
}

/// Groups tokens into words: a token that starts with a space starts a word.
fn group_words(tokens: &[String], timestamps: &[f32]) -> Vec<Word> {
    let mut out: Vec<Word> = Vec::new();
    for (t, &start) in tokens.iter().zip(timestamps) {
        match out.last_mut() {
            Some(w) if !t.starts_with(' ') => w.text.push_str(t),
            _ => out.push(Word { text: if t.starts_with(' ') { t.clone() } else { format!(" {t}") }, start }),
        }
    }
    out
}

/// Blocking transcription with the given model (loads it if needed), biased toward `vocabulary`
/// where the model can be. Audio longer than the model takes in one pass is cut at pauses and
/// transcribed piece by piece, with the same cuts as a live dictation.
pub fn transcribe_blocking(models_dir: &Path, id: &str, language: Option<&str>, vocabulary: &[String], audio: &[i16]) -> Result<String> {
    let mut decoder = Decoder::new(models_dir, id, language, vocabulary);
    let mut live = super::live::Live::new(plan(id, language));
    live.push(audio);
    live.finish(&mut |a: &[i16]| decoder.decode(a))
}

/// Decodes the pieces of one dictation or recording with a model.
pub struct Decoder {
    models_dir: PathBuf,
    id: String,
    language: Option<String>,
    hotwords: String,
    heard: tiny::Heard,
}

impl Decoder {
    pub fn new(models_dir: &Path, id: &str, language: Option<&str>, vocabulary: &[String]) -> Self {
        let hotwords = info(id).map(|m| hotwords(&model_dir(models_dir, m), m, vocabulary)).unwrap_or_default();
        Self { models_dir: models_dir.to_path_buf(), id: id.to_string(), language: language.map(String::from), hotwords, heard: Default::default() }
    }

    /// One pass over a clip the model can take whole (loads the model if needed).
    pub fn decode(&mut self, audio: &[i16]) -> Result<Decoded> {
        let m = info(&self.id).ok_or_else(|| anyhow!("Unknown local model {}", self.id))?;
        if !is_installed(&self.models_dir, m) {
            return Err(anyhow!("Local model \"{}\" is not downloaded yet (Settings → Local models)", m.name));
        }
        let lang = self.language.as_deref().unwrap_or("");
        let mut guard = LOADED.lock().unwrap_or_else(|e| e.into_inner());
        let reload = match &*guard {
            Some((loaded_id, loaded_lang, _)) => *loaded_id != self.id || (language_bound(m) && loaded_lang != lang),
            None => true,
        };
        if reload {
            *guard = None;
            let started = std::time::Instant::now();
            *guard = Some((self.id.clone(), lang.to_string(), load(&model_dir(&self.models_dir, m), m, lang)?));
            log::info!("loaded local model {} in {:?}", self.id, started.elapsed());
        }
        match &mut guard.as_mut().expect("loaded").2 {
            Engine::Sherpa(recognizer) => Ok(decode(recognizer, m, lang, &self.hotwords, audio)),
            Engine::Tiny(tiny) => {
                let words = tiny.decode(m.langs, self.language.as_deref(), &mut self.heard, &self.hotwords, hotwords_score(m), audio)?;
                let text: String = words.iter().map(|w| w.text.as_str()).collect();
                Ok(Decoded { text: text.trim().to_string(), words: Some(words) })
            }
        }
    }
}

/// One pass of the recognizer over a clip the model can take whole.
fn decode(recognizer: &sherpa_onnx::OfflineRecognizer, m: &ModelInfo, lang: &str, hotwords: &str, audio: &[i16]) -> Decoded {
    let mut samples: Vec<f32> = audio.iter().map(|s| *s as f32 / 32768.0).collect();
    // Cohere drops the last words of a clip that ends right after speech.
    if matches!(m.family, Family::Cohere) {
        samples.resize(samples.len() + SAMPLE_RATE as usize / 2, 0.0);
    }
    let run = |samples: &[f32]| {
        let stream = if hotwords.is_empty() { recognizer.create_stream() } else { recognizer.create_stream_with_hotwords(hotwords) };
        stream.accept_waveform(SAMPLE_RATE as i32, samples);
        recognizer.decode(&stream);
        stream.get_result()
    };
    // sherpa-onnx stops Whisper after 6 tokens per second of audio, which cuts off scripts that
    // need more (Hindi, Tamil, Telugu…). Trailing silence raises that budget: such languages start
    // with 3×, and any decode that used up its budget runs again with twice the audio.
    let whisper = matches!(m.family, Family::Whisper(_));
    let window = SAMPLE_RATE as usize * 30;
    if whisper && token_heavy(m, lang) {
        samples.resize((samples.len() * 3).min(window).max(samples.len()), 0.0);
    }
    let mut result = run(&samples);
    while whisper && samples.len() < window && result.as_ref().is_some_and(|r| r.tokens.len() + 1 >= samples.len() * 6 / SAMPLE_RATE as usize) {
        samples.resize((samples.len() * 2).min(window), 0.0);
        result = run(&samples);
    }
    let Some(r) = result else { return Decoded::default() };
    let words = r.timestamps.as_ref().filter(|t| has_words(m) && t.len() == r.tokens.len()).map(|t| group_words(&r.tokens, t));
    Decoded { text: r.text.trim().to_string(), words }
}

pub async fn transcribe(models_dir: &Path, id: &str, req: &Request<'_>) -> Result<String> {
    let (dir, id, lang, vocabulary, audio) = (models_dir.to_path_buf(), id.to_string(), req.language.map(String::from), req.vocabulary.to_vec(), req.audio.to_vec());
    tokio::task::spawn_blocking(move || transcribe_blocking(&dir, &id, lang.as_deref(), &vocabulary, &audio)).await?
}

/// Preloads a model so the first dictation isn't delayed by model loading.
/// `language` must match what dictation will pass, or language-bound models load twice.
pub fn warm_up(models_dir: &Path, id: &str, language: Option<&str>) {
    if let Some(m) = info(id) {
        if is_installed(models_dir, m) {
            let _ = Decoder::new(models_dir, id, language, &[]).decode(&vec![0i16; SAMPLE_RATE as usize / 2]);
        }
    }
}

#[cfg(test)]
mod install_tests {
    use super::*;

    #[test]
    fn hotwords_are_names_the_model_can_spell() {
        let dir = temp("hotwords");
        std::fs::write(dir.join("tokens.txt"), "<unk> 0\n▁S 1\n▁Supa 2\nbase 3\nupabse 4\nio 5\nhan 6\n▁Vercel 7\n▁Next 8\n.js 9\n▁C 10\n").unwrap();
        let m = info("parakeet-unified-en").unwrap();
        let vocab: Vec<String> = ["Supabase", "C#", "getUserById", "--force", "~/projects", "Siobhán", "Next.js", "user_id", "Vercel"].map(String::from).to_vec();
        assert_eq!(hotwords(&dir, m, &vocab), "Supabase\nNext.js\nVercel");
        assert!(dir.join("bpe.vocab").exists());
        assert_eq!(hotwords(&dir, info("whisper-base").unwrap(), &vocab), "", "only transducers take hotwords");
    }

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("opstrellis-models-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    enum E<'a> {
        File(&'a str, &'a [u8]),
        Symlink(&'a str, &'a str),
        /// A path the tar builder itself would refuse.
        Raw(&'a str),
    }

    fn archive(dir: &Path, entries: &[E]) -> PathBuf {
        let path = dir.join(format!("{}.tar.bz2", uuid::Uuid::new_v4()));
        let mut b = tar::Builder::new(bzip2::write::BzEncoder::new(std::fs::File::create(&path).unwrap(), bzip2::Compression::fast()));
        for e in entries {
            let mut h = tar::Header::new_gnu();
            h.set_mode(0o644);
            match e {
                E::File(name, data) => {
                    h.set_size(data.len() as u64);
                    b.append_data(&mut h, name, *data).unwrap();
                }
                E::Symlink(name, target) => {
                    h.set_entry_type(tar::EntryType::Symlink);
                    h.set_size(0);
                    b.append_link(&mut h, name, target).unwrap();
                }
                E::Raw(name) => {
                    h.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
                    h.set_size(3);
                    h.set_cksum();
                    b.append(&h, &b"bad"[..]).unwrap();
                }
            }
        }
        b.into_inner().unwrap().finish().unwrap();
        path
    }

    fn leftovers(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    #[test]
    fn installs_only_the_model_folder() {
        let (work, models) = (temp("work"), temp("dir"));
        std::fs::create_dir_all(models.join("polish")).unwrap();
        std::fs::write(models.join("polish/s1-mini-q4_k_m.gguf"), "pinned").unwrap();
        std::fs::create_dir_all(models.join(".unpack-model-killed/model")).unwrap();
        let a = archive(&work, &[
            E::File("model/tokens.txt", b"tok"),
            E::File("model/sub/a.onnx", b"w"),
            E::Symlink("model/alias.onnx", "sub/a.onnx"),
            E::File("polish/s1-mini-q4_k_m.gguf", b"swapped"),
            E::File("stray.txt", b"x"),
        ]);
        install(&a, &models, "model", 1_000_000).unwrap();
        assert_eq!(std::fs::read(models.join("model/tokens.txt")).unwrap(), b"tok");
        assert_eq!(std::fs::read(models.join("model/alias.onnx")).unwrap(), b"w", "a link inside the model folder is kept");
        assert!(models.join("model/.complete").exists());
        assert_eq!(std::fs::read_to_string(models.join("polish/s1-mini-q4_k_m.gguf")).unwrap(), "pinned", "other files can't be overwritten");
        assert_eq!(leftovers(&models), ["model", "polish"], "no staging folders (also a killed install's) or stray files");
        install(&a, &models, "model", 1_000_000).unwrap();
        assert_eq!(leftovers(&models), ["model", "polish"], "installing again replaces the folder");
    }

    #[test]
    fn a_bad_archive_fails_and_leaves_nothing() {
        let (work, models) = (temp("work"), temp("dir"));
        let ok = E::File("model/tokens.txt", b"tok");
        for (entries, why) in [
            (vec![E::File("other/tokens.txt", b"tok")], "doesn't contain the model folder"),
            (vec![ok, E::Raw("../escape.txt")], "outside its folder"),
            (vec![E::File("model/tokens.txt", b"tok"), E::Symlink("model/passwd", "/etc/passwd")], "link out of the model folder"),
            (vec![E::File("model/tokens.txt", b"tok"), E::Symlink("model/up", "../../secret")], "link out of the model folder"),
            (vec![E::File("model/a.onnx", &[7u8; 5000])], "larger than a model"),
        ] {
            let a = archive(&work, &entries);
            let e = install(&a, &models, "model", 4000).unwrap_err();
            assert!(format!("{e:#}").contains(why), "{why}: {e:#}");
            assert!(leftovers(&models).is_empty(), "{why}");
        }
        assert!(!work.parent().unwrap().join("escape.txt").exists());
        let junk = work.join("junk.tar.bz2");
        std::fs::write(&junk, b"<!doctype html>not an archive").unwrap();
        assert!(install(&junk, &models, "model", 4000).is_err());
        assert!(leftovers(&models).is_empty());
    }

    #[test]
    fn links_stay_inside_the_model_folder() {
        let ok = |path: &str, target: &str, sym| link_inside("m", Path::new(path), Path::new(target), sym);
        assert!(ok("m/a", "b", true) && ok("m/sub/a", "../b", true) && ok("./m/a", "./sub/b", true));
        assert!(ok("m/a", "m/b", false), "a hard link names an archive path");
        assert!(!ok("m/a", "/etc/passwd", true) && !ok("m/a", "../x", true) && !ok("m/a", "..", true) && !ok("m/a", "", true));
        assert!(!ok("m/a", "b", false), "a hard link to b at the archive root");
        assert!(!ok("x/a", "../m/b", true), "the link itself must be in the model folder");
        assert!(!ok("m/a", "../../m/b", true));
    }

    #[test]
    fn a_changed_archive_needs_the_users_ok() {
        let dir = temp("sum");
        let file = dir.join("a");
        std::fs::write(&file, b"abc").unwrap();
        let mut m = ModelInfo { sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad", ..*info("parakeet-v2-en").unwrap() };
        assert!(check_digest(&file, &m, m.sha256, false).is_ok());
        m.sha256 = info("parakeet-v2-en").unwrap().sha256;
        let e = check_digest(&file, &m, m.sha256, false).unwrap_err();
        assert!(e.downcast_ref::<Changed>().is_some() && e.to_string().contains("has changed on GitHub") && !e.to_string().contains("try again"), "{e}");
        assert!(check_digest(&file, &m, m.sha256, true).is_ok(), "Download anyway");
        for m in MODELS {
            assert!(m.sha256.len() == 64 && m.sha256.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)), "{}", m.id);
        }
    }

    #[test]
    fn a_gzipped_model_file_installs_whole_or_not_at_all() {
        use std::io::Write;
        let dir = temp("gunzip");
        let part = dir.join("m.model.tzf.gz.part");
        let mut gz = flate2::write::GzEncoder::new(std::fs::File::create(&part).unwrap(), Default::default());
        gz.write_all(&[7u8; 5000]).unwrap();
        gz.finish().unwrap();
        let install = |limit| {
            install_with(&dir, "m", |folder| {
                std::fs::create_dir(folder)?;
                gunzip(&part, &folder.join("model.tzf"), limit)
            })
        };
        assert!(install(4999).is_err(), "larger than allowed");
        assert!(!dir.join("m").exists());
        install(5000).unwrap();
        assert_eq!(std::fs::read(dir.join("m/model.tzf")).unwrap(), [7u8; 5000]);
        assert!(dir.join("m/.complete").exists());
        // Cut off: the old install stays.
        let bytes = std::fs::read(&part).unwrap();
        std::fs::write(&part, &bytes[..bytes.len() - 10]).unwrap();
        assert!(install(5000).is_err());
        assert!(dir.join("m/.complete").exists());
        clean_staging(&dir);
        assert_eq!(leftovers(&dir), ["m"]);
        assert!(!part.exists(), "a partial download is removed too");
    }

    #[test]
    fn leftovers_of_killed_installs_are_removed() {
        let models = temp("dir");
        std::fs::create_dir_all(models.join(".unpack-sherpa-onnx-whisper-base-1234/x")).unwrap();
        std::fs::write(models.join("sherpa-onnx-whisper-base.tar.bz2.part"), b"half").unwrap();
        std::fs::create_dir_all(models.join("sherpa-onnx-whisper-base")).unwrap();
        std::fs::create_dir_all(models.join("polish")).unwrap();
        clean_staging(&models);
        assert_eq!(leftovers(&models), ["polish", "sherpa-onnx-whisper-base"]);
    }
}

#[cfg(test)]
mod bench {
    use super::*;

    fn words(s: &str) -> Vec<String> {
        s.to_lowercase()
            .replace(|c: char| !c.is_alphanumeric() && c != '\'' && !c.is_whitespace(), " ")
            .split_whitespace()
            .map(String::from)
            .collect()
    }

    /// Word error rate via edit distance on words.
    pub fn wer(reference: &str, hypothesis: &str) -> f64 {
        edits(&words(reference), &words(hypothesis))
    }

    /// Word error rate that also counts casing and punctuation (words as written, split at spaces).
    fn wer_written(reference: &str, hypothesis: &str) -> f64 {
        let split = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
        edits(&split(reference), &split(hypothesis))
    }

    fn edits(r: &[String], h: &[String]) -> f64 {
        let mut prev: Vec<usize> = (0..=h.len()).collect();
        for (i, rw) in r.iter().enumerate() {
            let mut cur = vec![i + 1; h.len() + 1];
            for (j, hw) in h.iter().enumerate() {
                cur[j + 1] = (prev[j] + (rw != hw) as usize).min(prev[j + 1] + 1).min(cur[j] + 1);
            }
            prev = cur;
        }
        prev[h.len()] as f64 / r.len().max(1) as f64
    }

    /// The real model on the sample clips, when it is installed: the language it is told, one it
    /// has to hear for itself, and one it doesn't have.
    #[test]
    fn tinyasr_transcribes_in_the_language_spoken() {
        let (dir, id) = (test_models(), "tinyasr-en-ru-uk");
        let clips = model_dir(&dir, info("moonshine-tiny-en").unwrap()).join("test_wavs");
        if !is_installed(&dir, info(id).unwrap()) || !clips.exists() {
            eprintln!("skipped: {id} and moonshine-tiny-en are not in {}", dir.display());
            return;
        }
        for (clip, reference) in [("0.wav", "after early nightfall the yellow lamps would light up here and there the squalid quarter of the brothels"), ("8k.wav", "yet these thoughts affected hester prynne less with hope than apprehension")] {
            let audio = crate::audio::read_wav(&clips.join(clip)).unwrap();
            for language in [Some("en"), None, Some("fr")] {
                let text = transcribe_blocking(&dir, id, language, &["Hester Prynne".into()], &audio).unwrap();
                assert!(wer(reference, &text) < 0.2, "{clip} {language:?}: {text}");
                assert!(text.ends_with('.') && text.starts_with(char::is_uppercase), "{text}");
            }
        }
        let silence = Decoder::new(&dir, id, None, &[]).decode(&vec![0; SAMPLE_RATE as usize]).unwrap();
        assert_eq!(silence.text, "");
        assert!(transcribe_blocking(&dir, id, None, &[], &[]).unwrap().is_empty());
    }

    /// The model picker filters by these codes and finds models by id.
    #[test]
    fn catalog_is_consistent() {
        let ids: std::collections::BTreeSet<_> = MODELS.iter().map(|m| m.id).collect();
        assert_eq!(ids.len(), MODELS.len(), "duplicate model id");
        let mut picked = std::collections::BTreeMap::new();
        for m in MODELS {
            assert!(!m.langs.is_empty(), "{} has no languages", m.id);
            let unique: std::collections::BTreeSet<_> = m.langs.iter().collect();
            assert_eq!(unique.len(), m.langs.len(), "{} repeats a language", m.id);
            assert!(m.langs.iter().all(|l| (2..=3).contains(&l.len()) && l.chars().all(|c| c.is_ascii_lowercase())), "{} has a bad language code", m.id);
            if let Family::TinyAsr(file) = m.family {
                assert_eq!(format!("{}.tzf.gz", m.id.trim_start_matches("tinyasr-")), file);
            }
            assert!(m.recommended.iter().all(|l| m.langs.contains(l)), "{} is recommended for a language it doesn't support", m.id);
            for l in m.recommended {
                assert_eq!(picked.insert(l, m.id), None, "{l} has two picks");
            }
        }
    }

    /// Character error rate, ignoring case, spaces and punctuation: fair across scripts without spaces.
    pub fn cer(reference: &str, hypothesis: &str) -> f64 {
        let keep = |s: &str| -> Vec<char> {
            s.to_lowercase().chars().filter(|c| !c.is_whitespace() && !c.is_ascii_punctuation() && !"।॥，。、？！：；「」『』“”‘’…–—¿¡«»".contains(*c)).collect()
        };
        let (r, h) = (keep(reference), keep(hypothesis));
        let mut prev: Vec<usize> = (0..=h.len()).collect();
        for (i, rc) in r.iter().enumerate() {
            let mut cur = vec![i + 1; h.len() + 1];
            for (j, hc) in h.iter().enumerate() {
                cur[j + 1] = (prev[j] + (rc != hc) as usize).min(prev[j + 1] + 1).min(cur[j] + 1);
            }
            prev = cur;
        }
        prev[h.len()] as f64 / r.len().max(1) as f64
    }

    /// Loads every downloaded model and transcribes its own sample clip, then scores every model on
    /// per-language clips (`<lang>.wav` or `<lang>-<n>.wav` with the reference text in the same name `.txt`) for the languages it claims.
    /// OPSTRELLIS_COMPARE_AUTO=1: without telling the model the language ("Detect automatically").
    /// OPSTRELLIS_TEST_MODELS=<models> OPSTRELLIS_LANG_WAVS=<clips> cargo test --release compare_models -- --ignored --nocapture
    #[test]
    #[ignore]
    fn compare_models() {
        let dir = PathBuf::from(std::env::var("OPSTRELLIS_TEST_MODELS").expect("OPSTRELLIS_TEST_MODELS"));
        // OPSTRELLIS_COMPARE=whisper-turbo,dolphin-small limits the run to those models.
        let only = std::env::var("OPSTRELLIS_COMPARE").ok();
        let installed: Vec<_> = MODELS
            .iter()
            .filter(|m| is_installed(&dir, m) && only.as_deref().is_none_or(|o| o.split(',').any(|id| id == m.id)))
            .collect();
        println!("\n| model | sample | text |\n|---|---|---|");
        for m in &installed {
            let wavs = model_dir(&dir, m).join("test_wavs");
            let mut clips: Vec<_> = std::fs::read_dir(&wavs).map(|d| d.filter_map(|e| e.ok().map(|e| e.path())).collect()).unwrap_or_default();
            clips.retain(|p| p.extension().is_some_and(|e| e == "wav") && !p.to_string_lossy().contains("8k"));
            clips.sort();
            let Some(clip) = clips.first() else { continue };
            let text = transcribe_blocking(&dir, m.id, None, &[], &crate::audio::read_wav(clip).unwrap()).unwrap_or_else(|e| format!("ERROR {e:#}"));
            println!("| {} | {} | {} |", m.id, clip.file_name().unwrap().to_string_lossy(), text);
        }
        let Ok(clips) = std::env::var("OPSTRELLIS_LANG_WAVS") else { return };
        let clips = PathBuf::from(clips);
        let auto = std::env::var("OPSTRELLIS_COMPARE_AUTO").is_ok();
        let mut names: Vec<String> = std::fs::read_dir(&clips).unwrap().filter_map(|e| e.ok()?.path().file_stem()?.to_str().map(String::from)).collect();
        names.sort();
        names.dedup();
        let lang_of = |name: &str| name.split('-').next().unwrap_or(name).to_string();
        let mut langs: Vec<String> = names.iter().map(|n| lang_of(n)).collect();
        langs.dedup();
        println!("\n| lang | model | clips | CER | WER | real-time factor | first text |\n|---|---|---|---|---|---|---|");
        for lang in langs {
            let load = |n: &String| Some((crate::audio::read_wav(&clips.join(format!("{n}.wav"))).ok()?, std::fs::read_to_string(clips.join(format!("{n}.txt"))).ok()?));
            let set: Vec<_> = names.iter().filter(|n| lang_of(n) == lang).filter_map(load).collect();
            for m in installed.iter().filter(|m| m.langs.contains(&lang.as_str())) {
                let (mut c, mut w, mut busy, mut secs, mut first) = (0.0, 0.0, 0.0, 0.0, None);
                for (audio, reference) in &set {
                    let t = std::time::Instant::now();
                    let text = transcribe_blocking(&dir, m.id, (!auto).then_some(lang.as_str()), &[], audio).unwrap_or_else(|e| format!("ERROR {e:#}"));
                    busy += t.elapsed().as_secs_f64();
                    secs += audio.len() as f64 / SAMPLE_RATE as f64;
                    c += cer(reference, &text);
                    w += wer(reference, &text);
                    first.get_or_insert(text);
                }
                let n = set.len().max(1) as f64;
                println!("| {lang} | {} | {} | {:.1}% | {:.1}% | {:.3} | {} |", m.id, set.len(), 100.0 * c / n, 100.0 * w / n, busy / secs, first.unwrap_or_default());
            }
        }
    }

    /// Cancel must work while the network is stalled, not only when the next chunk arrives.
    #[tokio::test]
    async fn cancel_interrupts_a_stalled_wait() {
        let flag = std::sync::atomic::AtomicBool::new(false);
        let cancelled = || flag.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(unless_cancelled(&cancelled, async { 7 }).await.unwrap(), 7);
        let started = std::time::Instant::now();
        let stalled = unless_cancelled(&cancelled, std::future::pending::<()>());
        let cancel = async {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        };
        let (r, ()) = tokio::join!(stalled, cancel);
        assert!(r.unwrap_err().is::<Cancelled>());
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    /// Downloads models with the app's downloader, into an empty folder: every TinyASR model, or the given ones.
    /// [OPSTRELLIS_DOWNLOAD=<id,id>] cargo test --release downloads_live -- --ignored --nocapture
    #[tokio::test]
    #[ignore]
    async fn downloads_live() {
        let dir = std::env::temp_dir().join(format!("opstrellis-download-{}", uuid::Uuid::new_v4()));
        let only = std::env::var("OPSTRELLIS_DOWNLOAD").ok();
        for m in MODELS.iter().filter(|m| only.as_deref().map_or(matches!(m.family, Family::TinyAsr(_)), |o| o.split(',').any(|id| id == m.id))) {
            let last = std::sync::Mutex::new((0, 0));
            download(&dir, m.id, false, |done, total| {
                let mut last = last.lock().unwrap();
                assert!(done >= last.0 && done <= total, "{}: {done} of {total} after {last:?}", m.id);
                *last = (done, total);
            })
            .await
            .unwrap_or_else(|e| panic!("{}: {e:#}", m.id));
            let (done, total) = *last.lock().unwrap();
            assert!(is_installed(&dir, m) && done * 100 >= total * 95, "{}: ended at {done} of {total}", m.id);
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "nothing left behind");
            Decoder::new(&dir, m.id, None, &[]).decode(&vec![0; SAMPLE_RATE as usize]).unwrap();
            println!("{}: {done} bytes", m.id);
            delete(&dir, m.id).unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wer_metric() {
        assert_eq!(wer("the cat sat", "The cat, sat."), 0.0);
        assert!((wer("the cat sat on the mat", "the cat sat on mat") - 1.0 / 6.0).abs() < 1e-9);
    }

    /// Accuracy/latency benchmark on LibriSpeech clips (with reference transcripts) for every local
    /// English-capable model. OPSTRELLIS_BENCH_DOWNLOAD=1 downloads missing models with the app's downloader.
    /// cargo test --release bench_local_models -- --ignored --nocapture
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn bench_local_models() {
        let dir = PathBuf::from(std::env::var("OPSTRELLIS_TEST_MODELS").unwrap_or_else(|_| "/tmp/opstrellis-models".into()));
        let clips_dir = std::env::var("OPSTRELLIS_BENCH_CLIPS").map(PathBuf::from).unwrap_or_else(|_| model_dir(&dir, info("moonshine-tiny-en").unwrap()).join("test_wavs"));
        let refs: Vec<(PathBuf, String)> = std::fs::read_to_string(clips_dir.join("trans.txt"))
            .expect("moonshine-tiny-en with test_wavs required")
            .lines()
            .filter_map(|l| l.split_once(' '))
            .filter(|(f, _)| *f != "8k.wav")
            .map(|(f, t)| (clips_dir.join(f), t.to_string()))
            .collect();
        let ids = ["moonshine-tiny-en", "tinyasr-en-ru-uk", "tinyasr-en-es-it-pt", "moonshine-base-en", "parakeet-v2-en", "parakeet-unified-en", "parakeet-v3", "parakeet-ultra", "whisper-base", "sense-voice"];
        println!("\n| model | WER | real-time factor | load |\n|---|---|---|---|");
        for id in ids {
            let m = info(id).unwrap();
            if !is_installed(&dir, m) {
                if std::env::var("OPSTRELLIS_BENCH_DOWNLOAD").is_ok() {
                    download(&dir, id, false, |_, _| {}).await.unwrap();
                } else {
                    continue;
                }
            }
            unload();
            let t = std::time::Instant::now();
            transcribe_blocking(&dir, id, Some("en"), &[], &vec![0; 8000]).unwrap();
            let load = t.elapsed();
            let (mut errs, mut audio_s, mut cpu_s) = (0.0, 0.0, 0.0);
            for (wav, reference) in &refs {
                let audio = crate::audio::read_wav(wav).unwrap();
                let t = std::time::Instant::now();
                let hyp = transcribe_blocking(&dir, id, Some("en"), &[], &audio).unwrap();
                cpu_s += t.elapsed().as_secs_f64();
                audio_s += audio.len() as f64 / SAMPLE_RATE as f64;
                errs += wer(reference, &hyp);
            }
            println!("| {} | {:.1}% | {:.3} | {:.1}s |", m.name, 100.0 * errs / refs.len() as f64, cpu_s / audio_s, load.as_secs_f64());
        }
    }

    fn terms_in(s: &str) -> Vec<String> {
        s.split_whitespace().map(|t| t.trim_start_matches(['"', '\'', '“', '‘', '(', '`']).trim_end_matches(['.', ',', ';', ':', '!', '?', '"', '\'', '”', '’', ')', '`']).to_string()).collect()
    }

    /// Whether `term` (one or more words) appears in `text` as whole tokens, case-sensitively.
    fn has_term(text: &[String], term: &str) -> bool {
        let t = terms_in(term);
        !t.is_empty() && text.windows(t.len()).any(|w| w == t.as_slice())
    }

    #[test]
    fn term_matching_is_whole_token_and_case_sensitive() {
        let raw = terms_in("Run kubectl get pods -n staging, then open `main.rs`.");
        assert!(has_term(&raw, "kubectl") && has_term(&raw, "-n") && has_term(&raw, "main.rs") && has_term(&raw, "get pods"));
        assert!(!has_term(&raw, "Kubectl") && !has_term(&raw, "main") && !has_term(&raw, "pod") && !has_term(&raw, "-"));
    }

    struct Clip {
        name: String,
        expected: String,
        terms: Vec<String>,
        raw: String,
        processed: String,
    }

    /// Developer-speech benchmark: for every installed local model, transcribes the WAVs made by
    /// desktop/bench/dev-speech/synthesize.sh and scores the raw transcript and the rule-based
    /// cleanup (docs/BENCHMARK.md).
    /// OPSTRELLIS_BENCH_DEV_WAVS=<dir> [OPSTRELLIS_BENCH_DEV_TSV=<sentences.tsv>] [OPSTRELLIS_TEST_MODELS=<dir>]
    /// [OPSTRELLIS_BENCH_VOCAB=terms] [OPSTRELLIS_HOTWORDS_SCORE=<score>]
    /// cargo test --release bench_dev_speech -- --ignored --nocapture
    fn test_models() -> PathBuf {
        PathBuf::from(std::env::var("OPSTRELLIS_TEST_MODELS").unwrap_or_else(|_| "/tmp/opstrellis-models".into()))
    }

    /// The sentences (expected text, terms) and the WAVs synthesize.sh rendered of them
    /// (name, path, sentence index), sorted by name.
    #[allow(clippy::type_complexity)]
    fn dev_clips() -> (Vec<(String, Vec<String>)>, Vec<(String, PathBuf, usize)>, PathBuf) {
        let wavs = PathBuf::from(std::env::var("OPSTRELLIS_BENCH_DEV_WAVS").expect("OPSTRELLIS_BENCH_DEV_WAVS: the directory written by synthesize.sh"));
        let tsv = std::env::var("OPSTRELLIS_BENCH_DEV_TSV").unwrap_or_else(|_| concat!(env!("CARGO_MANIFEST_DIR"), "/../bench/dev-speech/sentences.tsv").into());
        let rows: Vec<(String, Vec<String>)> = std::fs::read_to_string(&tsv)
            .unwrap_or_else(|e| panic!("{tsv}: {e}"))
            .lines()
            .skip(1)
            .map(|l| {
                let mut c = l.split('\t');
                let (_spoken, expected, terms) = (c.next(), c.next().expect("expected column"), c.next().unwrap_or(""));
                (expected.to_string(), terms.split('|').filter(|t| !t.is_empty()).map(String::from).collect())
            })
            .collect();
        let mut clips: Vec<(String, PathBuf, usize)> = std::fs::read_dir(&wavs)
            .unwrap_or_else(|e| panic!("{}: {e}", wavs.display()))
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "wav"))
            .map(|p| {
                let name = p.file_stem().unwrap().to_string_lossy().into_owned();
                let nn: usize = name.rsplit('-').next().and_then(|n| n.parse().ok()).unwrap_or_else(|| panic!("{name}: expected <voice>-<nn>.wav"));
                assert!((1..=rows.len()).contains(&nn), "{name}: no sentence {nn} in {tsv}");
                (name, p, nn - 1)
            })
            .collect();
        clips.sort();
        assert!(!clips.is_empty(), "no WAVs in {}", wavs.display());
        (rows, clips, wavs)
    }

    /// OPSTRELLIS_BENCH_VOCAB: "terms" (every term of the sentence file, like a dictionary of
    /// that size) or entries separated by `|`.
    fn bench_vocabulary(rows: &[(String, Vec<String>)]) -> Vec<String> {
        match std::env::var("OPSTRELLIS_BENCH_VOCAB").as_deref() {
            Ok("terms") => {
                let mut seen = std::collections::HashSet::new();
                rows.iter().flat_map(|r| r.1.clone()).filter(|t| seen.insert(t.clone())).collect()
            }
            Ok(list) => list.split('|').filter(|t| !t.is_empty()).map(String::from).collect(),
            Err(_) => Vec::new(),
        }
    }

    /// The options clean_up builds for a terminal or editor with AI off and the default cleanup settings.
    fn rules() -> crate::text::Options<'static> {
        crate::text::Options {
            remove_fillers: true,
            voice_commands: true,
            dictionary: &[],
            snippets: &[],
            tone: "none",
            english: true,
            technical: true,
            code: true,
            backticks: false,
            terms: true,
            preserve_formatting: false,
            clipboard: None,
            workspace: None,
            workspace_names: false,
            mentions: false,
        }
    }

    #[test]
    #[ignore]
    fn bench_dev_speech() {
        let models = test_models();
        let (rows, clips, wavs) = dev_clips();
        let opts = rules();
        let vocabulary = bench_vocabulary(&rows);

        println!("\n{} clips ({} sentences) from {}\n", clips.len(), rows.len(), wavs.display());
        println!("| model | clips | WER raw | WER after rules | terms raw | terms after rules | real-time factor |\n|---|---|---|---|---|---|---|");
        let mut details = Vec::new();
        for m in MODELS {
            if !is_installed(&models, m) {
                continue;
            }
            unload();
            transcribe_blocking(&models, m.id, Some("en"), &[], &vec![0; 8000]).unwrap();
            let (mut audio_s, mut cpu_s) = (0.0, 0.0);
            let (mut ref_words, mut err_raw, mut err_proc) = (0usize, 0.0, 0.0);
            let (mut terms, mut hit_raw, mut hit_proc) = (0usize, 0usize, 0usize);
            let mut scored: Vec<Clip> = Vec::new();
            for (name, wav, i) in &clips {
                let (expected, wanted) = &rows[*i];
                let audio = crate::audio::read_wav(wav).unwrap();
                let t = std::time::Instant::now();
                let raw = transcribe_blocking(&models, m.id, Some("en"), &vocabulary, &audio).unwrap();
                cpu_s += t.elapsed().as_secs_f64();
                audio_s += audio.len() as f64 / SAMPLE_RATE as f64;
                let processed = crate::text::process(&raw, &opts).text;
                let n = words(expected).len();
                ref_words += n;
                err_raw += wer(expected, &raw) * n as f64;
                err_proc += wer(expected, &processed) * n as f64;
                let (rt, pt) = (terms_in(&raw), terms_in(&processed));
                terms += wanted.len();
                hit_raw += wanted.iter().filter(|w| has_term(&rt, w)).count();
                hit_proc += wanted.iter().filter(|w| has_term(&pt, w)).count();
                scored.push(Clip { name: name.clone(), expected: expected.clone(), terms: wanted.clone(), raw, processed });
            }
            let pct = |a: f64, b: f64| 100.0 * a / b.max(1.0);
            println!(
                "| {} | {} | {:.1}% | {:.1}% | {:.1}% ({}/{}) | {:.1}% ({}/{}) | {:.3} |",
                m.name,
                clips.len(),
                pct(err_raw, ref_words as f64),
                pct(err_proc, ref_words as f64),
                pct(hit_raw as f64, terms as f64),
                hit_raw,
                terms,
                pct(hit_proc as f64, terms as f64),
                hit_proc,
                terms,
                cpu_s / audio_s
            );
            details.push((m.name, scored));
        }
        for (model, mut scored) in details {
            scored.sort_by(|a, b| wer(&b.expected, &b.processed).total_cmp(&wer(&a.expected, &a.processed)));
            println!("\nWorst 10 after rules, {model}:");
            for c in scored.iter().take(10) {
                println!("  {} (WER {:.0}%, terms {:?})\n    expected:  {}\n    raw:       {}\n    processed: {}", c.name, 100.0 * wer(&c.expected, &c.processed), c.terms, c.expected, c.raw.trim(), c.processed.trim());
            }
        }
    }

    fn level(frame: &[i16]) -> f64 {
        (frame.iter().map(|s| (*s as f64).powi(2)).sum::<f64>() / frame.len().max(1) as f64).sqrt()
    }

    /// `audio` with low-frequency-weighted noise added at `snr_db` below the speech level.
    fn with_noise(audio: &[i16], snr_db: f64) -> Vec<i16> {
        let loud: Vec<f64> = audio.chunks(800).map(level).filter(|l| *l >= 150.0).collect();
        let speech = (loud.iter().map(|l| l * l).sum::<f64>() / loud.len().max(1) as f64).sqrt();
        let (mut x, mut lp) = (0x2545_F491_4F6C_DD1Du64, 0.0f64);
        let noise: Vec<f64> = (0..audio.len())
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                lp = 0.85 * lp + 0.15 * ((x >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0);
                lp
            })
            .collect();
        let rms = (noise.iter().map(|n| n * n).sum::<f64>() / noise.len().max(1) as f64).sqrt().max(1e-9);
        let gain = speech / 10f64.powf(snr_db / 20.0) / rms;
        audio.iter().zip(&noise).map(|(s, n)| (*s as f64 + n * gain).clamp(-32768.0, 32767.0) as i16).collect()
    }

    /// Words of the previous preview that the next one no longer starts with.
    fn retracted(previews: &[String]) -> usize {
        previews
            .windows(2)
            .map(|p| {
                let (a, b): (Vec<&str>, Vec<&str>) = (p[0].split_whitespace().collect(), p[1].split_whitespace().collect());
                a.len() - a.iter().zip(&b).take_while(|(x, y)| x == y).count()
            })
            .sum()
    }

    /// Runs `step(recorded)` as the recording thread does: it wakes `live::TICK` after its last step ended
    /// and handles what was recorded by then, until the key is released at the end of the audio.
    /// Returns the time spent in steps and how long the release waited for a step still running.
    fn live_clock(samples: usize, mut step: impl FnMut(usize)) -> (std::time::Duration, std::time::Duration) {
        const RATE: f64 = SAMPLE_RATE as f64;
        let (total, mut clock, mut busy) = (samples as f64 / RATE, 0.0, 0.0);
        loop {
            clock += super::super::live::TICK.as_secs_f64();
            if clock >= total {
                return (std::time::Duration::from_secs_f64(busy), std::time::Duration::ZERO);
            }
            let t = std::time::Instant::now();
            step((clock * RATE) as usize);
            let spent = t.elapsed().as_secs_f64();
            (clock, busy) = (clock + spent, busy + spent);
            if clock >= total {
                return (std::time::Duration::from_secs_f64(busy), std::time::Duration::from_secs_f64(clock - total));
            }
        }
    }

    /// The phrase-by-phrase loop `live` replaced, for comparison: a cut at the last pause of at
    /// least 0.6 s by loudness, a preview of the last 5 s, and the rest cut the same way on release.
    fn old_dictation(id: &str, audio: &[i16], preview: bool, decode: &mut dyn FnMut(&[i16]) -> String) -> (String, Vec<String>, std::time::Duration, std::time::Duration) {
        use crate::audio::{is_silent, split_point};
        const RATE: usize = SAMPLE_RATE as usize;
        let longest = RATE * max_segment_secs(id, Some("en"));
        let (mut committed, mut texts, mut previews, mut last_preview) = (0usize, Vec::new(), Vec::new(), 0usize);
        let (busy, wait) = live_clock(audio.len(), |end| {
            let pending = &audio[committed..end];
            let cut = split_point(&pending[..pending.len().min(longest)], RATE * 6 / 10, longest - RATE);
            let shown = if let Some(cut) = cut {
                if !is_silent(&pending[..cut]) {
                    texts.push(decode(&pending[..cut]));
                }
                committed += cut;
                texts.join(" ")
            } else if preview && end - last_preview >= RATE * 9 / 10 {
                last_preview = end;
                let tail = &pending[pending.len().saturating_sub(RATE * 5)..];
                if is_silent(tail) {
                    return;
                }
                let t = decode(tail);
                texts.iter().map(String::as_str).chain([t.as_str()]).collect::<Vec<_>>().join(" ")
            } else {
                return;
            };
            if !shown.trim().is_empty() {
                previews.push(shown.trim().to_string());
            }
        });
        let released = std::time::Instant::now();
        let mut rest = &audio[committed..];
        if !is_silent(rest) {
            let mut parts = Vec::new();
            while rest.len() > longest {
                let cut = split_point(&rest[..longest], RATE * 6 / 10, longest - RATE).filter(|&c| c > 0).unwrap_or(longest);
                if !is_silent(&rest[..cut]) {
                    parts.push(decode(&rest[..cut]));
                }
                rest = &rest[cut..];
            }
            if parts.is_empty() || !is_silent(rest) {
                parts.push(decode(rest));
            }
            texts.push(parts.join(" "));
        }
        (texts.join(" ").trim().to_string(), previews, busy, wait + released.elapsed())
    }

    fn new_dictation(id: &str, audio: &[i16], preview: bool, decode: &mut dyn FnMut(&[i16]) -> Result<Decoded>) -> (String, Vec<String>, std::time::Duration, std::time::Duration) {
        let mut live = super::super::live::Live::new(plan(id, Some("en")));
        let mut previews = Vec::new();
        let (busy, wait) = live_clock(audio.len(), |end| {
            live.push(&audio[live.len()..end]);
            if let Some(s) = live.tick(decode, preview).unwrap() {
                previews.push(s);
            }
        });
        let released = std::time::Instant::now();
        live.push(&audio[live.len()..]);
        let text = live.finish(decode).unwrap();
        (text, previews, busy, wait + released.elapsed())
    }

    /// Long dictations: five consecutive sentences of one voice from the developer-speech set,
    /// joined with pauses of 0.25–1.2 s, clean, quiet (-24 dB) and with noise at 10 dB SNR.
    /// Each is recorded live (as `live_clock` times it) through the old phrase-by-phrase
    /// loop and through `live::Live`, and scored on the final transcript, the words the preview
    /// took back, and the time from release to text. The preview runs for the first voice's clean
    /// dictations (OPSTRELLIS_BENCH_PREVIEW=all: every one, none: no previews).
    /// OPSTRELLIS_BENCH_DEV_WAVS=<dir> [OPSTRELLIS_BENCH_DEV_TSV=<sentences.tsv>] [OPSTRELLIS_BENCH_MODEL=parakeet-unified-en]
    /// [OPSTRELLIS_BENCH_VOCAB=terms|a|b] [OPSTRELLIS_BENCH_LOOPS=old,new,whole] [OPSTRELLIS_BENCH_VARIANTS=clean,quiet,noisy]
    /// [OPSTRELLIS_BENCH_PREFIX=<start of a dictation's expected text>] [OPSTRELLIS_BENCH_DETAIL=1: previews and regressions]
    /// cargo test --release bench_live_dictation -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bench_live_dictation() {
        const RATE: usize = SAMPLE_RATE as usize;
        let models = test_models();
        let id = std::env::var("OPSTRELLIS_BENCH_MODEL").unwrap_or_else(|_| "parakeet-unified-en".into());
        let previews_for = std::env::var("OPSTRELLIS_BENCH_PREVIEW").unwrap_or_default();
        let (rows, clips, _) = dev_clips();
        let vocabulary = bench_vocabulary(&rows);
        let opts = rules();
        let gaps = [0.3, 0.8, 0.45, 1.2, 0.25];
        let mut voices: std::collections::BTreeMap<String, Vec<(PathBuf, usize)>> = Default::default();
        for (name, path, i) in &clips {
            voices.entry(name.rsplit_once('-').unwrap().0.to_string()).or_default().push((path.clone(), *i));
        }
        let first = voices.keys().next().cloned().unwrap();
        let prefix = std::env::var("OPSTRELLIS_BENCH_PREFIX").unwrap_or_default();
        // (voice, expected, terms, audio)
        let mut dictations = Vec::new();
        for (voice, list) in &voices {
            for group in list.chunks(5) {
                let mut audio = Vec::new();
                for (k, (path, _)) in group.iter().enumerate() {
                    audio.extend(crate::audio::read_wav(path).unwrap());
                    // The key is released 0.4 s after the last word.
                    let gap = if k + 1 == group.len() { 0.4 } else { gaps[k % gaps.len()] };
                    audio.extend(vec![0i16; (gap * RATE as f64) as usize]);
                }
                let expected = group.iter().map(|(_, i)| rows[*i].0.as_str()).collect::<Vec<_>>().join(" ");
                let terms: Vec<String> = group.iter().flat_map(|(_, i)| rows[*i].1.clone()).collect();
                if expected.starts_with(&prefix) {
                    dictations.push((voice.clone(), expected, terms, audio));
                }
            }
        }
        assert!(!dictations.is_empty(), "no dictation starts with OPSTRELLIS_BENCH_PREFIX={prefix:?}");
        let audio_s: f64 = dictations.iter().map(|d| d.3.len() as f64 / RATE as f64).sum();
        println!("\n{} dictations ({:.0} s of audio, {:.1} s each on average), model {id}, {} hotwords\n", dictations.len(), audio_s, audio_s / dictations.len() as f64, Decoder::new(&models, &id, Some("en"), &vocabulary).hotwords.lines().count());
        println!("| loop | audio | WER raw | WER as written | WER after rules | terms after rules | preview words taken back | release → text (median / p95) | CPU while recording |\n|---|---|---|---|---|---|---|---|---|");
        Decoder::new(&models, &id, Some("en"), &[]).decode(&vec![0; 8000]).unwrap();
        let variants: [(&str, fn(&[i16]) -> Vec<i16>); 3] = [("clean", |a| a.to_vec()), ("quiet", |a| a.iter().map(|s| s / 16).collect()), ("noisy", |a| with_noise(a, 10.0))];
        let only = |var: &str, all: &str| std::env::var(var).map_or(true, |v| v.split(',').any(|x| x == all));
        let detail = std::env::var("OPSTRELLIS_BENCH_DETAIL").is_ok();
        for (variant, transform) in variants.into_iter().filter(|(v, _)| only("OPSTRELLIS_BENCH_VARIANTS", v)) {
            let mut texts: std::collections::BTreeMap<&str, Vec<String>> = Default::default();
            for strategy in ["old", "new", "whole"].into_iter().filter(|s| only("OPSTRELLIS_BENCH_LOOPS", s)) {
                let mut err_written = 0.0;
                let (mut ref_words, mut err_raw, mut err_proc, mut terms, mut hits, mut back, mut previewed) = (0usize, 0.0, 0.0, 0usize, 0usize, 0usize, 0usize);
                let (mut releases, mut cpu) = (Vec::new(), 0.0);
                for (voice, expected, wanted, clean) in &dictations {
                    let audio = transform(clean);
                    let preview = match previews_for.as_str() {
                        "all" => true,
                        "none" => false,
                        _ => variant == "clean" && *voice == first,
                    };
                    let (text, previews, recording, release) = match strategy {
                        "old" => {
                            let mut d = Decoder::new(&models, &id, Some("en"), &[]);
                            old_dictation(&id, &audio, preview, &mut |a| d.decode(a).unwrap().text)
                        }
                        "new" => {
                            let mut d = Decoder::new(&models, &id, Some("en"), &vocabulary);
                            new_dictation(&id, &audio, preview, &mut |a| d.decode(a))
                        }
                        // One pass over the whole dictation on release: the most context, the longest wait.
                        _ => {
                            let t = std::time::Instant::now();
                            let text = Decoder::new(&models, &id, Some("en"), &vocabulary).decode(&audio).unwrap().text;
                            (text, Vec::new(), std::time::Duration::ZERO, t.elapsed())
                        }
                    };
                    if detail && preview && *voice == first && texts.get(strategy).is_none_or(|t| t.is_empty()) {
                        println!("\npreviews, {strategy}, first dictation:");
                        for p in &previews {
                            println!("  {p}");
                        }
                    }
                    texts.entry(strategy).or_default().push(text.clone());
                    let processed = crate::text::process(&text, &opts).text;
                    let n = words(expected).len();
                    ref_words += n;
                    err_raw += wer(expected, &text) * n as f64;
                    err_written += wer_written(expected, &text) * n as f64;
                    err_proc += wer(expected, &processed) * n as f64;
                    let pt = terms_in(&processed);
                    terms += wanted.len();
                    hits += wanted.iter().filter(|w| has_term(&pt, w)).count();
                    if preview {
                        back += retracted(&previews);
                        previewed += 1;
                    }
                    releases.push(release.as_secs_f64() * 1000.0);
                    cpu += recording.as_secs_f64();
                }
                releases.sort_by(f64::total_cmp);
                let pct = |a: f64, b: f64| 100.0 * a / b.max(1.0);
                let back = if previewed > 0 { format!("{:.1} per dictation", back as f64 / previewed as f64) } else { "-".into() };
                println!(
                    "| {strategy} | {variant} | {:.1}% | {:.1}% | {:.1}% | {:.1}% | {back} | {:.0} / {:.0} ms | {:.2} s per s |",
                    pct(err_raw, ref_words as f64),
                    pct(err_written, ref_words as f64),
                    pct(err_proc, ref_words as f64),
                    pct(hits as f64, terms as f64),
                    releases[releases.len() / 2],
                    releases[(releases.len() * 95 / 100).min(releases.len() - 1)],
                    cpu / audio_s
                );
            }
            if let (true, Some(old), Some(new)) = (detail, texts.get("old"), texts.get("new")) {
                let mut worst: Vec<usize> = (0..old.len()).collect();
                worst.sort_by(|&a, &b| (wer(&dictations[b].1, &new[b]) - wer(&dictations[b].1, &old[b])).total_cmp(&(wer(&dictations[a].1, &new[a]) - wer(&dictations[a].1, &old[a]))));
                println!("\nNew worse than old most, {variant}:");
                for &i in worst.iter().take(3) {
                    println!("  expected: {}\n  old ({:.0}%): {}\n  new ({:.0}%): {}", dictations[i].1, 100.0 * wer(&dictations[i].1, &old[i]), old[i], 100.0 * wer(&dictations[i].1, &new[i]), new[i]);
                }
            }
        }
    }
}
