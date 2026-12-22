#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! 桌面外壳：设置、API key 和 Google 登录、按键说话快捷键、OBS 字幕页。
//! 采集、转写、朗读、播放都在 saytts-core 里，界面只负责显示和改设置。

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Listener, Manager, State, webview::PageLoadEvent};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};
use tokio::sync::mpsc;
use saytts_core::{
    audio::{self, DeviceInfo},
    backend::{self, Auth, AuthKind, Creds, PresetVoice, Provider, ProviderInfo},
    endpointer::Mode,
    google::{self, TokenCache, Tokens},
    net::HttpKit,
    overlay::Overlay,
    pipeline::{Event, Input, ListenConfig, Pipeline, Sink, SpeakConfig},
    queue::{self, VoiceConfig},
    stt::Stt,
    tts::{Tts, Voice},
};

const PREVIEW_TEXT: &str = "大家好，这是现在选中的声音。";
/// 一句播完后，字幕再留这么久。
const LINGER: std::time::Duration = std::time::Duration::from_millis(1500);
/// 运行中多久检查一次设备：设备断开、或用“系统默认”时默认设备换了，就重新打开。
const DEVICE_CHECK: std::time::Duration = std::time::Duration::from_secs(2);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
struct Settings {
    input: String,
    output: String,
    /// 空字符串表示不监听。
    monitor: String,
    /// 0.0–1.0
    monitor_volume: f32,
    /// 主界面上临时关掉监听。只把监听音量压到 0，不换设备，所以不用重启链路。
    monitor_muted: bool,
    /// 监听出声时不收音。监听用外放时防止朗读被麦克风收进去，代价是这段时间说的话会丢。
    echo_gate: bool,
    /// "auto" 或 "ptt"
    mode: String,
    ptt_key: String,
    /// 全局发送输入框文本的快捷键，空字符串表示不启用
    say_key: String,
    gate_ms: u32,
    /// 自动断句时一句最长多少秒，超过就在下一个短停顿处切开
    max_s: u32,
    /// 朗读用哪个平台（Provider.id）
    tts_provider: String,
    /// 转写用哪个平台（Provider.id）
    stt_provider: String,
    /// 每个平台各自选的模型和声音，键是 Provider.id。换平台再换回来，原来的选择还在。
    voices: HashMap<String, VoiceConfig>,
    /// 每个平台上用户按链接添加的声音，键是 Provider.id
    added_voices: HashMap<String, Vec<Voice>>,
    /// 专有名词表
    vocabulary: Vec<String>,
    proxy: String,
    overlay_port: u16,
    /// Gemini 走的 Google Cloud 项目 ID
    gcp_project: String,
    /// Gemini 调用的区域：us / eu / global
    gcp_location: String,
    /// 窗口置顶，并在所有桌面空间里显示
    always_on_top: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            input: String::new(),
            output: String::new(),
            monitor: String::new(),
            monitor_volume: 1.0,
            monitor_muted: false,
            echo_gate: false,
            mode: "auto".into(),
            ptt_key: "F8".into(),
            say_key: String::new(),
            gate_ms: 500,
            max_s: 10,
            tts_provider: backend::default_tts().id.into(),
            stt_provider: backend::default_stt().id.into(),
            voices: HashMap::new(),
            added_voices: HashMap::new(),
            vocabulary: Vec::new(),
            proxy: String::new(),
            overlay_port: 7788,
            gcp_project: String::new(),
            gcp_location: backend::gemini::LOCATIONS[0].into(),
            always_on_top: false,
        }
    }
}

impl Settings {
    fn tts_provider(&self) -> &'static Provider {
        backend::find(&self.tts_provider).filter(|p| p.tts.is_some()).unwrap_or_else(backend::default_tts)
    }
    fn stt_provider(&self) -> &'static Provider {
        backend::find(&self.stt_provider).filter(|p| p.stt.is_some()).unwrap_or_else(backend::default_stt)
    }
    /// 当前朗读平台上选的模型和声音；还没选过就用这个平台的默认值。
    fn voice_config(&self) -> VoiceConfig {
        let p = self.tts_provider();
        self.voices.get(p.id).cloned().or_else(|| p.default_voice()).expect("朗读平台有默认声音")
    }
    /// 监听实际用的音量
    fn monitor_gain(&self) -> f32 {
        if self.monitor_muted { 0.0 } else { self.monitor_volume }
    }
    /// 改了这些要重新打开朗读部分；只改声音或监听音量不用。
    fn speak_part(&self) -> SpeakPart<'_> {
        let p = self.tts_provider();
        SpeakPart {
            devices: (&self.output, &self.monitor),
            provider: p.id,
            proxy: &self.proxy,
            gcp: matches!(p.auth, AuthKind::Google).then_some((&self.gcp_project, &self.gcp_location)),
        }
    }
    /// 改了这些要重新打开麦克风和转写。
    fn listen_part(&self) -> ListenPart<'_> {
        let p = self.stt_provider();
        ListenPart {
            input: &self.input,
            echo_gate: self.echo_gate,
            mode: &self.mode,
            timing: (self.gate_ms, self.max_s),
            vocabulary: &self.vocabulary,
            provider: p.id,
            proxy: &self.proxy,
            gcp: matches!(p.auth, AuthKind::Google).then_some((&self.gcp_project, &self.gcp_location)),
        }
    }
}

#[derive(PartialEq)]
struct SpeakPart<'a> {
    devices: (&'a str, &'a str),
    provider: &'a str,
    proxy: &'a str,
    /// 用 Gemini 朗读时的项目和区域；不用时它们变了不用重开
    gcp: Option<(&'a str, &'a str)>,
}

#[derive(PartialEq)]
struct ListenPart<'a> {
    input: &'a str,
    echo_gate: bool,
    mode: &'a str,
    timing: (u32, u32),
    vocabulary: &'a [String],
    provider: &'a str,
    proxy: &'a str,
    gcp: Option<(&'a str, &'a str)>,
}

#[derive(Default)]
struct Hotkeys {
    ptt: Option<Shortcut>,
    say: Option<Shortcut>,
}

struct AppState {
    version: String,
    path: PathBuf,
    settings: Mutex<Settings>,
    /// 朗读部分第一次朗读时打开，之后一直开着；麦克风在它上面单独开关。
    pipeline: Mutex<Option<Pipeline>>,
    /// 用户点了开始、还没点停止。设备断开导致收音停了也保持为真，设备回来后自动重开。
    want: AtomicBool,
    /// 麦克风或输出设备报告断开。下次用到时整条链路重新打开。
    device_lost: AtomicBool,
    /// 这次开麦克风时的系统默认麦克风。
    default_input: Mutex<String>,
    /// 想运行但打不开设备时的原因。
    waiting: Mutex<Option<String>>,
    /// 每次打开朗读部分加一。换设置重开时，上一次的事件可能晚到，界面和字幕页只认当前这次。
    run: AtomicU64,
    held: Arc<AtomicBool>,
    /// key 和 settings.json 放在同一个目录，但每个平台单独一个文件：快照会把设置发给界面，key 不能跟着发过去。
    key_dir: PathBuf,
    /// 每个平台的 key 和来源（"saved" / "env"）。保存的优先；没有就用平台的环境变量。
    keys: Mutex<HashMap<&'static str, (String, &'static str)>>,
    /// 导入的 OAuth 客户端（桌面应用类型），用浏览器登录 Google 时用
    /// Google 登录（含 refresh token）。和 key 一样单独存文件、不发给界面
    google_login: Mutex<Option<google::Login>>,
    /// 换来的 access token，登录不变时各次建后端共用；换了登录就换一个新的
    token_cache: Mutex<Arc<TokenCache>>,
    /// 正在等浏览器登录的任务。再点一次登录时取消它
    overlay: Mutex<Option<Overlay>>,
    overlay_error: Mutex<Option<String>>,
    hotkeys: Mutex<Hotkeys>,
    hotkey_error: Mutex<Option<String>>,
    say_hotkey_error: Mutex<Option<String>>,
}

#[derive(Serialize)]
struct Snapshot {
    version: String,
    settings: Settings,
    /// 当前朗读平台上选的模型和声音
    voice: VoiceConfig,
    providers: Vec<ProviderInfo>,
    /// 所有平台的认证状态
    auth: Vec<AuthInfo>,
    /// 麦克风开着
    running: bool,
    want: bool,
    waiting: Option<String>,
    overlay_url: Option<String>,
    overlay_error: Option<String>,
    hotkey_error: Option<String>,
    say_hotkey_error: Option<String>,
    inputs: Vec<DeviceInfo>,
    outputs: Vec<DeviceInfo>,
    /// 当前朗读平台的预置声音和模型
    voices: Vec<PresetVoice>,
    models: Vec<&'static str>,
}

#[derive(Serialize)]
struct AuthInfo {
    provider: &'static str,
    name: &'static str,
    /// "key" / "google"
    kind: &'static str,
    /// 认证齐了：有 key；或者登录了 Google 并填了项目
    ready: bool,
    /// key 平台：读哪个环境变量
    key_env: &'static str,
    /// key 平台："saved" / "env"；没有 key 是 None
    source: Option<&'static str>,
    /// Google 平台：是否已登录
    signed_in: bool,
}

fn snapshot_of(s: &AppState) -> Snapshot {
    let settings = s.settings.lock().unwrap().clone();
    let tts = settings.tts_provider().tts.as_ref().expect("朗读平台");
    let auth = backend::PROVIDERS.iter().map(|p| auth_info(s, &settings, p)).collect();
    Snapshot {
        version: s.version.clone(),
        voice: settings.voice_config(),
        providers: backend::PROVIDERS.iter().map(Provider::info).collect(),
        auth,
        voices: tts.voices.to_vec(),
        models: tts.models.to_vec(),
        settings,
        running: s.pipeline.lock().unwrap().as_ref().is_some_and(Pipeline::listening),
        want: s.want.load(Ordering::Acquire),
        waiting: s.waiting.lock().unwrap().clone(),
        overlay_url: s.overlay.lock().unwrap().as_ref().map(Overlay::url),
        overlay_error: s.overlay_error.lock().unwrap().clone(),
        hotkey_error: s.hotkey_error.lock().unwrap().clone(),
        say_hotkey_error: s.say_hotkey_error.lock().unwrap().clone(),
        inputs: audio::inputs().unwrap_or_default(),
        outputs: audio::outputs().unwrap_or_default(),
    }
}

fn auth_info(s: &AppState, settings: &Settings, p: &'static Provider) -> AuthInfo {
    let mut info = AuthInfo {
        provider: p.id,
        name: p.name,
        kind: "key",
        ready: false,
        key_env: "",
        source: None,
        signed_in: false,
    };
    match p.auth {
        AuthKind::Key { env } => {
            info.key_env = env;
            info.source = s.keys.lock().unwrap().get(p.id).map(|(_, src)| *src);
            info.ready = info.source.is_some();
        }
        AuthKind::Google => {
            info.kind = "google";
            info.signed_in = s.google_login.lock().unwrap().is_some();
            info.ready = info.signed_in && !settings.gcp_project.trim().is_empty();
        }
    }
    info
}

fn google_login_path(dir: &Path) -> PathBuf {
    dir.join("google-login.json")
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

fn key_path(dir: &Path, provider: &str) -> PathBuf {
    dir.join(format!("{provider}-api-key"))
}

fn env_key(p: &Provider) -> Option<(String, &'static str)> {
    let AuthKind::Key { env } = p.auth else { return None };
    std::env::var(env).ok().filter(|k| !k.trim().is_empty()).map(|k| (k, "env"))
}

fn remove_file(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

fn write_key(path: &std::path::Path, key: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, key)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// 启动时读一次某个平台的 key：先读配置目录里在设置中填过的，没有再看环境变量。
fn load_key(dir: &Path, p: &Provider) -> Option<(String, &'static str)> {
    if let Ok(k) = std::fs::read_to_string(key_path(dir, p.id)) {
        let k = k.trim();
        if !k.is_empty() {
            return Some((k.to_string(), "saved"));
        }
    }
    env_key(p)
}

fn creds(s: &AppState, p: &Provider) -> Result<Creds, String> {
    let settings = s.settings.lock().unwrap().clone();
    let http = HttpKit::new(&settings.proxy).map_err(|e| format!("{e:#}"))?;
    let auth = match p.auth {
        AuthKind::Key { .. } => {
            let key = s.keys.lock().unwrap().get(p.id).map(|(k, _)| k.clone());
            Auth::Key(key.ok_or_else(|| format!("请先填写 {} API key", p.name))?)
        }
        AuthKind::Google => {
            let login = s.google_login.lock().unwrap().clone().ok_or_else(|| format!("用 {} 朗读要先登录 Google 账号", p.name))?;
            if settings.gcp_project.trim().is_empty() {
                return Err("请先填写 Google Cloud 项目 ID".into());
            }
            let tokens = Tokens::new(login, http.http.clone(), s.token_cache.lock().unwrap().clone());
            Auth::Google { tokens: Arc::new(tokens), project: settings.gcp_project, location: settings.gcp_location }
        }
    };
    Ok(Creds { auth, http })
}

/// 按当前设置建朗读后端。
fn build_tts(s: &AppState) -> Result<Arc<dyn Tts>, String> {
    let p = s.settings.lock().unwrap().tts_provider();
    let spec = p.tts.as_ref().expect("朗读平台");
    (spec.build)(&creds(s, p)?).map_err(|e| format!("{e:#}"))
}

/// 按当前设置建转写后端。
fn build_stt(s: &AppState) -> Result<Arc<dyn Stt>, String> {
    let p = s.settings.lock().unwrap().stt_provider();
    let spec = p.stt.as_ref().expect("转写平台");
    (spec.build)(&creds(s, p)?).map_err(|e| format!("{e:#}"))
}

fn save_file(s: &AppState) -> Result<(), String> {
    let json = serde_json::to_string_pretty(&*s.settings.lock().unwrap()).map_err(|e| e.to_string())?;
    if let Some(dir) = s.path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::write(&s.path, json).map_err(|e| format!("保存设置失败：{e}"))
}

fn unregister_locked(app: &AppHandle, hotkeys: &mut Hotkeys) {
    let gs = app.global_shortcut();
    if let Some(old) = hotkeys.ptt.take() {
        let _ = gs.unregister(old);
    }
    if let Some(old) = hotkeys.say.take() {
        let _ = gs.unregister(old);
    }
    app.state::<AppState>().held.store(false, Ordering::Release);
}

fn unregister_hotkeys(app: &AppHandle) {
    let s = app.state::<AppState>();
    let mut hotkeys = s.hotkeys.lock().unwrap();
    unregister_locked(app, &mut hotkeys);
}

/// 按设置注册（或取消）全局快捷键：按键说话、快捷发送。
fn register_hotkeys(app: &AppHandle) {
    let s = app.state::<AppState>();
    let mut hotkeys = s.hotkeys.lock().unwrap();
    unregister_locked(app, &mut hotkeys);
    let gs = app.global_shortcut();
    let settings = s.settings.lock().unwrap().clone();

    let ptt_result = if settings.mode != "ptt" {
        Ok(None)
    } else {
        settings
            .ptt_key
            .trim()
            .parse::<Shortcut>()
            .map_err(|e| format!("快捷键无效：{e}"))
            .and_then(|sc| {
                let (held, handle) = (s.held.clone(), app.clone());
                gs.on_shortcut(sc, move |_, _, ev| {
                    let down = ev.state == ShortcutState::Pressed;
                    held.store(down, Ordering::Release);
                    let _ = handle.emit("ptt", down);
                })
                .map(|_| Some(sc))
                .map_err(|e| format!("快捷键注册失败：{e}"))
            })
    };
    let ptt_sc = match ptt_result {
        Ok(sc) => {
            hotkeys.ptt = sc;
            *s.hotkey_error.lock().unwrap() = None;
            sc
        }
        Err(e) => {
            *s.hotkey_error.lock().unwrap() = Some(e);
            None
        }
    };

    let say_key = settings.say_key.trim();
    let say_result = if say_key.is_empty() {
        Ok(None)
    } else {
        say_key
            .parse::<Shortcut>()
            .map_err(|e| format!("快捷发送按键无效：{e}"))
            .and_then(|sc| {
                if ptt_sc.is_some_and(|p| p == sc) {
                    return Err("快捷发送按键与按键说话冲突".into());
                }
                let handle = app.clone();
                gs.on_shortcut(sc, move |_, _, ev| {
                    if ev.state == ShortcutState::Pressed {
                        let _ = handle.emit("say-shortcut", ());
                    }
                })
                .map(|_| Some(sc))
                .map_err(|e| format!("快捷发送按键注册失败：{e}"))
            })
    };
    match say_result {
        Ok(sc) => {
            hotkeys.say = sc;
            *s.say_hotkey_error.lock().unwrap() = None;
        }
        Err(e) => *s.say_hotkey_error.lock().unwrap() = Some(e),
    }
}

/// 录制快捷键时暂停全局拦截，避免按下已绑定的按键被自己截获。
#[tauri::command]
fn set_hotkeys_paused(app: AppHandle, paused: bool) {
    if paused {
        unregister_hotkeys(&app);
    } else {
        register_hotkeys(&app);
    }
}

/// 打开朗读部分（输出设备和朗读队列）。原来的要先关掉。
fn open_speaker(app: &AppHandle) -> Result<(), String> {
    let s = app.state::<AppState>();
    let tts = build_tts(&s)?;
    let cfg = {
        let st = s.settings.lock().unwrap();
        SpeakConfig {
            output: Sink::Device(st.output.clone()),
            monitor: (!st.monitor.is_empty()).then(|| Sink::Device(st.monitor.clone())),
            voice: st.voice_config(),
            monitor_volume: st.monitor_gain(),
        }
    };
    let (tx, mut rx) = mpsc::unbounded_channel::<Event>();
    let pipeline = Pipeline::start(tts, cfg, tx).map_err(|e| format!("{e:#}"))?;
    let run = s.run.fetch_add(1, Ordering::AcqRel) + 1;
    s.device_lost.store(false, Ordering::Release);
    *s.pipeline.lock().unwrap() = Some(pipeline);

    // 事件：字幕页跟着播放进度显示、隐藏；全部带上 run 转发给界面
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        // 句子编号每次打开都从 1 起；字幕页用的编号加上 run，前后两次不会撞
        let key = |id: u64| run << 32 | id;
        while let Some(ev) = rx.recv().await {
            let st = handle.state::<AppState>();
            let current = st.run.load(Ordering::Acquire) == run;
            if current && matches!(ev, Event::DeviceLost { .. }) {
                st.device_lost.store(true, Ordering::Release);
            }
            let overlay = if current { st.overlay.lock().unwrap().clone() } else { None };
            if let Some(o) = overlay {
                match &ev {
                    Event::Playing { id, text } => o.show(key(*id), text),
                    // 下一句已经显示时，hide 不起作用
                    Event::Done { id, .. } => {
                        let id = key(*id);
                        tauri::async_runtime::spawn(async move {
                            tokio::time::sleep(LINGER).await;
                            o.hide(id);
                        });
                    }
                    Event::Stopped { id } => o.hide(key(*id)),
                    Event::Cleared => o.clear(),
                    _ => {}
                }
            }
            if let Ok(mut v) = serde_json::to_value(&ev) {
                v["run"] = run.into();
                let _ = handle.emit("pipeline", v);
            }
        }
    });
    Ok(())
}

/// 朗读部分没开、或设备断开过：重新打开。
fn ensure_speaker(app: &AppHandle) -> Result<(), String> {
    let s = app.state::<AppState>();
    if s.pipeline.lock().unwrap().is_some() && !s.device_lost.load(Ordering::Acquire) {
        return Ok(());
    }
    stop_pipeline(&s);
    open_speaker(app)
}

/// 打开麦克风和转写；已经开着就按当前设置重开。
fn start_listening(app: &AppHandle) -> Result<(), String> {
    ensure_speaker(app)?;
    let s = app.state::<AppState>();
    let stt = build_stt(&s)?;
    let cfg = {
        let st = s.settings.lock().unwrap();
        ListenConfig {
            // 开发测试用（只在调试版里有）：按实时节奏读这个 WAV 当麦克风，不打开真的麦克风
            input: match std::env::var_os("SAYTTS_TEST_WAV").filter(|_| cfg!(debug_assertions)) {
                Some(path) => Input::Wav(path.into()),
                None => Input::Mic(st.input.clone()),
            },
            mode: if st.mode == "ptt" { Mode::PushToTalk } else { Mode::Auto },
            gate_ms: st.gate_ms.clamp(200, 2000),
            max_ms: st.max_s.clamp(3, 60) * 1000,
            vocabulary: st.vocabulary.clone(),
            echo_gate: st.echo_gate,
        }
    };
    let default_input = audio::default_id(true);
    let mut guard = s.pipeline.lock().unwrap();
    let p = guard.as_mut().ok_or("朗读部分没有打开")?;
    p.listen(stt, cfg, s.held.clone()).map_err(|e| format!("{e:#}"))?;
    *s.default_input.lock().unwrap() = default_input;
    *s.waiting.lock().unwrap() = None;
    Ok(())
}

fn stop_listening(s: &AppState) {
    if let Some(p) = s.pipeline.lock().unwrap().as_mut() {
        p.unlisten(); // 停采集、关转写连接；排队的句子照常读完
    }
}

fn listening(s: &AppState) -> bool {
    s.pipeline.lock().unwrap().as_ref().is_some_and(Pipeline::listening)
}

/// 关掉整条链路，正在读的句子也停掉。
fn stop_pipeline(s: &AppState) {
    let p = s.pipeline.lock().unwrap().take();
    drop(p);
    if let Some(o) = s.overlay.lock().unwrap().as_ref() {
        o.clear();
    }
}

/// 朗读部分的设置变了：重新打开，原来开着麦克风就接着开。
fn reopen(app: &AppHandle) -> Result<(), String> {
    let s = app.state::<AppState>();
    let was_listening = listening(&s);
    stop_pipeline(&s);
    open_speaker(app)?;
    if was_listening { start_listening(app) } else { Ok(()) }
}

/// 设备断开、或麦克风用“系统默认”时默认麦克风换了：重新打开麦克风（设备断开过时整条链路重开）。打不开就记下原因，下次检查再试。
/// 输出用“系统默认”时不用管：cpal 打开的默认输出会自己跟着系统切换。
fn device_check(app: &AppHandle) {
    let s = app.state::<AppState>();
    if !s.want.load(Ordering::Acquire) {
        return;
    }
    let need = !listening(&s) || s.device_lost.load(Ordering::Acquire) || {
        let follow_default = s.settings.lock().unwrap().input.is_empty();
        follow_default && audio::default_id(true) != *s.default_input.lock().unwrap()
    };
    if !need {
        return;
    }
    let before = s.waiting.lock().unwrap().clone();
    let now = match start_listening(app) {
        Ok(()) => {
            // 重开期间用户点了停止
            if !s.want.load(Ordering::Acquire) {
                stop_listening(&s);
            }
            None
        }
        Err(e) => Some(e),
    };
    *s.waiting.lock().unwrap() = now.clone();
    // 只在等待状态变了时通知界面：每 2 秒刷新一次会打断正在设置里选设备的用户
    if before != now {
        let _ = app.emit("state", ());
    }
}

/// 置顶时也跟着切换桌面空间，始终留在屏幕上。
fn pin_window(w: &tauri::WebviewWindow, on: bool) {
    let _ = w.set_always_on_top(on);
    let _ = w.set_visible_on_all_workspaces(on);
}

/// 红绿灯只留关闭：小窗口里少占一点顶栏。
#[cfg(target_os = "macos")]
fn only_close_button(w: &tauri::WebviewWindow) {
    use objc2_app_kit::{NSWindow, NSWindowButton};
    let Ok(ptr) = w.ns_window() else { return };
    // SAFETY: Tauri 给的是这个窗口的 NSWindow 指针，窗口在这里还活着；setup 在主线程上调用
    let ns = unsafe { &*(ptr as *const NSWindow) };
    for b in [NSWindowButton::MiniaturizeButton, NSWindowButton::ZoomButton] {
        if let Some(button) = ns.standardWindowButton(b) {
            button.setHidden(true);
        }
    }
}

/// 列设备要问 CoreAudio，可能要几百毫秒，不放在主线程上。
#[tauri::command]
async fn snapshot(app: AppHandle) -> Snapshot {
    snapshot_of(&app.state::<AppState>())
}

#[tauri::command]
async fn save_settings(app: AppHandle, settings: Settings) -> Result<Snapshot, String> {
    let s = app.state::<AppState>();
    let old = s.settings.lock().unwrap().clone();
    *s.settings.lock().unwrap() = settings.clone();
    save_file(&s)?;
    if old.mode != settings.mode || old.ptt_key != settings.ptt_key || old.say_key != settings.say_key {
        register_hotkeys(&app);
    }
    if old.overlay_port != settings.overlay_port {
        start_overlay(&app).await;
    }
    if old.always_on_top != settings.always_on_top
        && let Some(w) = app.get_webview_window("main")
    {
        pin_window(&w, settings.always_on_top);
    }
    let open = s.pipeline.lock().unwrap().is_some();
    if open && old.speak_part() != settings.speak_part() {
        reopen(&app)?;
    } else if listening(&s) && old.listen_part() != settings.listen_part() {
        start_listening(&app)?;
    }
    if let Some(p) = s.pipeline.lock().unwrap().as_ref() {
        if old.voice_config() != settings.voice_config() {
            p.set_voice(settings.voice_config());
        }
        if old.monitor_gain() != settings.monitor_gain() {
            p.set_monitor_volume(settings.monitor_gain());
        }
    }
    Ok(snapshot_of(&s))
}

fn provider(id: &str) -> Result<&'static Provider, String> {
    backend::find(id).ok_or_else(|| format!("没有平台 {id}"))
}

#[tauri::command]
fn set_api_key(state: State<'_, AppState>, provider: String, key: String) -> Result<(), String> {
    let p = self::provider(&provider)?;
    if !matches!(p.auth, AuthKind::Key { .. }) {
        return Err(format!("{} 不用 API key", p.name));
    }
    let key = key.trim();
    if key.is_empty() {
        return Err("key 为空".into());
    }
    write_key(&key_path(&state.key_dir, p.id), key).map_err(|e| format!("保存 key 失败：{e}"))?;
    state.keys.lock().unwrap().insert(p.id, (key.to_string(), "saved"));
    Ok(())
}

#[tauri::command]
fn clear_api_key(state: State<'_, AppState>, provider: String) -> Result<(), String> {
    let p = self::provider(&provider)?;
    remove_file(&key_path(&state.key_dir, p.id)).map_err(|e| format!("清除 key 失败：{e}"))?;
    let mut keys = state.keys.lock().unwrap();
    match env_key(p) {
        Some(k) => keys.insert(p.id, k),
        None => keys.remove(p.id),
    };
    Ok(())
}

/// 登录状态变了：用到 Google 的部分要用新的登录重建。
fn restart_if_running(app: &AppHandle) -> Result<(), String> {
    let s = app.state::<AppState>();
    let (tts_google, stt_google) = {
        let st = s.settings.lock().unwrap();
        let google = |p: &Provider| matches!(p.auth, AuthKind::Google);
        (google(st.tts_provider()), google(st.stt_provider()))
    };
    if tts_google && s.pipeline.lock().unwrap().is_some() {
        reopen(app)
    } else if stt_google && listening(&s) {
        start_listening(app)
    } else {
        Ok(())
    }
}

/// 存下 Google 登录，换掉缓存的 token。
fn save_google_login(app: &AppHandle, login: google::Login) -> Result<(), String> {
    let s = app.state::<AppState>();
    let json = serde_json::to_string_pretty(&login).map_err(|e| e.to_string())?;
    write_key(&google_login_path(&s.key_dir), &json).map_err(|e| format!("保存登录失败：{e}"))?;
    *s.google_login.lock().unwrap() = Some(login);
    *s.token_cache.lock().unwrap() = Default::default();
    restart_if_running(app)
}

/// 借用 gcloud 的登录（gcloud auth application-default login）。没填项目时顺便用 gcloud 记下的配额项目。
#[tauri::command]
async fn google_login_gcloud(app: AppHandle) -> Result<Snapshot, String> {
    let s = app.state::<AppState>();
    let (login, project) = google::read_gcloud_adc().map_err(|e| format!("{e:#}"))?;
    let http = HttpKit::new(&s.settings.lock().unwrap().proxy).map_err(|e| format!("{e:#}"))?.http;
    google::verify(&http, &login).await.map_err(|e| format!("{e:#}"))?;
    if let Some(p) = project {
        let mut st = s.settings.lock().unwrap();
        if st.gcp_project.trim().is_empty() {
            st.gcp_project = p;
        }
    }
    save_file(&s)?;
    save_google_login(&app, login)?;
    Ok(snapshot_of(&s))
}

/// 退出 Google 登录。不撤销 refresh token：它是从 gcloud 借来的，撤销会让 gcloud 也失效。
#[tauri::command]
async fn google_logout(app: AppHandle) -> Result<(), String> {
    let s = app.state::<AppState>();
    remove_file(&google_login_path(&s.key_dir)).map_err(|e| format!("退出失败：{e}"))?;
    *s.google_login.lock().unwrap() = None;
    *s.token_cache.lock().unwrap() = Default::default();
    restart_if_running(&app)
}

#[tauri::command]
async fn start(app: AppHandle) -> Result<(), String> {
    let s = app.state::<AppState>();
    if !listening(&s) {
        start_listening(&app)?;
    }
    s.want.store(true, Ordering::Release);
    Ok(())
}

/// 关麦克风。已经排队的句子照常读完。
#[tauri::command]
fn stop(state: State<'_, AppState>) {
    state.want.store(false, Ordering::Release);
    *state.waiting.lock().unwrap() = None;
    stop_listening(&state);
}

/// 打字输入，或重试读失败的句子。不需要开麦克风：朗读部分没开就先打开。
/// 打开朗读部分会起 tokio 任务，所以是 async 命令，不在主线程上跑。
#[tauri::command]
async fn say(app: AppHandle, text: String) -> Result<(), String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(());
    }
    ensure_speaker(&app)?;
    match app.state::<AppState>().pipeline.lock().unwrap().as_ref() {
        Some(p) => {
            p.say(text.to_string());
            Ok(())
        }
        None => Err("朗读没有打开".into()),
    }
}

/// 停掉一句（界面上句子的停止按钮）。`run` 不是当前这次时忽略：句子编号每次从 1 起。
#[tauri::command]
fn skip_speech(state: State<'_, AppState>, run: u64, id: u64) {
    if state.run.load(Ordering::Acquire) != run {
        return;
    }
    if let Some(p) = state.pipeline.lock().unwrap().as_ref() {
        p.skip_speech(id);
    }
}

/// 当前朗读平台上，账号里自己的声音。
#[tauri::command]
async fn account_voices(app: AppHandle) -> Result<Vec<Voice>, String> {
    let tts = build_tts(&app.state::<AppState>())?;
    tts.account_voices().await.map_err(|e| format!("{e:#}"))
}

/// 按链接或 ID 查当前朗读平台的一个声音。界面把结果记进设置。
#[tauri::command]
async fn find_voice(app: AppHandle, input: String) -> Result<Voice, String> {
    let tts = build_tts(&app.state::<AppState>())?;
    tts.find_voice(input).await.map_err(|e| format!("{e:#}"))
}

/// 试听：用选中的声音读一句，放到监听设备；没选监听设备时放到系统默认输出。
#[tauri::command]
async fn preview(app: AppHandle, voice: VoiceConfig) -> Result<(), String> {
    let s = app.state::<AppState>();
    let tts = build_tts(&s)?;
    let (device, volume) = {
        let st = s.settings.lock().unwrap();
        (st.monitor.clone(), if st.monitor.is_empty() { 1.0 } else { st.monitor_volume })
    };
    queue::preview(&tts, &voice, &device, volume, PREVIEW_TEXT).await.map_err(|e| format!("{e:#}"))
}

async fn start_overlay(app: &AppHandle) {
    let s = app.state::<AppState>();
    let port = s.settings.lock().unwrap().overlay_port;
    if s.overlay.lock().unwrap().as_ref().is_some_and(|o| o.port == port) {
        return;
    }
    // 先占新端口，成功了再关旧的：新端口被占用时旧地址还能用
    match Overlay::start(port).await {
        Ok(o) => {
            if let Some(old) = s.overlay.lock().unwrap().replace(o) {
                old.shutdown();
            }
            *s.overlay_error.lock().unwrap() = None;
        }
        Err(e) => *s.overlay_error.lock().unwrap() = Some(format!("{e:#}")),
    }
}

/// 读设置前改原始 JSON：旧版本只有 Fish Audio 一个平台，顶层的 model / voice 就是 Fish 的选择，
/// 搬到 voices["fish"]。更早的版本存的是 Gemini 的模型和声音名，换成 Fish 的默认值。
fn migrate_legacy(v: &mut serde_json::Value) {
    let Some(obj) = v.as_object_mut() else { return };
    let (model, voice) = (obj.remove("model"), obj.remove("voice"));
    if obj.contains_key("voices") || (model.is_none() && voice.is_none()) {
        return;
    }
    let fish = backend::fish::PROVIDER;
    let (spec, d) = (fish.tts.as_ref().expect("Fish 能朗读"), fish.default_voice().expect("Fish 有默认声音"));
    let model = model.and_then(|m| m.as_str().map(str::to_string)).filter(|m| spec.models.contains(&m.as_str()));
    // Fish 的声音 id 是 32 位十六进制；不是的话是 Gemini 的声音名
    let voice = voice
        .and_then(|v| v.as_str().map(str::to_string))
        .filter(|v| v.len() == 32 && v.chars().all(|c| c.is_ascii_hexdigit()));
    let cfg = VoiceConfig { model: model.unwrap_or(d.model), voice: voice.unwrap_or(d.voice) };
    let mut voices = serde_json::Map::new();
    voices.insert(fish.id.into(), serde_json::to_value(cfg).expect("VoiceConfig 能序列化"));
    obj.insert("voices".into(), voices.into());
}

/// 读出来的设置里，平台已经不存在、或模型不在平台列表里的，换成默认值。
fn migrate(mut s: Settings) -> Settings {
    s.tts_provider = s.tts_provider().id.into();
    s.stt_provider = s.stt_provider().id.into();
    s.voices.retain(|id, _| backend::find(id).is_some_and(|p| p.tts.is_some()));
    if !backend::gemini::LOCATIONS.contains(&s.gcp_location.as_str()) {
        s.gcp_location = backend::gemini::LOCATIONS[0].into();
    }
    for (id, v) in s.voices.iter_mut() {
        let p = backend::find(id).expect("上面已过滤");
        if !p.tts.as_ref().is_some_and(|t| t.models.contains(&v.model.as_str())) {
            v.model = p.default_voice().expect("朗读平台有默认声音").model;
        }
    }
    s
}

/// 第一次运行：直播输出默认选虚拟声卡（BlackHole / VB-CABLE），找不到就用系统默认输出。
fn first_run_settings() -> Settings {
    let mut s = Settings::default();
    if let Ok(outs) = audio::outputs()
        && let Some(d) = outs.iter().find(|d| d.name.contains("BlackHole") || d.name.contains("CABLE Input"))
    {
        s.output = d.id.clone();
    }
    s
}

/// 开发测试用（只在调试版里有）：SAYTTS_TEST_JS 指向一个脚本。设了它，窗口不显示，
/// 设置存在脚本旁边、不碰用户的设置文件，页面加载完执行这个脚本，
/// 脚本用 "test-report" 事件发出的内容打印到标准输出。
fn test_script() -> Option<(PathBuf, String)> {
    if !cfg!(debug_assertions) {
        return None;
    }
    let path = PathBuf::from(std::env::var_os("SAYTTS_TEST_JS")?);
    let js = std::fs::read_to_string(&path).ok()?;
    Some((path, js))
}

fn main() {
    let test = test_script();
    let test_js = test.as_ref().map(|(_, js)| js.clone());
    tauri::Builder::default()
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .on_page_load(move |webview, payload| {
            if let (Some(js), PageLoadEvent::Finished) = (&test_js, payload.event()) {
                let _ = webview.eval(js);
            }
        })
        .setup(move |app| {
            let path = match &test {
                Some((script, _)) => script.with_file_name("settings.json"),
                None => app.path().app_config_dir()?.join("settings.json"),
            };
            let settings = std::fs::read_to_string(&path)
                .ok()
                .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                .and_then(|mut v| {
                    migrate_legacy(&mut v);
                    serde_json::from_value::<Settings>(v).ok()
                })
                .unwrap_or_else(first_run_settings);
            let settings = migrate(settings);
            let key_dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
            let keys = backend::PROVIDERS
                .iter()
                .filter_map(|p| match p.auth {
                    AuthKind::Key { .. } => Some((p.id, load_key(&key_dir, p)?)),
                    AuthKind::Google => None,
                })
                .collect();
            let google_login = read_json(&google_login_path(&key_dir));
            app.manage(AppState {
                version: app.package_info().version.to_string(),
                path,
                settings: Mutex::new(settings),
                pipeline: Mutex::new(None),
                want: AtomicBool::new(false),
                device_lost: AtomicBool::new(false),
                default_input: Mutex::new(String::new()),
                waiting: Mutex::new(None),
                run: AtomicU64::new(0),
                held: Arc::new(AtomicBool::new(false)),
                key_dir,
                keys: Mutex::new(keys),
                google_login: Mutex::new(google_login),
                token_cache: Default::default(),
                overlay: Mutex::new(None),
                overlay_error: Mutex::new(None),
                hotkeys: Mutex::new(Hotkeys::default()),
                hotkey_error: Mutex::new(None),
                say_hotkey_error: Mutex::new(None),
            });
            register_hotkeys(app.handle());
            let handle = app.handle().clone();
            tauri::async_runtime::block_on(start_overlay(&handle));
            let h = handle.clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    tokio::time::sleep(DEVICE_CHECK).await;
                    device_check(&h);
                }
            });
            if test.is_some() {
                // 不在程序坞里出现
                #[cfg(target_os = "macos")]
                app.set_activation_policy(tauri::ActivationPolicy::Accessory);
                app.listen_any("test-report", |e| println!("[test] {}", e.payload()));
            } else if let Some(w) = app.get_webview_window("main") {
                pin_window(&w, handle.state::<AppState>().settings.lock().unwrap().always_on_top);
                #[cfg(target_os = "macos")]
                only_close_button(&w);
                w.show()?;
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            snapshot,
            save_settings,
            set_hotkeys_paused,
            set_api_key,
            clear_api_key,
            google_login_gcloud,
            google_logout,
            start,
            stop,
            say,
            skip_speech,
            preview,
            account_voices,
            find_voice
        ])
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::Destroyed = event {
                stop_pipeline(&window.state::<AppState>());
            }
        })
        .run(tauri::generate_context!())
        .expect("启动失败");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(json: serde_json::Value) -> Settings {
        let mut v = json;
        migrate_legacy(&mut v);
        migrate(serde_json::from_value(v).unwrap())
    }

    #[test]
    fn old_fish_settings_keep_model_and_voice() {
        let s = load(serde_json::json!({ "mode": "auto", "model": "s2.1-pro", "voice": "bf6c479f5a384b8d857310030035824b" }));
        assert_eq!(s.tts_provider, "fish");
        assert_eq!(s.stt_provider, "fish");
        assert_eq!(s.voice_config(), VoiceConfig { model: "s2.1-pro".into(), voice: "bf6c479f5a384b8d857310030035824b".into() });
    }

    #[test]
    fn gemini_settings_fall_back_to_fish_defaults() {
        let s = load(serde_json::json!({ "model": "gemini-2.5-flash-tts", "voice": "Kore" }));
        assert_eq!(s.voice_config(), backend::fish::PROVIDER.default_voice().unwrap());
    }

    #[test]
    fn new_settings_round_trip() {
        let mut s = Settings::default();
        s.say_key = "Cmd+Shift+Enter".into();
        s.voices.insert("fish".into(), VoiceConfig { model: "drama-3".into(), voice: "x".repeat(32) });
        let s2 = load(serde_json::to_value(&s).unwrap());
        assert_eq!(s2, s);
    }

    #[test]
    fn unknown_provider_and_model_fall_back() {
        let s = load(serde_json::json!({
            "tts_provider": "gone", "stt_provider": "gone",
            "voices": { "gone": { "model": "m", "voice": "v" }, "fish": { "model": "nope", "voice": "v" } }
        }));
        assert_eq!(s.tts_provider, "fish");
        assert_eq!(s.stt_provider, "fish");
        assert!(!s.voices.contains_key("gone"));
        assert_eq!(s.voice_config().model, "s2.1-pro-free");
        assert_eq!(s.voice_config().voice, "v");
    }
}
