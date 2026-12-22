# SayTTS

把麦克风里说的话转成文字，再用选好的声音念出来，送进直播或语音软件，同时提供 OBS 字幕页。

转写使用 [Fish Audio](https://fish.audio)，朗读可选 Fish Audio 或 Gemini TTS。

## 安装

在 [Releases](../../releases) 下载对应系统的安装包：

| 系统 | 文件 |
| --- | --- |
| macOS（Apple 芯片） | `*_macos_arm64.dmg` |
| macOS（Intel） | `*_macos_x64.dmg` |
| Windows | `*_windows_x64-setup.exe` 或免安装的 `*_portable.exe` |
| Linux | `*.AppImage`、`*.deb` 或 `*.rpm` |

## 准备 Fish Audio

转写一定会用到 Fish Audio，所以先准备好它的 API key：

1. 注册 [Fish Audio](https://fish.audio) 账号，在 API 页面充值。
2. 在 [API Keys](https://fish.audio/app/api-keys/) 页面创建一个 key。
3. 第一次打开 SayTTS 时填入这个 key。

用 Fish Audio 朗读时，除了内置的几个声音，你在 Fish Audio 上创建的声音也会出现在声音列表里。

想用别人公开的声音（比如你收藏的），在 Fish Audio 上打开它的页面，把链接复制到设置里的“添加音色”。

## 使用

1. 在设置里选择麦克风，以及朗读声音要送去的“直播输出”设备。
2. 选一个声音，可以先点试听。
3. 点开始，然后说话。说完的句子会被转成文字并朗读出来。
4. 不方便说话时，可以在底部输入框打字，按回车朗读。

### 接入直播或语音软件

直播和语音软件只能从“麦克风”收声，所以需要一个虚拟声卡把朗读的声音转过去：

- macOS：安装 [BlackHole](https://github.com/ExistentialAudio/BlackHole)
- Windows：安装 [VB-CABLE](https://vb-audio.com/Cable/)

在 SayTTS 里把“直播输出”设为这个虚拟声卡，再在直播或语音软件里把它选作麦克风。

### OBS 字幕

在 SayTTS 设置的“字幕页”里复制地址，在 OBS 里添加一个“浏览器”来源，把地址粘贴进去。

## 用 Gemini 朗读

Gemini 通过 Google Cloud 调用，费用记在你自己的项目上。

1. 在 [Google Cloud 控制台](https://console.cloud.google.com) 选一个已绑定结算账号的项目，启用 Agent Platform API（`aiplatform.googleapis.com`）。
2. 安装 [gcloud](https://cloud.google.com/sdk/docs/install)，在终端运行下面的命令，并在浏览器里完成授权：

   ```bash
   gcloud auth application-default login
   ```

3. 在 SayTTS 设置里把“朗读平台”换成 Gemini，点“用 gcloud 登录”，填写项目 ID，区域选离你近的美国或欧洲。

如果经常遇到 429 错误，可以在控制台的“IAM 和管理 → 配额和系统限制”里搜索 `tts`，申请提高配额。
