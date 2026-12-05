# SayTTS

把你对着麦克风说的话转成文字，再用选好的声音念出来，送到直播或语音软件里。同时提供一个可以加进 OBS 的字幕页。

转写由 [Fish Audio](https://fish.audio) 提供，需要你自己的 API key。朗读可以用 Fish Audio，也可以改用 Google 的 Gemini TTS。

## 下载安装

在 [Releases](../../releases) 下载对应系统的文件：

| 系统 | 文件 |
| --- | --- |
| macOS（Apple 芯片） | `*_macos_arm64.dmg` |
| macOS（Intel） | `*_macos_x64.dmg` |
| Windows | `*_windows_x64-setup.exe`，或免安装的 `*_portable.exe` |
| Linux | `*.AppImage`、`*.deb` 或 `*.rpm` |

安装包没有签名，第一次打开可能被系统拦下：

- macOS 提示“已损坏”或“无法验证开发者”：在终端执行 `xattr -dr com.apple.quarantine /Applications/SayTTS.app`
- Windows 弹出 SmartScreen：点“更多信息”→“仍要运行”

## 使用

1. 第一次打开时填入 Fish Audio 的 API key。
2. 在设置里选择麦克风和直播输出设备。
3. 选一个声音，点开始，然后说话。

想让直播软件或语音软件收到朗读的声音，需要一个虚拟声卡：macOS 可用 [BlackHole](https://github.com/ExistentialAudio/BlackHole)，Windows 可用 [VB-CABLE](https://vb-audio.com/Cable/)。把“直播输出”设为虚拟声卡，再在直播或语音软件里把它选作麦克风。

不说话时也可以在底部输入框打字，回车朗读。

### OBS 字幕

在设置的“字幕页”里复制地址，在 OBS 里添加“浏览器”来源并粘贴这个地址。

### 用 Gemini 朗读

Gemini TTS 通过 Google Cloud 的 Agent Platform 调用，费用和配额记在你自己的 Google Cloud 项目上。它不用 AI Studio 的 API key，因为 AI Studio 上 Gemini TTS 每天只能调用 100 次，不够直播用。

准备工作，在 [Google Cloud 控制台](https://console.cloud.google.com) 里完成：

1. 选一个项目（或新建一个），给它绑定结算账号。
2. 在“API 和服务”里启用 Agent Platform API（`aiplatform.googleapis.com`）。
3. 确认你的账号在这个项目里有 Agent Platform 用户（`roles/aiplatform.user`）或更高的权限。项目所有者默认就有。

SayTTS 借用 [gcloud](https://cloud.google.com/sdk/docs/install) 的登录，所以还要在电脑上装好 gcloud，然后在终端运行：

```bash
gcloud auth application-default login
```

在浏览器里登录并同意授权后，回到 SayTTS 的设置，把“朗读平台”换成 Gemini，在“Google Cloud”一栏点“用 gcloud 登录”，再填写项目 ID。gcloud 记着默认项目的话，项目 ID 会自动填上。

区域默认是美国。按 Google 的文档，流式合成用美国或欧洲区域比“全球”出声更快，选离你近的那个。

调用次数由项目的配额决定，没有 AI Studio 那样每天 100 次的限制。可以在控制台的“IAM 和管理 → 配额和系统限制”里搜索 `tts` 查看，遇到频繁的 429 错误可以在那里申请提高。
