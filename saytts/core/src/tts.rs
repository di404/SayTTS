//! 朗读后端的接口，和不分平台的合成策略（补发、重试）。
//! 各平台只实现“发一个请求、把 PCM 交出来”，见 `backend::*::tts`。

use std::{sync::Arc, time::Duration};

use anyhow::{Result, anyhow, bail};
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use tokio::{sync::mpsc, task::JoinHandle};

/// 网络偶尔会让一个请求迟迟没有音频。一个请求发出这么久还没有音频，就在新连接上补发一个，
/// 哪个先出声用哪个，其余的立即取消。各平台可以用 `Tts::hedge_after` 换成自己的值。
pub const HEDGE_AFTER: Duration = Duration::from_secs(2);
/// 一句最多发这么多个请求（第一个、补发的、失败后重发的）。
const MAX_ATTEMPTS: usize = 3;

pub type OnAudio = Box<dyn FnMut(Vec<i16>) + Send>;

/// 一个朗读平台。返回的 future 自带所需的数据（'static），可以直接交给 tokio::spawn。
pub trait Tts: Send + Sync {
    /// 交出来的 PCM 是多少 Hz，单声道 i16。
    fn rate(&self) -> u32;

    /// 发一个合成请求，每收到一块音频调用一次 `on_audio`。只有收到过音频才返回 Ok。
    /// `fresh` 为真时用新连接（补发用：旧连接可能卡住了）。
    fn request(&self, req: TtsRequest, fresh: bool, on_audio: OnAudio) -> BoxFuture<'static, Result<(), SpeechError>>;

    /// 一个请求多久没有音频就补发。要比这个平台正常的首包时间长，否则每句都会多发（多计费）一个请求。
    fn hedge_after(&self) -> Duration {
        HEDGE_AFTER
    }

    /// 预热：让连接池里有一条建好的连接。默认什么也不做。
    fn warm(&self) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }

    /// 账号里自己的声音（自己训练或上传的）。平台没有这个概念就返回空。
    fn account_voices(&self) -> BoxFuture<'static, Result<Vec<Voice>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// 按用户粘贴的链接或 ID 查一个声音。只有 `TtsSpec::add_voice` 为真的平台实现它。
    fn find_voice(&self, _input: String) -> BoxFuture<'static, Result<Voice>> {
        Box::pin(async { bail!("这个平台不能按链接添加声音") })
    }
}

#[derive(Debug, Clone)]
pub struct TtsRequest {
    pub model: String,
    pub voice: String,
    pub text: String,
}

/// 界面上列出的一个声音。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Voice {
    pub id: String,
    pub name: String,
    pub desc: String,
}

/// 后端报告的错误，分两类：重发也没用的（key 无效、余额不足、参数错），和值得重发的（网络、服务端忙）。
#[derive(Debug)]
pub enum SpeechError {
    Fatal(anyhow::Error),
    Retryable(anyhow::Error),
}

impl SpeechError {
    pub fn retryable(&self) -> bool {
        matches!(self, Self::Retryable(_))
    }
    pub fn into_inner(self) -> anyhow::Error {
        match self {
            Self::Fatal(e) | Self::Retryable(e) => e,
        }
    }
}

/// 没有特别说明的错误（网络断了之类）按值得重发处理。
impl From<anyhow::Error> for SpeechError {
    fn from(e: anyhow::Error) -> Self {
        Self::Retryable(e)
    }
}

/// 合成一句话。每收到一块音频调用一次 `on_audio`（`tts.rate()` Hz 单声道 i16），音频只来自一个请求。
/// 返回时整句已合成完。调用方 drop 这个 future 就会中止所有请求。
pub async fn synthesize(tts: &Arc<dyn Tts>, req: &TtsRequest, mut on_audio: impl FnMut(Vec<i16>)) -> Result<()> {
    let req = &TtsRequest { text: spell_digits(&req.text), ..req.clone() };
    enum Msg {
        Audio(usize, Vec<i16>),
        End(usize, Result<(), SpeechError>),
    }
    let (tx, mut rx) = mpsc::unbounded_channel();
    let start = |i: usize| {
        let audio = tx.clone();
        let end = tx.clone();
        let fut = tts.request(
            req.clone(),
            i > 0,
            Box::new(move |c| {
                let _ = audio.send(Msg::Audio(i, c));
            }),
        );
        tokio::spawn(async move {
            let r = fut.await;
            let _ = end.send(Msg::End(i, r));
        })
    };
    let mut attempts = Attempts(Vec::new());
    let mut running = 0;
    let mut winner = None;
    let mut launch = Some(String::new()); // 要发新请求时，是发它的原因
    // 致命错误：不再发新请求，已经发出的等它们结束
    let mut fatal: Option<anyhow::Error> = None;
    let mut last: Option<anyhow::Error> = None;
    let hedge_after = tts.hedge_after();
    let hedge = tokio::time::sleep(hedge_after);
    tokio::pin!(hedge);
    loop {
        if let Some(why) = launch.take() {
            let i = attempts.0.len();
            if cfg!(debug_assertions) && i > 0 {
                eprintln!("[tts] 第 {} 个请求：{why}", i + 1);
            }
            attempts.0.push(start(i));
            running += 1;
            // 每发一个请求都重新计时：失败后重发的那个也要有人兜底
            hedge.as_mut().reset(tokio::time::Instant::now() + hedge_after);
        }
        let more = winner.is_none() && fatal.is_none() && attempts.0.len() < MAX_ATTEMPTS;
        tokio::select! {
            m = rx.recv() => match m {
                Some(Msg::Audio(i, c)) => {
                    if winner.is_none() {
                        winner = Some(i);
                        attempts.abort_except(i);
                    }
                    if winner == Some(i) {
                        on_audio(c);
                    }
                }
                Some(Msg::End(i, r)) => {
                    if winner == Some(i) {
                        return r.map_err(SpeechError::into_inner);
                    }
                    if winner.is_some() {
                        continue;
                    }
                    running -= 1;
                    let e = r.err().unwrap_or_else(|| SpeechError::Retryable(anyhow!("TTS 没有返回音频")));
                    let retry = e.retryable();
                    let e = e.into_inner();
                    if !retry {
                        fatal.get_or_insert(e);
                    } else if more {
                        launch = Some(format!("上一个失败（{e:#}）"));
                        continue;
                    } else {
                        last = Some(e);
                    }
                    if running == 0 {
                        return Err(fatal.or(last).unwrap_or_else(|| anyhow!("TTS 没有返回音频")));
                    }
                }
                None => bail!("TTS 请求意外结束"),
            },
            _ = &mut hedge, if more && running == 1 => launch = Some(format!("{:.1} 秒没有音频", hedge_after.as_secs_f32())),
        }
    }
}

/// 一句话的所有请求任务。drop 时全部中止。
struct Attempts(Vec<JoinHandle<()>>);

impl Attempts {
    fn abort_except(&self, keep: usize) {
        for (i, t) in self.0.iter().enumerate() {
            if i != keep {
                t.abort();
            }
        }
    }
}

impl Drop for Attempts {
    fn drop(&mut self) {
        for t in &self.0 {
            t.abort();
        }
    }
}

/// 连续这么多个阿拉伯数字以上，就逐个数字念。
const SPELL_MIN_DIGITS: usize = 3;

/// 转写常把“一二三”写成 `123`，而朗读服务会把它当成一个数念成“一百二十三”。
/// 所以发给朗读之前，把连续的长数字串换成逐位的汉字（`123` → `一二三`）。
/// 短的（`30`、`5`）保持原样，让服务按平常的数念；界面上显示的文字不受影响。
pub fn spell_digits(text: &str) -> String {
    const ZH: [char; 10] = ['零', '一', '二', '三', '四', '五', '六', '七', '八', '九'];
    let mut out = String::with_capacity(text.len());
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut String| {
        if run.chars().count() >= SPELL_MIN_DIGITS {
            out.extend(run.chars().map(|c| ZH[c.to_digit(10).unwrap() as usize]));
        } else {
            out.push_str(run);
        }
        run.clear();
    };
    for c in text.chars() {
        if c.is_ascii_digit() {
            run.push(c);
        } else {
            flush(&mut run, &mut out);
            out.push(c);
        }
    }
    flush(&mut run, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::spell_digits;

    #[test]
    fn long_digit_runs_are_spelled() {
        assert_eq!(spell_digits("123"), "一二三");
        assert_eq!(spell_digits("房间 2024 号"), "房间 二零二四 号");
        assert_eq!(spell_digits("我是1001"), "我是一零零一");
    }

    #[test]
    fn short_numbers_are_kept() {
        assert_eq!(spell_digits("我有 5 个，30 分钟"), "我有 5 个，30 分钟");
        assert_eq!(spell_digits("没有数字"), "没有数字");
    }
}
