//! Gemini TTS：POST {model}:streamGenerateContent?alt=sse。每个 SSE 事件带一段 base64 的
//! 24 kHz 单声道 PCM16（小端），在 candidates[0].content.parts[].inlineData.data 里。

use std::time::Duration;

use anyhow::anyhow;
use base64::Engine;
use futures_util::{StreamExt, future::BoxFuture};
use serde_json::{Value, json};

use super::Gemini;
use crate::{
    google::AuthError,
    net::describe,
    tts::{OnAudio, SpeechError, Tts, TtsRequest},
};

const RATE: u32 = 24000;
/// 第一个是默认模型。flash-lite 更便宜、首包更快；flash 音质和表现力更好。
pub const MODELS: [&str; 2] = ["gemini-3.8-flash-tts", "gemini-3.8-flash-lite-tts"];

impl Tts for Gemini {
    fn rate(&self) -> u32 {
        RATE
    }

    fn request(&self, req: TtsRequest, fresh: bool, on_audio: OnAudio) -> BoxFuture<'static, Result<(), SpeechError>> {
        let g = self.clone();
        Box::pin(async move { request(&g, req, fresh, on_audio).await })
    }

    /// 连接是热的时候首包约 0.9 秒，冷的（要先换 token、建 TLS 连接）要 3 秒多。
    /// 补发等得太短，冷的第一句就会多发一个请求。
    fn hedge_after(&self) -> Duration {
        Duration::from_secs(4)
    }

    /// 同时做两件事：换好 access token（在 oauth2.googleapis.com），
    /// 和在 aiplatform 的地址上建一条连接（读一下模型信息，不计费）。第一句话就不用等这两样。
    fn warm(&self) -> BoxFuture<'static, ()> {
        let g = self.clone();
        Box::pin(async move {
            let conn = async {
                if let Ok(r) = g.http.http.get(format!("{}/{}", g.base, MODELS[0])).send().await {
                    let _ = r.bytes().await;
                }
            };
            let _ = futures_util::join!(g.tokens.token(), conn);
        })
    }
}

async fn request(g: &Gemini, req: TtsRequest, fresh: bool, mut on_audio: OnAudio) -> Result<(), SpeechError> {
    let token = g.tokens.token().await.map_err(|e| match e {
        AuthError::Expired(e) => SpeechError::Fatal(e),
        AuthError::Network(e) => SpeechError::Retryable(e),
    })?;
    let body = json!({
        "contents": [{ "role": "user", "parts": [{ "text": req.text }] }],
        "generationConfig": {
            "responseModalities": ["AUDIO"],
            "speechConfig": { "voiceConfig": { "voice": req.voice } },
        },
    });
    let client = if fresh { &g.http.fresh } else { &g.http.http };
    let resp = client
        .post(format!("{}/{}:streamGenerateContent?alt=sse", g.base, req.model))
        .bearer_auth(&token)
        // 用户账号登录时，配额和计费记在这个项目上
        .header("x-goog-user-project", &*g.project)
        .json(&body)
        .send()
        .await
        .map_err(|e| anyhow!("TTS 请求失败：{}", g.tokens.redact(&describe(&e))))?;
    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        let msg = short(&api_error(&text));
        let e = anyhow!("TTS HTTP {}：{msg}", status.as_u16());
        return Err(match status.as_u16() {
            // token 被提前作废：下次重新换
            401 => {
                g.tokens.invalidate().await;
                SpeechError::Retryable(e)
            }
            // 403：没开通 API、账号没有权限、项目没绑结算账号。重发也没用，原样告诉用户
            429 => SpeechError::Retryable(e),
            s if (400..500).contains(&s) => SpeechError::Fatal(e),
            _ => SpeechError::Retryable(e),
        });
    }

    let mut sse = Sse::default();
    let mut odd: Option<u8> = None; // 上一块剩下的半个字节
    let mut got_audio = false;
    let mut stream = resp.bytes_stream();
    let mut emit = |data: &str, odd: &mut Option<u8>, got_audio: &mut bool| -> Result<(), SpeechError> {
        let mut bytes = event_audio(data)?;
        if let Some(b) = odd.take() {
            bytes.insert(0, b);
        }
        if bytes.len() % 2 == 1 {
            *odd = bytes.pop();
        }
        let pcm: Vec<i16> = bytes.as_chunks::<2>().0.iter().map(|c| i16::from_le_bytes([c[0], c[1]])).collect();
        if !pcm.is_empty() {
            *got_audio = true;
            on_audio(pcm);
        }
        Ok(())
    };
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| anyhow!("TTS 连接中断：{}", describe(&e)))?;
        for data in sse.push(&chunk) {
            emit(&data, &mut odd, &mut got_audio)?;
        }
    }
    if let Some(data) = sse.finish() {
        emit(&data, &mut odd, &mut got_audio)?;
    }
    if !got_audio {
        return Err(anyhow!("TTS 没有返回音频").into());
    }
    Ok(())
}

/// 一个 SSE 事件里的音频字节。事件里带 error 时报错。
fn event_audio(data: &str) -> Result<Vec<u8>, SpeechError> {
    let v: Value = serde_json::from_str(data).map_err(|e| anyhow!("TTS 返回的数据无法解析：{e}"))?;
    if v.get("error").is_some() {
        return Err(anyhow!("TTS 出错：{}", short(&api_error(data))).into());
    }
    let mut out = Vec::new();
    let parts = v["candidates"][0]["content"]["parts"].as_array().map(Vec::as_slice).unwrap_or_default();
    for p in parts {
        if let Some(b64) = p["inlineData"]["data"].as_str() {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| anyhow!("TTS 音频解码失败：{e}"))?;
            out.extend(bytes);
        }
    }
    // 内容被安全过滤拦下时没有音频，只有 finishReason
    if out.is_empty()
        && let Some(r) = v["candidates"][0]["finishReason"].as_str()
        && !matches!(r, "STOP" | "FINISH_REASON_UNSPECIFIED")
    {
        return Err(SpeechError::Fatal(anyhow!("TTS 没有合成这句（{r}）")));
    }
    Ok(out)
}

/// 把字节流切成 SSE 事件，交出每个事件的 data（多行 data 用换行连起来）。事件可能被拆在几块里。
#[derive(Default)]
struct Sse {
    buf: Vec<u8>,
}

impl Sse {
    fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some((end, sep)) = find_blank_line(&self.buf) {
            let event: Vec<u8> = self.buf.drain(..end + sep).take(end).collect();
            if let Some(d) = event_data(&event) {
                out.push(d);
            }
        }
        out
    }

    /// 流结束时最后一个事件后面可能没有空行。
    fn finish(&mut self) -> Option<String> {
        let event = std::mem::take(&mut self.buf);
        event_data(&event)
    }
}

/// 第一个空行（事件分隔）的位置和分隔符长度。支持 \n\n、\r\n\r\n。
fn find_blank_line(b: &[u8]) -> Option<(usize, usize)> {
    (0..b.len()).find_map(|i| {
        if b[i..].starts_with(b"\r\n\r\n") {
            Some((i, 4))
        } else if b[i..].starts_with(b"\n\n") {
            Some((i, 2))
        } else {
            None
        }
    })
}

fn event_data(event: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(event);
    let lines: Vec<&str> = text
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(|l| l.strip_prefix(' ').unwrap_or(l))
        .collect();
    let data = lines.join("\n");
    (!data.trim().is_empty()).then_some(data)
}

/// Google 的错误体是 `{"error": {"message": ..}}`，流式接口有时包成数组。
fn api_error(body: &str) -> String {
    let v: Value = serde_json::from_str(body).unwrap_or_default();
    let v = if v.is_array() { &v[0] } else { &v };
    v["error"]["message"].as_str().map(str::to_string).unwrap_or_else(|| body.to_string())
}

fn short(s: &str) -> String {
    s.chars().take(300).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn audio_event(bytes: &[u8]) -> String {
        let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
        format!(r#"{{"candidates":[{{"content":{{"role":"model","parts":[{{"inlineData":{{"mimeType":"audio/l16","data":"{b64}"}}}}]}}}}]}}"#)
    }

    #[test]
    fn sse_events_split_across_chunks() {
        let a = audio_event(&[1, 0, 2, 0]);
        let b = audio_event(&[3, 0]);
        let stream = format!("data: {a}\r\n\r\ndata: {b}\n\n");
        let mut sse = Sse::default();
        let mut got = Vec::new();
        for piece in stream.as_bytes().chunks(7) {
            got.extend(sse.push(piece));
        }
        assert_eq!(got, vec![a, b]);
        assert_eq!(sse.finish(), None);
    }

    #[test]
    fn last_event_without_blank_line() {
        let a = audio_event(&[1, 0]);
        let mut sse = Sse::default();
        assert!(sse.push(format!("data: {a}").as_bytes()).is_empty());
        assert_eq!(sse.finish(), Some(a));
    }

    #[test]
    fn audio_and_end_events() {
        assert_eq!(event_audio(&audio_event(&[1, 0, 2, 0])).unwrap(), vec![1, 0, 2, 0]);
        let end = r#"{"candidates":[{"content":{"role":"model","parts":[]},"finishReason":"STOP"}],"usageMetadata":{}}"#;
        assert!(event_audio(end).unwrap().is_empty());
        let blocked = r#"{"candidates":[{"finishReason":"SAFETY"}]}"#;
        assert!(!event_audio(blocked).unwrap_err().retryable());
        assert!(event_audio(r#"{"error":{"code":500,"message":"boom"}}"#).is_err());
    }

    #[test]
    fn error_body_message() {
        assert_eq!(api_error(r#"[{"error":{"code":403,"message":"denied"}}]"#), "denied");
        assert_eq!(api_error(r#"{"error":{"code":403,"message":"denied"}}"#), "denied");
        assert_eq!(api_error("plain"), "plain");
    }
}
