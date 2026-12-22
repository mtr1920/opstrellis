//! AssemblyAI: batch (upload + transcript + poll) and streaming v3 WebSocket.
//! https://www.assemblyai.com/docs/api-reference/streaming-api/streaming-api

use super::ws::{self, Message, Ws};
use super::{check, pcm_bytes, send, PartialFn, Request, HTTP};
use crate::audio::{to_wav, SAMPLE_RATE};
use anyhow::{anyhow, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::sync::mpsc::UnboundedReceiver;

const API: &str = "https://api.assemblyai.com/v2";

pub async fn transcribe(key: &str, model: &str, req: &Request<'_>) -> Result<String> {
    let up: Value = check("assemblyai", send(HTTP.post(format!("{API}/upload")).header("authorization", key).body(to_wav(req.audio))).await?)
        .await?
        .json()
        .await?;
    let upload_url = up["upload_url"].as_str().ok_or_else(|| anyhow!("assemblyai: upload failed"))?;
    let mut body = json!({ "audio_url": upload_url, "punctuate": true, "format_text": true });
    // A streaming-only model isn't valid here. For a language it doesn't know, the API uses Universal-2.
    let streaming_only = model.contains("streaming") || model.contains("realtime");
    body["speech_models"] = json!([if model.is_empty() || streaming_only { "assemblyai-stt-3-7" } else { model }]);
    match req.language {
        Some(l) => body["language_code"] = json!(l),
        None => body["language_detection"] = json!(true),
    }
    if !req.vocabulary.is_empty() {
        body["keyterms_prompt"] = json!(req.vocabulary.iter().take(100).collect::<Vec<_>>());
    }
    let t: Value = check("assemblyai", send(HTTP.post(format!("{API}/transcript")).header("authorization", key).json(&body)).await?)
        .await?
        .json()
        .await?;
    let id = t["id"].as_str().ok_or_else(|| anyhow!("assemblyai: no transcript id"))?;
    for _ in 0..240 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let t: Value = check("assemblyai", send(HTTP.get(format!("{API}/transcript/{id}")).header("authorization", key)).await?)
            .await?
            .json()
            .await?;
        match t["status"].as_str() {
            Some("completed") => return Ok(t["text"].as_str().unwrap_or("").to_string()),
            Some("error") => return Err(anyhow!("assemblyai: {}", t["error"].as_str().unwrap_or("transcription failed"))),
            _ => {}
        }
    }
    Err(anyhow!("assemblyai: timed out"))
}

/// The languages its realtime models know. Others are transcribed after recording, by a model that knows them.
const STREAMED: &[&str] = &[
    "af", "ar", "yue", "ca", "da", "nl", "en", "et", "fi", "fr", "gl", "de", "he", "hi", "it", "ja", "ko", "zh", "mr", "no", "nn", "fa", "pt", "ro", "ru", "es",
    "sv", "tr", "ur", "vi", "xh", "zu",
];

fn stream_url(model: &str, language: Option<&str>, vocabulary: &[String]) -> Result<String> {
    // Batch model names aren't valid here.
    let model = if model.contains("realtime") || model == "universal-3-6-pro" { model } else { "assemblyai-stt-3-7-realtime" };
    let list = |v: &[&str]| anyhow::Ok(urlencoding::encode(&serde_json::to_string(v)?).into_owned());
    let mut url = format!("wss://streaming.assemblyai.com/v3/ws?sample_rate={SAMPLE_RATE}&encoding=pcm_s16le&speech_model={}", urlencoding::encode(model));
    if let Some(l) = language {
        anyhow::ensure!(STREAMED.contains(&l), "assemblyai: no live transcription in this language");
        url.push_str(&format!("&language_codes={}", list(&[l])?));
    }
    if !vocabulary.is_empty() {
        url.push_str(&format!("&keyterms_prompt={}", list(&vocabulary.iter().take(100).map(String::as_str).collect::<Vec<_>>())?));
    }
    Ok(url)
}

pub async fn connect(key: &str, model: &str, language: Option<&str>, vocabulary: &[String]) -> Result<Ws> {
    ws::connect(&stream_url(model, language, vocabulary)?, &[("Authorization", key)]).await
}

pub async fn run(ws: Ws, mut audio: UnboundedReceiver<Vec<i16>>, on_partial: PartialFn) -> Result<String> {
    let (mut sink, mut source) = ws.split();
    let sender = tokio::spawn(async move {
        while let Some(chunk) = audio.recv().await {
            sink.send(Message::Binary(pcm_bytes(&chunk).into())).await?;
        }
        sink.send(Message::Text(r#"{"type":"Terminate"}"#.into())).await?;
        anyhow::Ok(sink)
    });
    // turn_order -> best transcript so far (formatted version replaces the raw one).
    let mut turns: BTreeMap<u64, String> = BTreeMap::new();
    while let Some(msg) = source.next().await {
        let msg = msg?;
        let Message::Text(t) = msg else {
            if let Message::Close(frame) = msg {
                ws::check_close(&frame)?;
                break;
            }
            continue;
        };
        let v: Value = serde_json::from_str(&t)?;
        match v["type"].as_str() {
            Some("Turn") => {
                let order = v["turn_order"].as_u64().unwrap_or(0);
                turns.insert(order, v["transcript"].as_str().unwrap_or("").trim().to_string());
                on_partial(join(&turns));
            }
            Some("Termination") => break,
            _ if v.get("error").is_some() => {
                return Err(anyhow!("assemblyai: {}", v["error"].as_str().unwrap_or("stream error")))
            }
            _ => {}
        }
    }
    ws::check_sender(sender).await?;
    Ok(join(&turns))
}

fn join(turns: &BTreeMap<u64, String>) -> String {
    turns.values().filter(|t| !t.is_empty()).cloned().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streams_with_a_streaming_model_in_the_chosen_language() {
        let url = stream_url("assemblyai-stt-3-7", Some("es"), &["Ops & Co".into()]).unwrap();
        assert!(url.contains("&speech_model=assemblyai-stt-3-7-realtime&language_codes=%5B%22es%22%5D&keyterms_prompt=%5B%22Ops%20%26%20Co%22%5D"), "{url}");
        assert!(!stream_url("universal-3-6-pro", None, &[]).unwrap().contains("language"));
        assert!(stream_url("assemblyai-stt-3-7", Some("pl"), &[]).is_err(), "transcribed after recording instead");
    }

    #[tokio::test]
    async fn streaming_protocol() {
        let script = vec![
            r#"{"type":"Begin","id":"x"}"#.to_string(),
            r#"{"type":"Turn","turn_order":0,"end_of_turn":false,"transcript":"hello wor"}"#.to_string(),
            r#"{"type":"Turn","turn_order":0,"end_of_turn":true,"transcript":"hello world"}"#.to_string(),
            r#"{"type":"Turn","turn_order":0,"end_of_turn":true,"turn_is_formatted":true,"transcript":"Hello world."}"#.to_string(),
            r#"{"type":"Turn","turn_order":1,"end_of_turn":true,"turn_is_formatted":true,"transcript":"Bye."}"#.to_string(),
            r#"{"type":"Termination"}"#.to_string(),
        ];
        let (url, peer) = ws::scripted_peer("Terminate", script).await;
        let socket = ws::connect(&url, &[("Authorization", "k")]).await.unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(run(socket, rx, std::sync::Arc::new(|_| {})));
        tx.send(vec![0i16; 800]).unwrap();
        drop(tx);
        assert_eq!(task.await.unwrap().unwrap(), "Hello world. Bye.");
        assert_eq!(peer.await.unwrap().0, 1600);
    }

    #[tokio::test]
    #[ignore]
    async fn assemblyai_live() {
        let key = std::env::var("ASSEMBLYAI_API_KEY").expect("ASSEMBLYAI_API_KEY");
        let audio = super::super::sample_audio();
        let text = transcribe(&key, "assemblyai-stt-3-7", &Request { audio: &audio, language: None, vocabulary: &["OpsTrellis".into()] }).await.unwrap();
        assert!(text.to_lowercase().contains("yellow lamps"), "{text}");
    }
}
