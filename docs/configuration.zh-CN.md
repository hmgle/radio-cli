# 配置参考

[English](configuration.md) | **简体中文**

配置文件是可选的；省略的配置项使用下列默认值。
[`config.example.toml`](../config.example.toml) 提供了带注释的起点。
命令行选项优先于配置文件。

## 路径与优先级

| 项目 | Linux 默认值 | macOS 默认值 |
| --- | --- | --- |
| 配置文件 | `${XDG_CONFIG_HOME:-~/.config}/radio-cli/config.toml` | `~/Library/Application Support/radio-cli/config.toml` |
| 数据目录 | `${XDG_DATA_HOME:-~/.local/share}/radio-cli/` | `~/Library/Application Support/radio-cli/` |
| 目录数据库 | `<数据目录>/radio.db` | `<数据目录>/radio.db` |
| 录音 | `<数据目录>/recordings/` | `<数据目录>/recordings/` |
| 播客下载 | `<数据目录>/podcasts/` | `<数据目录>/podcasts/` |
| 命令历史 | `<数据目录>/command-history.json` | `<数据目录>/command-history.json` |
| artwork 缓存 | `<数据目录>/artwork/` | `<数据目录>/artwork/` |
| 运行时锁 | `<数据目录>/run/`（`media.lock`、`speech-inference.lock`、单录音/单集锁） | `<数据目录>/run/`（`media.lock`、`speech-inference.lock`、单录音/单集锁） |

解析规则：

- `--config FILE` 指定配置文件。显式指定的文件不存在会报错；默认配置文件不存在时使用默认值。
- `--data-dir DIR` 同时替换默认数据目录及其下的数据库位置。
- `--api-url URL` 覆盖 `api_url` 配置。
- 相对路径（包括 `recording_dir` 和 `podcasts.directory`）在启动时按工作目录解析；实际录音目录以绝对路径保存。
- 配置在命令启动时读取，程序不会改写配置文件。修改后需重新启动 radio-cli。

## 播放配置

| 配置项 | 默认值 | 合法值与行为 |
| --- | --- | --- |
| `mpv` | `"mpv"` | 播放、枚举设备和检查滤镜使用的程序名或路径。 |
| `volume` | `80` | 0 到 100 的整数。运行时音量保存在 SQLite 中，后续会话继续使用。 |
| `normalize_loudness` | `false` | 仅对播放启用响度均衡，录音仍为流拷贝。 |
| `asiafm_metadata_patch` | `false` | 可选的 AsiaFM 亚洲粤语台曲目标题整理，见 [AsiaFM 曲目信息](#asiafm-曲目信息)。 |
| `audio_device` | 自动选择 | 可选的 mpv 输出设备名；省略或设为 `""` 时自动选择。 |
| `resume` | `false` | `false`、`true` 或 `"selection"`，见[恢复模式](#恢复模式)。 |
| `playback_timeout_secs` | `12` | 1 到 300 的整数，播放起播期限。 |

修改配置中的 `volume` 只影响尚无运行时音量记录的会话。
已保存的运行音量越界时回退到配置值。

### 恢复模式

| 值 | TUI 启动时的行为 |
| --- | --- |
| `false` | 打开全部电台来源，不播放。 |
| `true` | 恢复上次来源和上次成功播放的电台，并开始播放。 |
| `"selection"` | 恢复上次来源并选中上次电台（包括所在分页），但不启动音频。 |

上次电台不可用时会跳过或按场景回退到首行。录音来源没有可恢复的电台选择。
音量独立记忆，并始终恢复。

如果上次成功播放的是播客单集，`true` 会续听该单集，`"selection"` 会恢复对应节目、
分页和选择而不播放。续听要求媒体支持定位，见[播客指南](podcasts.zh-CN.md)。

### 响度均衡

`normalize_loudness = true` 会让 mpv 使用短窗口 `f=150:g=5` 的 `dynaudnorm`。
它只影响播放，会增加少量缓冲，不会修改录音。每个进程对配置的 mpv 程序只检查一次
滤镜支持；缺少滤镜时请关闭该选项或安装提供该滤镜的 mpv。

### AsiaFM 曲目信息

在配置文件顶层设置 `asiafm_metadata_patch = true`，可整理 AsiaFM 亚洲粤语台
（UUID `fb1a81c7-cdf2-4ed8-912c-796918d0fa08`）的受损曲目标题。
直接播放或自定义电台使用 `http://yyt.asiafm.net:8000/asiafm` 时也适用，
同一主机、端口和路径的 HTTPS 地址同样支持。修改配置后需重启 radio-cli。

补丁会移除标题末尾已知的 `(AsiaFM亚洲粤语台)` 尾注（包括受损形式），
合并多余空白，并将 `�?` 简化为表示缺失的 `�`。
例如，`张国荣  (AsiaFM亚洲粤语�?)` 显示为 `张国荣`，
`陈小�?- ? (AsiaFM亚洲粤语�?)` 显示为 `陈小� - ?`。
无论是否启用该选项，程序都会尝试解码完整的 GBK 文本；补丁不会猜补歌手或歌名。

末尾括号之外的裸台名会保留，因为它可能是节目名的一部分，所以水印可能仍有残留。
匹配到已知尾注后，标题内所有 `�-` 都会规范为 `� -`，包括原本有意如此书写的内容。

对于这个电台，整个字段只剩 `ç` 等 Latin-1 形式的 UTF-8 引导字节时，
补丁将其视为截断文本，显示为 `�`。该规则只覆盖三／四字节引导字节（`E0`–`F4`）；
二字节引导字节（`C2`–`DF`，如 `Ã`）与真实 Latin-1 字母重叠，因此保留。
这是针对该电台的假设：
该位置若恰好是真实的单个重音字母，也会显示为 `�`；`Café`、`Jóga` 等完整单词会保留。
其他电台、未知格式的尾注和本地文件标签不应用这些规则。

封面匹配使用同样整理后的标题。播放期间开始的新录音，会将该标题保存到文件名和
`track` 元数据中；既有录音不会重写。该选项不增加网络请求，也不能找回上游已丢弃的字节。

## 录音配置

| 配置项 | 默认值 | 合法值与行为 |
| --- | --- | --- |
| `ffmpeg` | `"ffmpeg"` | 录制和收尾媒体时使用的程序名或路径。 |
| `ffprobe` | `"ffprobe"` | 录制前检查流信息时使用的程序名或路径。 |
| `recording_dir` | `<数据目录>/recordings` | 输出目录；相对路径在启动时解析。 |
| `probe_timeout_secs` | `5` | 1 到 300 的整数，录制前独立的编码探测期限。 |
| `recording_min_free_mb` | `16` | 正整数 MiB 最低余量；启动预检要求至少满足 `max(估算总大小 + 最低余量, 运行时停止阈值)`，录制期间也以此作为保留下限（另加检查间隔与收尾的有界缓冲）。 |

空间预检与每 2 秒一次的运行时监控都是保护措施，不是空间预留。无法得知时长或码率时，
启动预检要求满足最低余量加检查与收尾的有界缓冲，并提示无法估算总大小；录制期间会
继续监控目标文件系统剩余空间。详见[录音指南](recording.zh-CN.md)。

## 播客配置

| 配置项 | 默认值 | 合法值与行为 |
| --- | --- | --- |
| `podcasts.directory` | `<数据目录>/podcasts` | 下载目录；相对路径在启动时解析。 |
| `podcasts.country` | 界面语言 | Apple 目录地区：显式 `--country` 优先，再取此值，否则中文 CN、英文 US。 |
| `podcasts.refresh_hours` | `6` | 无符号 16 位整数（0–65535）；TUI 运行期间刷新到期订阅，`0` 关闭自动刷新；失败退避最多一天。 |

这些配置写在 `[podcasts]` 表中。播放倍速与自动连播独立保存在 SQLite 中，使用
`radio podcast speed` 和 `radio podcast auto-next` 设置，见[播客指南](podcasts.zh-CN.md)。

## 目录与网络配置

| 配置项 | 默认值 | 合法值与行为 |
| --- | --- | --- |
| `api_url` | 自动发现 | 兼容 Radio Browser 的 HTTP(S) 服务地址；`--api-url` 优先。 |
| `connect_timeout_secs` | `5` | 1 到 300 的整数，目录、artwork 及相关 HTTP 请求的连接超时。 |
| `request_timeout_secs` | `20` | 1 到 300 的整数，目录和 artwork 请求的整体超时。 |
| `auto_sync_days` | `7` | 无符号 16 位整数（0–65535）；已同步目录达到该天数时后台刷新，`0` 表示关闭。 |

### 目录来源与同步

电台目录来自第三方服务 [Radio Browser](https://www.radio-browser.info/)，
缓存在本地 SQLite 数据库中。源码仓库和发行包都不附带目录数据库。

Radio Browser 服务器会自动发现，并在有限次数内故障转移。可设置 `api_url` 或使用
`--api-url` 指定兼容服务。完整 `radio sync` 会获取所有可用分页。本地没有目录时，
TUI 和 `radio random` 先获取最热门的 1,000 个电台。

如果一次本可成功的同步会让旧目录缩减超过 25%，radio-cli 会拒绝它，
除非使用 `radio sync --accept-shrink`。失败、取消或被拒绝的同步都会保留旧目录。
TUI 同步也可用 `:sync-cancel` 取消。

`auto_sync_days` 只刷新曾经完成过完整同步的目录。自动同步在 TUI 后台运行，
并遵循相同的取消和缩减保护。

目录中的电台成功起播后，会向 Radio Browser 上报一次点击；重连不会重复上报。
自定义电台和临时直接流不会上报点击。

### 代理

目录和 artwork 的 HTTP 请求支持标准 `HTTP_PROXY`、`HTTPS_PROXY`、`ALL_PROXY` 和
`NO_PROXY` 环境变量。mpv 与音频后端使用各自的代理配置，因此目录可达不代表音频流可达。

## 界面配置

| 配置项 | 默认值 | 合法值与行为 |
| --- | --- | --- |
| `language` | 自动检测 | `"en"` 或 `"zh-CN"`；未知值提示一次并回退英文。 |
| `theme` | `"default"` | `"default"`、`"mono"` 或 `"light"`；非空 `NO_COLOR` 强制 mono。 |
| `artwork` | `"off"` | `"off"`、`"station"` 或 `"track"`，见 [artwork](#artwork)。 |
| `mouse` | `true` | TUI 是否捕获鼠标；`false` 允许终端原生选择文本。 |
| `keybindings.jump_to_playing` | `"''"` | 定位当前播放电台的快捷键，见[快捷键](#快捷键)。 |

### 语言

语言按以下顺序取第一个非空值：

1. `--lang`
2. `RADIO_LANG`
3. 配置文件中的 `language`
4. `LC_ALL`
5. `LANG`
6. 英文

`en`、`C`、`POSIX` 和 `en-*` 选择英文；`zh`、`zh-CN` 和 `zh-Hans` 选择简体中文。
其他值会提示一次并回退英文。`radio --lang ...`、`RADIO_LANG` 和配置项只影响新进程；
`:set language en|zh-CN` 只改变当前 TUI 会话。

中文界面中的国家/地区名来自固定版本的 Unicode CLDR 48 名称表，
以上游 `countrycode` 为键。无法识别或缺失代码时，依次回退到上游目录名称、代码、未知。
存储和 JSON 保留上游 `country`、`countrycode` 原值，`--country` 仍使用上游代码。

### 音频设备

`audio_device` 选择 mpv 输出设备。运行 `radio devices` 可查看配置的 mpv 程序
提供的设备名和说明。名称取决于 mpv 音频后端和本机硬件，重新连接设备后可能变化；
空值表示自动选择。

配置的本地播放器或输出设备启动失败时，会结束本次播放请求，不会尝试备用电台或线路，
因为更换音频流无法修复本地媒体配置问题。

## Artwork

artwork 是可选的 TUI 详情图片，不影响音频播放或录音。

| 值 | 来源 | 回退 |
| --- | --- | --- |
| `"off"` | 不加载图片 | 纯文字详情 |
| `"station"` | 当前展示电台的目录 `favicon` | 纯文字详情 |
| `"track"` | 当前曲目的 ICY `StreamUrl` 图片 | 电台台标，再回退纯文字 |

台标来自目录元数据，不探测音频流。升级旧目录后运行 `radio sync`，
可为已有记录补齐 `favicon`。

只有当详情面板展示的电台正在播放，并且 ICY `StreamUrl` 提供可用图片地址、
当前曲目标题非空时，才会请求曲目封面。探测间隔为 25 秒，可能被源站计为额外听众；
暂停、停止、切台或退出会停止探测。HLS 和本地录音回放不参与探测。
录音期间，封面探测让位于编码探测和录音连接，详情回退到台标或文字。

终端支持 Kitty、Sixel 或 iTerm2 图片协议时使用对应协议，否则使用 Unicode 彩色半块。
tmux 原生 Sixel 要求构建报告 `sixel_support=1`（tmux 3.6+）、已连接客户端的
`client_termfeatures` 包含 `sixel`，并能提供单元格像素尺寸。旧版本或探测失败时回退半块。
无需开启 `allow-passthrough`，程序也不会修改它。仅在启动时探测，查询失败会重试一次，
探测到的能力和单元格尺寸会沿用到 radio 重启。
多个客户端同时连接时，图片尺寸以选中客户端为准；若与 tmux 窗口采用的单元格尺寸不同，
图片可能被裁剪或留空。建议只连接一个客户端或统一单元格尺寸，更换客户端或字体尺寸后重启 radio。
不支持 Sixel 的客户端可能显示 `SIXEL IMAGE` 文字占位或灰度块字符，具体取决于 tmux 版本。
图片在详情文字下方居中，不会移动文字。单色主题、
小于 100×24 的终端，或文字下方空间不足时，详情保持纯文字。

仅下载不超过 256 KiB 的 JPEG/PNG，并限制解码尺寸。缓存位于数据目录的 `artwork/`，
按最近使用时间裁剪到最多 128 项、32 MiB。图片 URL 变化会生成新的缓存项；
超过 1 MiB 的缓存文件会在解码前丢弃。

部分 Sixel 终端（包括 xterm）的图片被弹窗或文字覆盖后可能消失，
关闭并重新打开详情通常可重绘。
Sixel 编码会将图片补齐到整数单元格，右侧或底部可能出现窄黑边，浅色主题下也如此。

## 快捷键

`[keybindings] jump_to_playing` 修改普通模式下定位当前播放电台并聚焦列表的快捷键。

支持的格式：

- 1 到 4 个可打印、非空白字符，例如 `"gp"`。
- 一个放在尖括号中的命名键，可带修饰符，例如 `"<F6>"`、`"<Ctrl-p>"`、
  `"<Alt-p>"` 或 `"<Shift-P>"`。
  命名键包括 `F1`–`F12`、`Space`、`Home`、`End`、`Enter`、`Tab` 和方向键，
  也可以是任意单个字符。`"<Shift-Tab>"` 按 BackTab 处理。
- `""` 禁用该快捷键。

默认值为 `"''"`：一秒内连按两次单引号。Ctrl-C 保留用于退出。
配置的绑定优先于已有的普通模式快捷键。目标在当前页时保留来源、筛选和排序；
否则切换到全部电台、清除筛选并加载目标分页。定位不会重新播放。

内置帮助面板会显示实际配置的按键；禁用时不显示该条目。

## 校验与数据归属

未知 TOML 字段会被拒绝，避免拼写错误被静默忽略。URL 非法时返回 `invalid_url`；
超时越界、最低余量为零、快捷键无效或音量大于 100 时，启动会以 `invalid_settings`
错误失败。

radio-cli 不会改写手写配置文件或 `config.example.toml`。可变状态位于所选数据目录：

- `radio.db` 保存目录、收藏、历史、录音索引、运行时音量、上次电台和同步元数据。
  历史保留最近 1,000 次成功播放。
- `command-history.json` 保存最多 100 条 TUI 命令；包含 URL 凭据的命令不会保存。
- `artwork/` 是可删除、大小有上限的图片缓存。
- `run/media.lock` 串行化 TUI、前台播放以及播客下载/标记写操作。独立
  `radio record`、`recordings info/recover/remove/transcript` 和
  `podcast transcript` **不获取 `media.lock`**，而是分别通过单录音锁
  （`run/recordings/*.lock`）、跨进程语音推理并发锁（`run/speech-inference.lock`，
  并发度 1）与单集音频锁（`run/podcast-audio/*.lock`）协调，从而与打开的 TUI 并存。

同一数据目录同时只允许一个 TUI/播放会话（`media.lock`）；目录查询、收藏、多路独立
录音和有界字幕读取/离线转写均可与之并行运行。并发运行多个手动 TUI 会话时，请为每个
会话使用不同的 `--data-dir`。完整锁分层说明见
[Agent Skills 使用指南](agent-skills.zh-CN.md)。

## 直播字幕

字幕默认关闭，直播识别支持 TUI 中的 HTTP(S) 流。识别在本机完成。
播客使用独立时间轴，见[同步字幕](podcasts.zh-CN.md#同步字幕)。
先安装 [uv](https://docs.astral.sh/uv/getting-started/installation/)，再运行：

```sh
radio subtitles setup
radio subtitles models list
radio subtitles models install sensevoice-small-int8
radio subtitles doctor
radio tui
```

从 0.9.0 升级时，未显式设置 `subtitles.model` 的配置现在会选择
`sensevoice-small-int8`，即使之前只安装了粤语预设。请先停止字幕会话，运行
`radio subtitles models install sensevoice-small-int8`，再运行
`radio subtitles doctor`，之后重新开启字幕。显式选择的模型保持不变；
若要继续使用旧模型，在配置的 `[subtitles]` 段中设置
`model = "sensevoice-small-yue-int8"`。升级不会自动下载模型或改写配置。

在 TUI 中用 `:subtitles on` 开启、`:subtitles off` 关闭，
`:subtitles history` 打开历史弹窗。`j/k`、方向键、Page Up/Down 滚动，
`Home` 查看最早保留的内容，`End` 恢复跟随最新字幕，`Esc` 关闭。
`:subtitles clear` 清空历史；`:subtitles retry` 重试失败的识别任务。
历史最多保留 500 段，换台或退出程序后丢弃。

字幕在详情面板中自动换行，突出当前句段。按 `3` 聚焦详情、`v` 切换字幕/信息，
滚动后按 `End` 恢复跟随。`:subtitles panel` 切换视图，`:subtitles follow`
打开字幕并恢复跟随。底部仅保留一行状态，完整历史仍可通过弹窗查看。

`setup` 会显式安装受管理的 Python 3.12，以及通过哈希锁定的 sherpa-onnx
2.0.1 / NumPy 2.2.6，环境位于 `<data>/speech/`。支持 Linux glibc x86_64
和 macOS x86_64/arm64；纯 musl 系统暂不支持此可选运行时。
该环境与系统 Python 隔离，正常识别不会下载软件包或模型。
安装需要访问 Python 分发源、PyPI、Hugging Face 和 GitHub。

SenseVoice 预设连同词表和 Silero VAD 约下载 240 MB；仅粤语的
`sensevoice-small-yue-int8` 连同 VAD 约 242 MB；
`qwen3-asr-0.6b-int8` 模型文件约 988 MB，另需 VAD，适合更广泛的多语言识别。
文件大小不代表峰值内存。上游 `sensevoice-small-int8` 权重采用
[FunASR 模型开源协议](https://github.com/modelscope/FunASR/blob/main/MODEL_LICENSE)，
与工具包代码的 MIT 许可分开。`sensevoice-small-yue-int8` 与 Qwen3 预设
标注 Apache-2.0；Silero VAD 采用 MIT；`models list` 提供许可证来源链接。
下载支持 `.part` 断点续传，通过
SHA-256 校验后才发布。`models verify ID` 校验，`models install ID` 安装或修复，
`models remove ID` 删除模型。安装或删除前请停止字幕会话。

两个 SenseVoice 预设使用同一份词表和图结构。各预设的文件各自存放在
`<data>/speech/models/<id>/` 下，只有 Silero VAD 文件在预设间共用。
`sensevoice-small-int8` 为默认项，覆盖粤语、普通话、英语、日语、韩语；
它会输出句末标点并启用逆文本正则化，口述数字会写成阿拉伯数字。
`sensevoice-small-yue-int8` 是 WenetSpeech-Yue 微调版，为兼容现有配置而保留；
新安装推荐上游预设。微调版仅识别粤语，无标点、不做逆文本正则化，
`language` 设置无法恢复多语言识别。所有预设均已接入 Silero VAD，按语音停顿切段；
这不会补充标点，也不保证按语法句子切分。

同一次 TUI 会话中，识别重连会复用未变化文件的成功校验结果；文件修改或替换后
会重新校验，新的 TUI 会话从全量校验开始。`models verify`、`doctor` 和安装
始终执行完整 SHA-256 校验。

模型下载持续接收数据时不设总时限；每次网络等待超过 20 秒无进展时中止，
下载过程中可随时取消。

安装会在下载前提示剩余下载字节数，检查可用磁盘空间，计入可续传文件并预留
64 MiB。可选的 `model_mirror` 为 HTTP(S) 基础 URL，文件布局为
`<base>/<model-id>/<file-path>`，例如
`https://mirror.example.com/radio-models/silero-vad/silero_vad.onnx`。
镜像失败后回退到官方源。镜像必须提供内置 manifest 锁定的原始文件，
文件大小和 SHA-256 校验仍为必需。此配置覆盖模型和 VAD 下载，不影响 Python
或软件包安装；不支持查询参数和 URL 片段。

```toml
[subtitles]
enabled = false
sync = "off"
sync_delay_secs = 8
model = "sensevoice-small-int8"
language = "auto"
threads = 0
max_segment_secs = 8
vad_profile = "standard"
uv = "uv"
# model_mirror = "https://mirror.example.com/radio-models/"
```

| 配置项 | 默认值 | 行为 |
| --- | --- | --- |
| `enabled` | `false` | TUI 播放时启动直播识别或加载播客字幕。 |
| `sync` | `"off"` | `"off"` 保持直连直播与独立采集连接；`"delayed"` 启用单路缓冲的直播字幕延迟同步。 |
| `sync_delay_secs` | `8` | `sync = "delayed"` 时的额外播放缓冲秒数，范围 4–20 秒。 |
| `model` | `"sensevoice-small-int8"` | 此模型、`"sensevoice-small-yue-int8"` 或 `"qwen3-asr-0.6b-int8"`，必须先安装。 |
| `language` | `"auto"` | SenseVoice：`auto`、`zh`、`yue`、`en`、`ja`、`ko`；仅 `sensevoice-small-int8` 遵循此取值。Qwen3 仅接受 `auto`。 |
| `threads` | `0` | 自动使用半数逻辑核心，限制在 1–4；显式值为 1–32。 |
| `max_segment_secs` | `8` | 单条字幕目标时长，范围 2–20 秒。离线 SenseVoice 转写保持至少 8 秒 Silero VAD 上下文并在识别后按 token 时间戳平衡断句（无可靠时间戳时保全原文）；直连直播与延迟同步模式保持各自延迟/活跃缓冲预算（延迟同步下上限为 `clamp(sync_delay_secs - 2, 2, 5)` 秒）。 |
| `vad_profile` | `"standard"` | Silero VAD 语音检测灵敏度：`"standard"`（阈值 `0.50`、最短语音 `250ms`）或 `"high-recall"`（阈值 `0.30`、最短语音 `120ms`）；高召回仅对官方 `sensevoice-small-int8` 生效，其余模型自动保持 `"standard"`。 |
| `uv` | `"uv"` | 仅 `setup` 使用的可执行文件名或路径。 |
| `model_mirror` | 未设置 | 可选模型下载基础 URL，失败回退官方源，仍执行固定 SHA-256 校验。 |

`:set subtitles.model ID` 切换会话模型并重启识别；`:set subtitles.vad_profile standard|high-recall` 切换会话 VAD 灵敏度；`:subtitles toggle` 切换开关；
`:subtitles sync [delayed|off|toggle]`、`:set subtitles.sync off|delayed` 和
`:set subtitles.sync_delay_secs 4-20` 用于调整当前会话的延迟同步模式与缓冲秒数。
这些命令不会改写配置文件。

默认 `sync = "off"` 时，直播字幕通过独立 FFmpeg 连接读取当前播放 URL。音频不会等待识别，
字幕时间范围表示采集位置，不是 mpv 播放位置。HLS、网络缓冲和暂停可能使两路处于不同直播位置。
暂停会停止采集，恢复时重新接入直播，即使 mpv 正在回放缓冲的声音。
静音不停止识别；历史中会标记重新连接的边界。

开启 `sync = "delayed"` 后，播放引擎持有单路 FFmpeg 解码 48 kHz 立体声 PCM 并写入有界环形缓冲：
mpv 在预缓冲满 `sync_delay_secs` 秒后开始播放（与 `playback_timeout_secs` 分开计时），
ASR 则独立读取并降采样为 16 kHz 单声道，因此模型加载、推理锁、反压或崩溃都不会阻塞或中断音频。
字幕随 mpv 的 `time-pos` 同步高亮（受 mpv 与 TUI 约百毫秒更新节奏限制，不承诺毫秒级无漂移；
超时或迟到的字幕不会卡音频，也不会抢占当前高亮）。首次从直连进入同步会提示并重缓冲；
关闭识别（`:subtitles off`）或切换模型会保留当前延迟播放管线而不跳回直播，显式退出
（`:subtitles sync off` 或 `:set subtitles.sync off`）则会重连回直连直播。
运行中执行 `:set subtitles.sync_delay_secs N` 时，只要当前延迟会话已有活跃拉流，
就会保持当前生效延迟、对应 VAD 上限与约 60 秒暂停缓冲不变，新值在下次重连或切台时生效。
暂停提供约 60 秒有界时移缓冲，未溢出时从暂停点无缝续听，溢出时明确提示并在恢复后回到距直播
当前生效延迟秒数处重建时间轴且丢弃陈旧字幕。支持 ICY `StreamTitle` 的流会复用同一条
FFmpeg 连接的元数据日志提取曲名、沿用既有清洗与 AsiaFM 处理并按解码 PCM 进度延迟对齐：
由于依赖 FFmpeg 解封装预读日志，曲名切换时间仅为近似值；若探测阶段在首帧 PCM 输出前收到多条不同曲名，
会降级显示电台名以避免提前误显；不支持可靠 ICY 更新的流（如 HLS）同样降级为电台名，不会残留旧曲名。

队列有固定上限，过载时跳过旧音频和字幕，不会无限积压；落后采集超过 30 秒的
识别结果会丢弃。网络故障最多重试三次，分别等待 1、3、7 秒。
同一连接在首段字幕产出至少 60 秒后再次产出字幕，才会重置重试预算；
短暂产出后就断开的连接仍会耗尽重试。模型或运行时故障需要修复或手动重试。
无效的 PCM 帧会被跳过，并标记音频中断。
字幕故障不停止播放或录音。录音仍使用其原有连接；部分电台会限制连接数量。
字幕启用期间（包括加载、等待重试和失败状态），曲目封面探测会让出辅助连接。

直播识别只提供会话内转写，暂不含直播翻译、本地录音 TUI 字幕、导出或云端识别。
音乐和噪声可能导致识别错误，模型公开评测分数不代表实际广播准确率。

## 离线字幕翻译

支持面向播客 TUI 播放（RSS、导入以及完整/渐进 ASR 字幕）和 `podcast transcript` /
`recordings transcript` CLI 查询导出的离线英↔中双语字幕翻译。翻译在隔离的内部子进程
（`current_exe()`）中按需运行，内置纯 Rust 的
[fxtranslate](https://crates.io/crates/fxtranslate) 0.5.0 引擎（`portable` 标量后端与
mmap 加载，无需 Python 运行时）。模型必须显式安装，绝不自动下载：

```sh
radio subtitles translate doctor
radio subtitles translate models list
radio subtitles translate models install en-zh
radio subtitles translate models verify en-zh
```

下载的 Mozilla Firefox Translations 模型包（`en-zh` 与 `zh-en`）在完成压缩 `.zst` 与
限长解压后的双重 SHA-256 校验后存放于 `<data-dir>/translation/models/<pack>/`，由 TUI
与 CLI 共用。译文缓存保存在 `<data-dir>/translation/cache.sqlite3`（WAL 模式，按哈希
条目身份、媒体指纹、模型包、模型版本、词表模式与句段键做增量事务写入），并在重新导入
字幕或删除录音时自动失效；纯只读查询不会创建 `translation/` 目录或数据库文件。

```toml
[subtitles.translation]
mode = "off" # off | bilingual | translated
direction = "auto" # auto | en-zh | zh-en
# model_mirror = "https://mirror.example.com/radio-translate-models/"
```

| 配置项 | 默认值 | 行为 |
| --- | --- | --- |
| `mode` | `"off"` | TUI 播客显示模式（`"off"`、`"bilingual"` 或 `"translated"`）。CLI 字幕查询命令未传 `--translation` / `--translate` 时仍默认为 `"off"`。 |
| `direction` | `"auto"` | `"auto"` 优先参考可信字幕语言元数据，再通过保守的多句抽样判定（过滤日语假名+汉字、韩语、其他非英语拉丁语种及低置信度片段并回退原文）；`"en-zh"` 或 `"zh-en"` 强制指定方向。 |
| `model_mirror` | 未设置 | 可选 HTTP(S) 镜像基础 URL（不含凭据、查询参数和片段），失败后回退官方 Hugging Face 源，仍执行固定 SHA-256 校验。 |

在 TUI 中可用 `:subtitles translate [off|bilingual|translated|toggle|direction auto|en-zh|zh-en]`、
`:set subtitles.translation.mode ...` 或 `:set subtitles.translation.direction ...`
调整当前会话设置，不会改写配置文件。直播电台实时翻译与本地录音 TUI 字幕回放不在本版本范围内。
内嵌的 MPL-2.0 `fxtranslate 0.5.0` 对应版本源码可从 crates.io 及上游仓库获取；各模型包许可见
`radio subtitles translate models list`。
