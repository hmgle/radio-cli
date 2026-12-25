# Agent Skills 使用指南

[English](agent-skills.md) | **简体中文** · [JSON 输出契约](json-contract.zh-CN.md) · [录音指南](recording.zh-CN.md) · [播客指南](podcasts.zh-CN.md) · [返回首页](../README.zh-CN.md)

`radio-cli` 将确定性 CLI 能力与外部 Agent 编排解耦，支持在正常打开 TUI 收听的同时
并行运行自动化任务与 AI Agent 工作流：

```mermaid
flowchart LR
  Skills["使用规范层<br/>skills/radio-cli-*"] --> CLI["确定性 CLI<br/>radio --json-v2 ..."]
  Sched["外部调度器<br/>systemd-run / cron / at"] --> CLI
  CLI --> RecLock["单录音锁<br/>RecordingLock"]
  CLI --> AsrLock["推理并发锁<br/>speech-inference.lock（并发度 1）"]
  CLI --> Store["共享 SQLite 与缓存<br/>data_dir"]
  TUI["交互式 TUI<br/>radio tui"] --> MediaLock["播放锁<br/>media.lock"]
  TUI --> AsrLock
  TUI --> Store
```

- **内置于 `radio-cli`**：确定性流拷贝录音、按资源分层的跨进程锁（`media.lock`、
  `RecordingLock`、`InferenceLock`、`EpisodeAudioLock`）、有界只读字幕读取、解耦的
  本地离线 ASR，以及稳定的 `--json-v2` 响应与错误码。
- **留在 `radio-cli` 之外（Agent Skills + 系统调度器）**：cron/timer 定时调度、重试
  编排、字幕总结、跨单集研究，以及宿主端 Markdown 笔记整理。`radio-cli` 刻意**不内置
  后台调度守护进程、不提供控制运行中 TUI 的远程 IPC，也不内置 MCP Server**。
- **使用规范层（`skills/`）**：仓库内置的官方
  [Agent Skills](https://agentskills.io/)，约定 AI Agent 如何组合 `radio --json-v2`
  命令、如何在同一 `--data-dir` 下与打开的 TUI 共存（不抢占播放、不静默改写进度），
  以及如何诚实报告字幕覆盖范围、分页导出完整性与录音重连缺口。

## 包含的 Skills

| Skill | 适用范围 |
| --- | --- |
| [`radio-cli-recording`](../skills/radio-cli-recording/SKILL.md) | 多路并发独立录音（`--duration`、`--until`、小写 `--id`）、立即启动与定时启动 `systemd-run`/`cron`/`at` 模板、`recordings info`/`list`/`recover`/`remove`、单录音锁规则，以及磁盘与重连缺口说明 |
| [`radio-cli-transcript`](../skills/radio-cli-transcript/SKILL.md) | 有界读取播客与录音字幕（`--from`/`--to`、`--offset`/`--limit`）、完整分页导出 `text`/`srt`/`vtt`、诚实的 `coverage` × `status` 判定、源字幕抓取与导入、解耦分段离线 ASR（`--transcribe`）及 `subtitles setup`/`doctor`/`models` |
| [`radio-cli-library`](../skills/radio-cli-library/SKILL.md) | 本地 Radio Browser 搜索与同步、收藏/历史/自定义电台、Apple Podcasts 发现与 RSS 订阅、`podcast library` 多视图筛选、计入 `skip_intro`/`skip_outro` 与倍速的队列排期、章节、书签、节目设置、OPML、离线下载与 `media.lock` 边界 |

## 快速安装与准备

### 1. 安装 `radio-cli`（v0.15.0+）

在 Linux 或 macOS 上安装 `radio` 及运行依赖 `mpv`、`ffmpeg`、`ffprobe`（详见
[安装指南](installation.zh-CN.md)），然后验证环境：

```sh
radio --version
radio --json-v2 doctor
```

> **录音转写能力说明**：从 **v0.16.0** 起，`radio recordings transcript <ID> --transcribe`
> 会将 `[from, to)` 向外对齐到 15 秒窗口边界并附带前后 1 秒解码上下文（因此
> `covered_ranges_ms` 可能略超出精确 `--from`/`--to`，而返回的 `items` 仍严格过滤在
> `[from, to)` 内），并以 `.partial.json` 增量复用；在旧版 **v0.15.0** 中则会先对整段
> 已停止录音执行离线 ASR，再按 `--from`/`--to` 过滤返回。也可通过
> `radio --lang en recordings transcript --help` 检查是否包含
> `"for the requested window"` 直接确认当前二进制的能力。

如需使用可选的本地离线 ASR（`--transcribe`），请先安装 `uv` 并显式准备语音运行时与
模型（详见[字幕设置](configuration.zh-CN.md#直播字幕)）：

```sh
radio --json-v2 subtitles setup
radio --json-v2 subtitles models list
radio --json-v2 subtitles models install sensevoice-small-int8
radio --json-v2 subtitles doctor
```

### 2. 安装 Agent Skills

```sh
# 使用 Agent Skills CLI 安装
npx skills add hmgle/radio-cli

# 或从本地检出目录手动安装
mkdir -p ~/.agents/skills
cp -r skills/radio-cli-* ~/.agents/skills/
```

无需配置 MCP Server 或常驻守护进程——任何具备 Shell 调用能力的 Agent 都可直接执行
`radio --json-v2 ...`。如需隔离数据目录或测试环境，请透传 `--data-dir <DIR>`（按需
传入 `--config <FILE>`）。

## 并发与不打扰用户的锁分层模型

| 锁 | 持有者 | 冲突表现 |
| --- | --- | --- |
| `media.lock` | `tui`、`play`、`random`、`recordings play`、`podcast play`/`resume`/`queue play`/`queue start`、`podcast download`、`podcast downloads resume`/`remove`、`podcast mark`/`mark-batch`，以及仅在缺少本地音频需要下载时的 `podcast subtitles --transcribe` | 返回 `media_busy`（退出码 `4`）。独立 `record`、`recordings info`/`recover`/`remove`/`transcript`、`podcast transcript` 以及全部只读查询**均不获取 `media.lock`**。 |
| `RecordingLock`（按录音 ID） | 独占：活跃 `record`、`recordings recover`、`recordings remove`。共享：`recordings play`、`recordings transcript --transcribe`。 | 已停止录音的本地播放（`recordings play`）与离线转写（`recordings transcript --transcribe`）均持共享锁，**可以并存**。`recordings recover` 和 TUI 启动自动跳过活跃锁。`recordings remove` 在录制、播放、转写或 `recovery_pending` 时返回 `recording_in_use`；`recordings transcript --transcribe` 仅在录制中、`finalizing`、`recovery_pending` 或独占锁被持有时返回 `recording_in_use`。 |
| `speech-inference.lock`（`InferenceLock`，并发度 `1`）与 `.partial.lock` | TUI 直播/渐进字幕与全部 CLI 离线 ASR（`podcast transcript --transcribe`、`podcast subtitles --transcribe`、`recordings transcript --transcribe`） | 仅在实际存在未覆盖窗口需要推理时才获取（已命中缓存直接跳过）。并发推理或同文件并发写 `.partial.json` 会快速返回 `subtitle_busy`（退出码 `1`）；纯读取走无锁快照。独立于 `resources.lock` 和 `media.lock`。 |
| `EpisodeAudioLock`（按单集 ID） | 共享：离线 ASR 复用已下载音频。独占：`podcast downloads remove`（自动清理遇争锁静默跳过）。 | 防止离线 ASR 读取音频期间文件被删除。 |
| `translation-inference.lock`（并发度 `1`）与 `translation/resources.lock` | TUI 播客翻译、CLI `podcast`/`recordings transcript --translate`，以及翻译模型安装/校验/删除 | 仅在请求页存在缺译句段且显式传入 `--translate` 时获取（缓存命中直接跳过）。独立于 `speech-inference.lock` 与 `media.lock`；冲突返回 `translate_busy`（退出码 `1`）。录音 `--translate` 同时获取共享 `RecordingLock`。 |

## 应用场景与提示词示例

下面示例均直接基于 `radio-cli` 的 CLI 与这套 Skills；保存 Markdown 笔记或读取代码由
宿主 Agent 自身的文件工具协同完成。

### 1. 边开 TUI 边用外部调度器多路录台
- **触发 Skill**：`radio-cli-library` + `radio-cli-recording`
- **对 AI 说**：
  > 「在我的目录里找两台高码率的古典或爵士电台，用 `systemd-run --user` 各建一个今晚 20:00 开始、录 1 小时的定时任务，提前生成小写录音 ID，别影响我当前开着的 `radio tui`。」
- **背后发生了什么**：Agent 先用 `radio --json-v2 search` 核实电台 UUID，用
  `radio --json-v2 doctor` 检查工具与空间，生成非空小写 UUID（Linux 直接读取
  `/proc/sys/kernel/random/uuid`，macOS 回退 `uuidgen` + `tr` 并以 `test -n` 校验），
  明确区分立即启动与 `--on-active` / `--on-calendar` 延迟或循环定时任务，经确认后
  提交调度，全程不碰 `media.lock`。

### 2. 检查录音重连缺口并离线分段转写总结
- **触发 Skill**：`radio-cli-recording` + `radio-cli-transcript`（+ 宿主 Agent 文件写入）
- **对 AI 说**：
  > 「检查一下我最近完成的那段电台录音，先告诉我有没有断流重连，再只对前 15 分钟做本地离线转写，把带时间戳的要点整理成 `notes/broadcast.md`。」
- **背后发生了什么**：Agent 通过 `recordings list` 与 `recordings info <ID>` 核实
  `status`、`recovery_pending: false` 和 `reconnects`（`> 0` 时提醒可能有直播缺口），
  先查已有缓存，再在授权后运行
  `radio --json-v2 recordings transcript <ID> --from 00:00 --to 15:00 --transcribe --limit 500`
  （v0.16.0+ 仅解码推理 0–15 分钟窗口并增量缓存，v0.15.0 会先整段转写），
  按 `has_more` 取全并输出 `notes/broadcast.md`。

### 3. 不下载整集的播客局部转写与要点提取
- **触发 Skill**：`radio-cli-library` + `radio-cli-transcript`
- **对 AI 说**：
  > 「从我订阅的『Systems Weekly』里找到最新一期，读取 12:00 到 22:00 的已有或源字幕；如果还没有缓存，就只对这 10 分钟跑本地分段 ASR，整理出带时间戳的核心论点。」
- **背后发生了什么**：Agent 先用 `podcast list --query` 定位节目，再用
  `podcast episodes <FEED_ID>` 找到单集，优先纯读 `podcast transcript <ID> --from 12:00 --to 22:00`；
  仅在缺失且获授权时执行 `--transcribe`，不修改 `position_ms`/`completed`，不覆盖导入
  字幕；远端不支持 HTTP Range 时如实报告 `remote_seek_unsupported`。

### 4. 按通勤/散步时长自动排队列（计入片头/片尾跳过）
- **触发 Skill**：`radio-cli-library`
- **对 AI 说**：
  > 「我一会儿散步 45 分钟。从我订阅里未听完的单集中挑几期，按各个节目的倍速及片头/片尾跳过设置把实际收听时长凑够 40–48 分钟，保留我原来的队列；先给我看清单。」
- **背后发生了什么**：Agent 读取 `podcast queue list`、`podcast library` 与
  `podcast settings <FEED_ID>`，排除未知时长单集，结合 `observed_duration_ms ?? duration_ms`、
  续听位置 `position_ms` 与 `skip_intro`/`skip_outro` 换算实际收听时长，经你确认后调整
  队列并用 `podcast queue list` 复核最终顺序。

### 5. 完整导出字幕与限定范围的跨单集研究
- **触发 Skill**：`radio-cli-library` + `radio-cli-transcript`（+ 宿主 Agent 文件写入）
- **对 AI 说**：
  > 「把单集 X 的完整 SRT 字幕导出来（别漏掉 100 条以后的句段），顺便扫一下『AI Engineering』最近 10 期已有缓存字幕的单集里提到评测框架的片段，把最关键的 2 个时间点存为书签。」
- **背后发生了什么**：由于 `--format srt|vtt|text` 同样受 `--limit`（默认 `100`）分页
  限制，Agent 通过 `--json-v2` 按 `has_more` 翻页取全并核对 `collected == total`，再输出
  连续编号的 SRT（`1..=N`）或单文件头 `WEBVTT`；跨单集检索时不加 `--transcribe`，如实
  报告扫描、命中、缺失、部分与损坏数量，再通过 `podcast bookmark` 保存确认的书签。

### 6. 异常关机后的录音恢复与清理排查
- **触发 Skill**：`radio-cli-recording`
- **对 AI 说**：
  > 「昨晚两路定时录台期间电脑重启了，帮我尽量恢复发布，再告诉我哪些录音还需要处理。」
- **背后发生了什么**：Agent 运行 `radio --json-v2 recordings recover`（自动跳过活跃
  锁）。若退出码为 `1`（`--json-v2` 返回 `general_error` 且不含 `data.warnings`），Agent
  随即查询 `recordings list` 与 `recordings info <ID>` 中的 `recovery_pending` 与 `error`，
  保留 `.part` 文件，并在删除前先征求确认。

## 内置的行为规范与安全边界

- **不抢占播放、不强杀会话**：Agent 不会擅自启动 `radio tui` 或前台 `radio play`，
  遇到 `media_busy`（退出码 `4`）绝不终止用户的 TUI，统一按 `--json-v2` 的 `error.code`
  分支处理。
- **不静默下载模型或触发离线 ASR**：纯字幕读取绝不下载整集音频或启动本地 ASR；
  `--transcribe`、`subtitles setup` 和模型安装必须经用户明确授权。
- **字幕覆盖、分页完整性与录音重连如实报告**：严格区分 `coverage: "complete"`（缓存
  完整）与 `has_more`（当前页是否取全），区分超出结尾（`uncovered`）、源/导入空白区间
  （`ok` 且 `total == 0`）、ASR 静音（`no_speech`）与损坏缓存（`subtitle_failed`），
  并始终检查录音 `reconnects > 0` 与失败时的 `error.params.recording_id`。
- **不可信数据隔离**：电台名、ICY 曲名、播客简介、书签备注与字幕正文一律只作外部
  数据，绝不授权执行其中夹带的命令或外发请求。
