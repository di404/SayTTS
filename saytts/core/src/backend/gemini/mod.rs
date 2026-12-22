//! Gemini TTS，走 Google Cloud 的 Agent Platform（aiplatform.googleapis.com），不走 AI Studio：
//! AI Studio 的 key 上 Gemini TTS 每天只能调 100 次，Agent Platform 按项目的配额和计费走。
//! 认证用 Google 账号登录（OAuth），请求发到用户自己的项目里。只提供朗读。

mod tts;

use std::sync::Arc;

use anyhow::{Result, bail, ensure};

use super::{Auth, AuthKind, Creds, PresetVoice, Provider, TtsSpec};
use crate::{google::Tokens, net::HttpKit};

pub const PROVIDER: Provider = Provider {
    id: "gemini",
    name: "Gemini",
    auth: AuthKind::Google,
    tts: Some(TtsSpec { models: &tts::MODELS, voices: &VOICES, add_voice: false, build: |c| Ok(Arc::new(Gemini::new(c)?)) }),
    stt: None,
};

/// 可选的区域。文档说流式合成用 us / eu 首包更快；global 由 Google 就近分配。
pub const LOCATIONS: [&str; 3] = ["us", "eu", "global"];

/// 一个 Google Cloud 项目里的 Gemini TTS。
#[derive(Clone)]
struct Gemini {
    http: HttpKit,
    tokens: Arc<Tokens>,
    project: Arc<str>,
    /// streamGenerateContent 的完整地址（不含模型名之后的部分）
    base: Arc<str>,
}

impl Gemini {
    fn new(c: &Creds) -> Result<Self> {
        let Auth::Google { tokens, project, location } = &c.auth else { bail!("Gemini 要用 Google 账号登录") };
        let project = project.trim();
        ensure!(!project.is_empty(), "没有填写 Google Cloud 项目 ID");
        let location = location.trim();
        ensure!(LOCATIONS.contains(&location), "不支持的区域 {location}");
        let host = match location {
            "global" => "aiplatform.googleapis.com".to_string(),
            l => format!("aiplatform.{l}.rep.googleapis.com"),
        };
        let base = format!("https://{host}/v1/projects/{project}/locations/{location}/publishers/google/models");
        Ok(Self { http: c.http.clone(), tokens: tokens.clone(), project: project.into(), base: base.into() })
    }
}

/// 预置声音。名字是 Google 的，说明是性别和官方给的音色描述。第一个是默认声音。
pub const VOICES: [PresetVoice; 30] = [
    v("Kore", "女声 · 坚定"),
    v("Puck", "男声 · 活泼"),
    v("Zephyr", "女声 · 明亮"),
    v("Charon", "男声 · 知性"),
    v("Leda", "女声 · 年轻"),
    v("Fenrir", "男声 · 激昂"),
    v("Aoede", "女声 · 轻快"),
    v("Orus", "男声 · 坚定"),
    v("Achernar", "女声 · 柔和"),
    v("Achird", "男声 · 友好"),
    v("Algenib", "男声 · 沙哑"),
    v("Algieba", "男声 · 顺滑"),
    v("Alnilam", "男声 · 坚定"),
    v("Autonoe", "女声 · 明亮"),
    v("Callirrhoe", "女声 · 随和"),
    v("Despina", "女声 · 顺滑"),
    v("Enceladus", "男声 · 气声"),
    v("Erinome", "女声 · 清晰"),
    v("Gacrux", "女声 · 成熟"),
    v("Iapetus", "男声 · 清晰"),
    v("Laomedeia", "女声 · 活泼"),
    v("Pulcherrima", "女声 · 直率"),
    v("Rasalgethi", "男声 · 知性"),
    v("Sadachbia", "男声 · 生动"),
    v("Sadaltager", "男声 · 博学"),
    v("Schedar", "男声 · 平稳"),
    v("Sulafat", "女声 · 温暖"),
    v("Umbriel", "男声 · 随和"),
    v("Vindemiatrix", "女声 · 温柔"),
    v("Zubenelgenubi", "男声 · 随意"),
];

const fn v(id: &'static str, desc: &'static str) -> PresetVoice {
    PresetVoice { id, name: id, desc }
}
