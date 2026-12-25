# 录音指南

[English](recording.md) | **简体中文** · [Agent Skills 使用指南](agent-skills.zh-CN.md)

radio-cli 使用 FFmpeg 以流拷贝方式录制选中的音频流，不重新编码、不转码，
也不会主动改变音质。录音既可在 TUI 中操作，也可通过独立 CLI 命令完成。

## 开始与停止

```sh
radio record <UUID>
radio record <UUID> --duration 30m --output-dir ./recordings
radio record <UUID> --until 2026-12-18T10:00:00+08:00 --id <RECORDING_UUID>
```

独立命令会一直运行，直到按 `Ctrl-C`、达到 `--duration` 时长或到达 `--until`
指定的 RFC 3339 截止时间（`--until` 与 `--duration` 互斥）。独立录音不占用播放
`media.lock`，可在同一 `data_dir` 中多路并录并与打开的 TUI 共存。可选 `--id <UUID>`
便于外部调度在进程异常中止后仍通过 `recordings info <ID>` 关联记录（重复 ID 会报错）。
进度和输出路径写入 stderr。
在 TUI 中按 `r` 开始或停止录制当前播放电台。播放必须已进入播放或暂停状态；
若仍在连接，请等待起播。临时直接 URL 需先保存为自定义电台才能录音。

`--duration` 接受纯秒数以及带 `s`、`m`、`h` 的值，范围为 1 秒至 365 天，按媒体时长
停止 FFmpeg；`--until` 则按绝对 RFC 3339 墙钟截止时间主动正常收尾，即使流缓冲或
传输偏慢也不会超时误判。两者均不保证源站持续在线到截止点；切点以音频包为单位，
无法保证落在精确的歌曲或节目边界。

暂停播放不会暂停录音。TUI 中切换电台会结束当前录音；要录制新电台需再次按 `r`。

## 格式

radio-cli 在启动 FFmpeg 前用 ffprobe 探测实际音轨，不会盲信目录中的编码字段。

| 探测到的编码 | 容器 / 扩展名 |
| --- | --- |
| MP3 | MP3 / `.mp3` |
| AAC，包括常见 HLS AAC | ADTS AAC / `.aac` |
| Vorbis | Ogg Vorbis / `.ogg` |
| Opus | Ogg Opus / `.opus` |

不支持的编码会在开始录制前报错。即使启用了 `normalize_loudness`，录音仍是流拷贝；
该配置只影响播放。

## 文件与命名

每个录音先写入目标目录中唯一的 `.part` 文件。正常结束后，radio-cli 验证音轨、
发布最终文件并写入 JSON sidecar。最终文件不会覆盖已有文件。

默认目录是数据目录下的 `recordings/`。可用 `recording_dir` 或 `--output-dir` 覆盖；
相对路径在启动时按工作目录解析。

文件名包含电台名；如果录音是在播放会话中启动的，还会包含当时已知的曲名。
之后切歌不会重命名文件。未知曲名使用仅含电台名的格式。不安全字符会被移除，
曲名词语间的空白变为下划线，名称同时受字符数和字节数限制。

完成或失败的录音都会在媒体文件旁生成 sidecar，记录电台、radio-cli 实际请求的地址、
时间、编码、媒体时长、完成状态、重连次数以及可用时的错误诊断。
源站重定向后，最终 CDN 地址可能不可见。

## 状态与恢复

录音数据库记录 `recording`、`complete`、`interrupted`、`failed`、`finalizing` 等状态。
可用以下命令查看和管理：

```sh
radio recordings list
radio recordings info <ID>
radio recordings transcript <ID> --from 00:00 --to 05:00 --transcribe
radio recordings transcript <ID> --translation bilingual --translate --format srt
radio recordings play <ID>
radio recordings remove <ID>
radio recordings remove <ID> --index-only
radio recordings open
```

`recordings info` 输出单条录音的完整 JSON 元数据（含 `started_at`、`stopped_at`、
`media_duration_ms`、`reconnects`、`status` 及请求时长/截止时间）。`recordings transcript`
无锁快照读取已缓存的完整或局部字幕；显式传入 `--transcribe` 时，对已停止且可解码的录音
（`complete` 或已恢复的 `interrupted`）按 15 秒窗口执行分段离线 ASR，不阻塞 TUI 播放。
`--from`/`--to` 限定实际解码与转写的 `[from, to)` 媒体时间区间，并向外对齐到 15 秒
窗口边界且附带前后 1 秒解码上下文（省略 `--to` 转写到结尾，省略 `--from` 从头开始，
均省略则完整转写）；已完成窗口以增量缓存保存在 `data_dir` 下（绑定磁盘文件指纹，
原路径替换文件后自动失效），确认越界至 EOF 时直接返回 `status: "uncovered"` 而不
启动 ASR 或写入假覆盖范围，补齐至结尾后自动提升为完整缓存；活跃或待恢复录音返回
`recording_in_use`。
传入 `--translation off|bilingual|translated` 与可选 `--translation-direction auto|en-zh|zh-en`
可读取已缓存译文（默认 `off`）；显式传入 `--translate` 时仅翻译当前请求页的缺译句段
（持有共享 `RecordingLock`、校验磁盘音频指纹，对录制中、`finalizing` 或待恢复录音返回
`recording_in_use`）。
`recordings remove` 默认删除索引对应的媒体文件与 sidecar，`--index-only`
保留媒体文件与 sidecar 仅删索引；两种模式均会清理 `data_dir` 下的全部派生录音字幕缓存
（含完整、局部文件与 `translation/cache.sqlite3` 中的录音译文缓存；录音处于录制、播放、
转写、翻译或待恢复状态时返回 `recording_in_use`）。
`recordings open` 使用平台文件管理器打开配置的录音目录。

中断或失败的录音会保留 `.part` 文件和诊断状态。`radio recordings recover`（以及 TUI
启动自动恢复）会跳过持有单录音活跃锁的进行中录音，仅恢复遗留或待收尾的录音发布，
但不会把中断的直播采集变成完整录音。

macOS 上的发布要求文件系统支持硬链接。发布中断时请保留文件并先运行
`radio recordings recover`，不要提前手动清理。

如需手动恢复 `.part`，先复制成新文件，再根据原编码用 FFmpeg 重封装或流拷贝。
不要覆盖临时文件的唯一副本。

## 重连与不完整采集

HTTP/ICY 连接异常截断时使用 FFmpeg 的重连能力，指数退避上限为 2 秒；
HLS 分片重新拉取失败也计入重连。
重连可能留下直播音频缺口；完成的录音会保留重连次数并显示提示，
因为媒体中可能存在缺段。

重试耗尽后，radio-cli 保留临时文件和失败诊断。直播源提前结束不会被当作完整录音，
有限长度的源也不会循环播放来凑足指定时长。

边听边录最多使用两条并发上游音频连接。编码探测连接会在录音连接启动前关闭。
一个 HLS 媒体任务可能请求多个分片。曲目封面所用的 ICY 探测占用同一音频连接预算，
并会在开始录音前让出连接。artwork 图片下载和目录 HTTP 请求不计入该预算。

## 磁盘空间

录音前会检查目标文件系统（包括自定义的 `--output-dir`）。估算顺序优先使用探测到的
音频流码率，其次容器码率，再次目录码率，叠加 `recording_min_free_mb` 配置的最低
余量，并至少要求满足运行时停止阈值（`recording_min_free_mb` 加检查与收尾的有界
缓冲）。这覆盖了首次 2 秒周期检查前的窗口，避免无限期、未知码率或极短录音在可用
空间已低于运行时阈值时仍启动并击穿保留值；无法得知时长或码率时仍会提示总大小未知。

FFmpeg 运行期间，radio-cli 每隔 2 秒检查一次实际录制目标目录所在文件系统的剩余
空间。`recording_min_free_mb` 同时作为运行时最低保留下限，并在此基础上叠加一段
有界缓冲余量，用于覆盖两次检查之间、FFmpeg 优雅收尾以及元数据/sidecar 写入产生
的字节。当可用空间低于停止阈值，或空间检查连续失败 3 次时，radio-cli 会走现有
有界优雅收尾流程停止 FFmpeg，将录音记为 `interrupted`，保留 `.part` 音频文件和
恢复元数据，并在 CLI 与 TUI 中一致展示停止原因。若收尾时无法写入 sidecar（例如
遇到 `ENOSPC`），记录会保持 `recovery_pending`，腾出空间后可通过
`radio recordings recover` 完成恢复。

运行时监控的开销为每路活跃录音每 2 秒一次文件系统空间查询，CPU 与 I/O 占用极低。
它能显著降低写满磁盘的风险，但仍属于保护机制而非空间预留：其他进程或并发录音仍
可能在两次检查间隔或收尾阶段消耗掉剩余空间。
相关配置见[配置参考](configuration.zh-CN.md#录音配置)。

## 隐私与合规

录音只保存在本机。再分发录音前，请确认电台条款以及你所在地区适用于广播录制的规则。
