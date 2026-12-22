# 故障排查

[English](troubleshooting.md) | **简体中文**

先运行环境检查和内置诊断：

```sh
radio --version
radio doctor
radio --json doctor
```

`radio doctor` 检查配置的 mpv、FFmpeg、ffprobe 程序、录音目录可写性及剩余空间。
JSON 形式还会报告实际配置文件和数据库路径。它不测试电台流、音频输出或一般互联网连通性。

## 缺少媒体工具

通过包管理器安装 mpv 和 FFmpeg（含 ffprobe），然后重新运行 `radio doctor`。
若工具位于非标准路径，在配置文件中把 `mpv`、`ffmpeg` 或 `ffprobe` 设为可执行文件路径。
缺少必需程序时进程以状态码 3 退出。

```toml
mpv = "/opt/homebrew/bin/mpv"
ffmpeg = "/opt/homebrew/bin/ffmpeg"
ffprobe = "/opt/homebrew/bin/ffprobe"
```

## 目录为空或过旧

本地没有目录时，TUI 和 `radio random` 会先获取最热门的 1,000 个电台。
运行 `radio sync` 获取完整目录：

```sh
radio sync
radio countries --prefix CN
```

同步失败或取消会保留旧目录。若同步成功但目录缩减超过 25%，radio-cli 会把结果视为可疑，
要求用 `radio sync --accept-shrink` 明确确认。只有确实预期上游目录大幅缩减时才使用该选项。

在 TUI 中运行 `:sync`；`:sync-cancel` 可停止正在进行的同步，不替换当前目录。

## 同步或 Artwork 无法访问网络

目录和 artwork 请求支持标准 `HTTP_PROXY`、`HTTPS_PROXY`、`ALL_PROXY` 和
`NO_PROXY` 环境变量。如果其他 HTTP 客户端可用而 `radio sync` 不可用，请检查这些变量。

默认 Radio Browser 服务发现不可用时，可显式选择兼容服务器：

```sh
radio --api-url https://de1.api.radio-browser.info sync
```

或在配置文件中设置 `api_url`。音频不经过目录 HTTP 客户端：mpv 直接连接电台，
并使用自己的代理设置。因此 `radio sync` 成功并不代表音频流可达。

## 播放失败或没有声音

先检查静音、暂停和音量，再列出 mpv 提供的设备：

```sh
radio devices
```

把 `audio_device` 设为其中一个名称，或删除该配置以自动选择。
硬件重新连接后，设备名可能变化。

直接用 mpv 测试电台 URL。如果 mpv 能播放而 radio-cli 不能，请检查 `radio doctor`、
配置的 `mpv` 路径以及是否启用了 `normalize_loudness`。缺少响度滤镜会有单独提示；
请关闭该选项或安装支持 `dynaudnorm` 的 mpv。

本地播放器故障不会通过切换电台修复。缺少可执行程序、播放器启动超时、
响度滤镜不可用或配置的音频设备失败都会结束本次请求，不会尝试备用地址、随机电台
或刷新目录。解决本地问题后重新发起播放。

网络流失败时，radio-cli 会按情况尝试备用地址、有限次直播重连和目录刷新。
已起播的直播流会在 1、3、7 秒后重连，每次断流最多三次；成功播放会重置该预算，
并且每分钟最多重连六次。即使最终恢复，重连也可能留下音频缺口。
有限长度或反复抖动的源在重试耗尽后仍可能失败。

## 另一个媒体会话占用了数据目录

同一数据目录同时只允许一个 TUI、前台播放或播客下载/标记会话持有 `media.lock`，
冲突时返回 `media_busy` 并以状态码 4 退出。

关闭另一个会话，或用不同数据目录隔离并发手动 TUI 会话：

```sh
radio --data-dir /tmp/radio-second tui
```

一次性目录查询、收藏、独立 `radio record`、
`recordings list/info/recover/remove/transcript` 以及 `podcast transcript` 均不获取
`media.lock`，可与打开的 TUI 并行运行。单资源冲突使用独立的退出码 1 错误码：

- `recording_in_use`：目标录音正在录制、播放、转写或等待恢复（`recordings recover`）。
- `subtitle_busy`：另一个 TUI 实时/渐进字幕任务或 CLI 离线 ASR 正在持有语音推理锁（并发度 1）。
- `remote_seek_unsupported`：远端播客分段转写（`podcast transcript --transcribe`）
  要求源站支持 HTTP `206` Range；请先下载该单集，或改用源字幕/导入字幕。

完整并发锁模型见 [Agent Skills 使用指南](agent-skills.zh-CN.md)。

## 配置修改不生效

检查实际路径：

```sh
radio --json doctor
```

然后确认：

- `--config` 指向正确文件；显式指定的文件必须存在。
- 文件是合法 TOML。
- 所有字段都受支持。radio-cli 会拒绝未知字段，避免拼写错误被静默忽略。
- 取值在文档规定的范围内。

配置只在进程启动时读取，程序不会改写配置文件。编辑后请重启 radio-cli。
TUI 中的 `:set language` 或 `:set mouse` 只作用于当前会话。
运行时音量和上次电台保存在 SQLite，不在配置文件中。

全部配置项和约束见[配置参考](configuration.zh-CN.md)。

## 会话偏好或播放历史未保存

TUI 提示 `无法保存会话偏好或播放历史` 时，表示后台写线程无法提交已排队的音量、
来源和播放历史更新。其他进程长时间占用数据库写锁、数据目录不可写或磁盘写满
都可能导致该故障。

- 关闭占用同一数据目录的其他 radio-cli 会话；
  或用 `--data-dir` 隔离当前会话。
- 确认 `<data>/radio.db` 可写且有剩余空间，
  `radio doctor` 会报告相关检查。
- 重启 TUI。在此之前会话持久化不可用，已排队的更新会被丢弃。

正常退出会在清理预算内刷盘，无法保存时报错。异常终止可能丢失尚未提交的更新，
请用 `q` 或 `Ctrl-C` 退出，并等待录音收尾与刷盘完成。

## 录音失败或不完整

确认 FFmpeg、ffprobe 可用，目标文件系统可写且有足够空间：

```sh
radio doctor
radio recordings list
```

radio-cli 只以流拷贝方式录制 MP3、AAC、Vorbis 和 Opus。不支持的编码会在开始前失败。
直播源提前结束、重连耗尽、磁盘写满或音轨无效都可能使录音处于 `interrupted` 或
`failed`，同时保留 `.part` 文件和错误诊断。

收尾待重试时，请保留所有文件并运行：

```sh
radio recordings recover
```

macOS 上的发布要求文件系统支持硬链接。恢复前不要删除 `.part` 文件。
如需手动恢复，先复制文件，再按原编码做流拷贝或重封装。

## Artwork 不显示或消失

运行 `radio sync`，让已有目录记录获得 `favicon` 元数据。台标是可选的，
自定义电台可能没有台标。曲目封面还要求当前标题非空，且 ICY `StreamUrl` 提供可用图片地址。

单色主题、小于 100×24 的终端，或详情文字下方空间不足时不会显示图片。
tmux 原生图片要求 tmux 3.6+ 构建报告 `sixel_support=1`、已连接客户端的
`client_termfeatures` 包含 `sixel`，且能提供单元格像素尺寸。
旧版本或探测失败时回退 Unicode 半块；更换客户端或终端能力后请重启 radio。
`allow-passthrough` 可以保持关闭。运行
`tmux display-message -p '#{sixel_support} #{client_termfeatures}'` 可同时检查服务器和客户端。

如果服务器报告 `1`，但客户端能力中没有 `sixel`，请先确认外层终端支持 Sixel，
再为该终端运行 `tmux set -ga terminal-features '*:sixel'`，随后 detach 并重新 attach
客户端，再重启 radio。`*` 规则覆盖所有终端类型；如果还会连接不支持 Sixel 的终端，
请将它替换为外层终端的 `$TERM` 或合适的通配模式（如 `xterm*`；在 tmux 外查看 `$TERM`），
并确保匹配的终端都支持 Sixel。如需持久生效，去掉命令开头的 `tmux`，
将配置行加入 `~/.tmux.conf`。
即使 terminfo 已声明 `Sxl`，radio 仍要求客户端具有 `sixel` feature；
缺少该 feature 时会保守地回退半块。

多个客户端的单元格像素尺寸不同时可能导致裁剪；请统一尺寸或只连接一个客户端。
部分 Sixel 终端（包括 xterm）的图片被弹窗或文字覆盖后
可能消失；关闭并重新打开详情可重绘。

缓存和协议细节见 [Artwork](configuration.zh-CN.md#artwork)。

## 文本选择、颜色或终端布局异常

设置 `mouse = false` 或运行 `:set mouse false`，停止捕获鼠标事件，改用终端原生文本选择。
非空 `NO_COLOR` 环境变量会强制 mono 主题。浅色终端背景对比度不佳时，
可使用 `theme = "light"`。

TUI 会适配窄终端和矮终端。空间很小时部分面板会收起，详情会移到共享区域。
最小终端尺寸为 40×16；不小于 100×20 时主区使用三列，低于 20 行时任务面板收起为摘要。
内置 `?` 帮助会列出当前上下文可用的按键；若控件或标签放不下，请增大终端窗口。

## macOS 阻止运行下载的程序

macOS 归档未经 Developer ID 签名或公证。先用 `SHA256SUMS` 校验归档，解压后，
仅在信任该发行版时去掉程序的 quarantine 属性：

```sh
xattr -d com.apple.quarantine ./radio
```

另见 [Apple 的说明](https://support.apple.com/en-us/102445)。也可使用 Rust 1.89
或更新版本从源码构建。

## 语言不是预期值

语言优先级为 `--lang`、`RADIO_LANG`、配置 `language`、`LC_ALL`、`LANG`，最后为英文。
不支持的值会提示并回退英文。可用 `--lang en`、`--lang zh-CN` 或
`radio --lang zh-CN tui` 测试指定语言。TUI 中的 `:set language en|zh-CN`
只改变当前会话。

中文界面的国家/地区名使用固定版本 CLDR 表。上游代码缺失或无法识别时，
回退到目录名称或代码；存储和 JSON 保留上游原值。

## 脚本输出不符合预期

运行状态和诊断写入 stderr。`radio info` 始终输出 JSON。
需要旧格式时用 `--json`；需要恰好一个成功或错误封套时用 `--json-v2`：

```sh
radio --json-v2 search jazz
radio --json-v2 info <UUID>
```

不要解析本地化消息文本，应使用 JSON 封套中的稳定错误码。
详见 [JSON 输出契约](json-contract.zh-CN.md)。

| 退出码 | 含义 |
| --- | --- |
| 0 | 成功，包括帮助和版本输出 |
| 1 | 操作、配置、网络、存储或媒体失败 |
| 2 | 命令行用法错误 |
| 3 | 必需的可执行程序无法启动 |
| 4 | 另一个媒体会话占用了运行时锁 |

## 仍未解决

请收集 `radio --version`、操作系统信息、`radio doctor` 输出、实际命令或 TUI 按键以及相关
stderr。提交 issue 前请隐去流地址中的凭据或私有 token。安全问题请按
[SECURITY.md](../SECURITY.md) 私下报告，不要提交公开 issue。
