# 验证记录

## v0.17.0 发版与验证 · 2026-12-25

版本 `v0.17.0`（tag 指向 `d3b655e`，包含 `--no-ff` 合并提交 `493c1d1` 合入 `feat/live-subtitle-sync` 的延迟电台直播字幕同步、单路 FFmpeg 有界环形缓冲与暂停时移、15-tap FIR 降采样与 `<QI` 512 样本帧协议 VAD 累加、同连接延迟 ICY 曲名与降级、首帧静音 ACK 闸门与无死锁回收、冷启动模型加载提示及双语文档，以及顺手修复 Rust 1.101 Clippy `items_after_test_module` 的 `d3b655e`）。保持 Rust 1.89 MSRV 与 schema v11，默认维持直连直播（`subtitles.sync = "off"`）。

- **本地验证（`5813c8e` / `d3b655e`）**：
  - `cargo fmt --check`、`cargo clippy --all-targets --all-features --locked -- -D warnings`、`cargo +1.89.0 check --all-targets --all-features --locked`、`cargo audit`（367 个锁定依赖，0 漏洞 / 0 警告）、`uv run --no-project --python 3.12 python tests/speech_worker.py`（11/11，覆盖非整窗、随机分包、间断重置、单次 EOF 补尾）、`python3 -B -m unittest scripts/tests/ci_classify_test.py`（8/8）、`node --test scripts/tests/publish-npm.test.cjs`（6/6）全部通过。
  - `cargo package --list --locked`（90 个文件，确认不含 `npm/` 与内部文件）与 `cargo publish --dry-run --locked` 通过。
  - `setsid -w cargo test --all-targets --all-features --locked` 全部通过（覆盖正常延迟同步、暂停未溢出续播、暂停溢出换机与满管道无阻塞回收、预热 ASR 复用不重启、短包无漂移、冷启动模型加载文案、连接中快速切模式保留暂停意图、启动中切静音与 `file-loaded` 先于 ACK 组合竞态、失败 ACK 不泄音、多条 0 帧 ICY 探测降级与重连清旧曲名，以及 `tests/tui.rs` 11/11、`tests/skills_docs.rs` 4/4 等全量离线套件）。
- **CI 与 GitHub Release**：
  - 首次 `493c1d1` 的 [main CI 51707769056](https://github.com/hmgle/radio-cli/actions/runs/51707769056) 在 Rust 1.101 稳定版上检出既有 `src/config.rs` 中 `PodcastSettings` 位于 `mod tests` 之后的 `clippy::items_after_test_module`；提交 `d3b655e` 调整位置后重跑。
  - `d3b655e` 的 [main CI 51708647835](https://github.com/hmgle/radio-cli/actions/runs/51708647835) **8/8 全部通过**（`changes` 4s、`audit` 11s、`msrv` 23s、`benchmark` 55s、`musl` 2m7s、`test` 3m35s、`macOS` 首次等待 Apple Silicon runner 队列 15m 被取消后 `--failed` 重跑 11m50s 通过、`Verified release archives` 8s）。
  - 下载 `release-archives` 核对 `SHA256SUMS` 与三份 `BUILDINFO`（提交 `d3b655e`、tree `504893ac…`、三目标架构与 `Cargo.lock` SHA-256 `785c1006…`），确认无内部文件泄漏；打标 `v0.17.0`、上传草稿并重新下载逐字节复核 `SHA256SUMS` 一致后发布 [GitHub Release v0.17.0](https://github.com/hmgle/radio-cli/releases/tag/v0.17.0)（`2026-12-25T02:51:36Z`）。
- **注册表发布与冒烟**：
  - [crates.io 工作流 51712472132](https://github.com/hmgle/radio-cli/actions/runs/51712472132) 一次成功（1m7s）；公共索引确认 `radio-cli 0.17.0`（`yanked: false`、`rust_version: 1.89`）。
  - [npm 工作流 51712472084](https://github.com/hmgle/radio-cli/actions/runs/51712472084) 中 `linux-x64`（3m15s）与 `darwin-arm64`（7m1s）首轮成功，`darwin-x64` 因 `macos-15` runner 队列容量受限触发 15m 取消后 `--failed` 重跑成功（5m47s），随后 `wrapper`（10s）成功完成 **4/4**；等待 npm 后台处理完成后四个 npm 包（`@hmgle/radio-cli`、`linux-x64`、`darwin-x64`、`darwin-arm64`）均已公开可见 `0.17.0`。
  - 本地 Linux x64 隔离目录 `npm install @hmgle/radio-cli@0.17.0` 实测 `radio --version` 输出 `radio 0.17.0`，`radio --lang en doctor` 各项检查（`mpv`、`ffmpeg`、`ffprobe`、`recording_dir`、`recording_space`）全部 `OK`。

## v0.16.1 发版与验证 · 2026-12-22

版本 `v0.16.1`（tag 指向 `--no-ff` 合并提交 `2d5a1e9`，合入 `fix/asr-window-eof` 含准备提交 `ae87d8e`：修复 FFmpeg 9 下 HE-AACv2/AAC M4A 分窗转写短读与 45 秒误判 `complete` 污染缓存、统一播客 CLI/TUI/录音短读 EOF 探测与重试一致性、`windows_complete` 越界防护、journal `end_ms` 直接回放、`:v2` 过期 partial 隔离、配对文档补充显式重建说明，以及 `subtitles setup` 兼容旧版 `uv`）。保持 Rust 1.89 MSRV 与 schema v11。

- **本地验证（`f152292` / `ae87d8e`）**：
  - `cargo fmt --check`、`cargo clippy --all-targets --all-features --locked -- -D warnings`、`cargo +1.89.0 check --all-targets --all-features --locked`、`cargo audit`（367 个锁定依赖，0 漏洞 / 0 警告）、`cargo package --list --locked --allow-dirty`（89 个文件，确认不含 `npm/` 与内部文件）与 `cargo publish --dry-run --locked --allow-dirty` 全部通过。
  - 新增并验证 62s 48kHz AAC-LC M4A preroll 退让、短读探测/2ms 尾差/10s 重试、乱序已知覆盖矛盾拒绝、`observed_floor` 防重试倒退、旧 `:v2` 前污染 partial 写路径绕过、journal 最新 `end_ms`（含 `None`）回放、`windows_complete` 越界拒绝、播客完整缓存持久化 `end_ms`、TUI 晋升保护及 `uv` `--python-preference only-managed` 回退等离线回归测试。
  - `transcript::tests`（19/19）、`podcast::progressive::tests`（10/10）、`podcast::transcript::tests`（6/6）、`speech::chunks::tests`（5/5）、`speech::models::tests`（23/23）及前轮 `tests/cli.rs`（42/42）、`tests/podcast.rs`（47/47）、`tests/bug_history_properties.rs`（6/6）、`tests/formal_models.rs`（7/7）全部通过；非交互 PTY 差异交由 CI 验证。
- **CI 与 GitHub Release**：
  - `2d5a1e9` 的 [main CI 51000812325](https://github.com/hmgle/radio-cli/actions/runs/51000812325) **7/7 全部通过**（`msrv` 52s、`audit` 2m8s、`musl` 3m22s、`test` 6m54s、`macOS (aarch64-apple-darwin)` 8m22s、`macOS (x86_64-apple-darwin)` 首次等待 runner 分配 15m 被取消后 `--failed` 重跑 8m30s 通过、`Verified release archives` 8s）。
  - 下载 `release-archives` 核对 `SHA256SUMS` 与三份 `BUILDINFO`（提交 `2d5a1e9`、tree `dba1afad…`、目标架构与 `Cargo.lock` SHA-256 `422c066c…`），确认无内部文件泄漏；上传草稿并重新下载复核 `SHA256SUMS` 一致后发布 [GitHub Release v0.16.1](https://github.com/hmgle/radio-cli/releases/tag/v0.16.1)（`2026-12-22T07:59:15Z`）。
- **注册表发布与冒烟**：
  - [crates.io 工作流 51005629185](https://github.com/hmgle/radio-cli/actions/runs/51005629185) 成功（1m26s）；公共索引确认 `radio-cli 0.16.1`（`yanked: false`、`rust_version: 1.89`）。
  - [npm 工作流 51005629502](https://github.com/hmgle/radio-cli/actions/runs/51005629502) **4/4 一次全部成功**（`linux-x64` 3m21s、`darwin-arm64` 7m11s、`darwin-x64` 7m23s、`wrapper` 10s）；等待 CDN 传播后四个 npm 包（`@hmgle/radio-cli`、`linux-x64`、`darwin-x64`、`darwin-arm64`）均已公开可见 `0.16.1`。
  - 本地 Linux x64 隔离目录 `npm install @hmgle/radio-cli@0.16.1` 实测 `radio --version` 输出 `radio 0.16.1`，`radio --lang en doctor` 各项检查（`mpv`、`ffmpeg`、`ffprobe`、`recording_dir`、`recording_space`）全部 `OK`。

## v0.16.0 发版与验证 · 2026-12-22

版本 `v0.16.0`（tag 指向 `--no-ff` 合并提交 `de42e0a`，合入 `feat/agent-skills` 含准备提交 `71ee8ba` 与 `feat/recording-windowed-asr` 录音分段离线 ASR、三轮复核加固修复、官方三套 Agent Skills 及双语文档与离线契约测试）。保持 Rust 1.89 MSRV 与 schema v11。

- **本地验证（`71ee8ba`）**：
  - `cargo fmt --check`、`cargo clippy --all-targets --all-features --locked -- -D warnings`、`cargo +1.89.0 check --all-targets --all-features --locked`、`cargo audit`（367 个锁定依赖，0 漏洞 / 0 警告）、`bash -n scripts/package-release.sh`、`node --test scripts/tests/publish-npm.test.cjs`（6/6）、`uv run --no-project --python 3.12 python tests/speech_worker.py`（7/7）全部通过。
  - `setsid -w cargo test --all-targets --all-features --locked` 全部通过（含录音分段 ASR 窗口规划/EOF/换文件/损坏局部缓存/并发锁回归，以及 `tests/skills_docs.rs` 离线 CLI 契约、调度模板与文档锚点校验）。
  - `cargo package --list --locked --allow-dirty`（89 个文件，确认不含 `npm/` 与内部文件）与 `cargo publish --dry-run --locked --allow-dirty` 编译校验通过。
- **CI 与 GitHub Release**：
  - `de42e0a` 的 [main CI 50961982242](https://github.com/hmgle/radio-cli/actions/runs/50961982242) **7/7 一次全部通过**（`msrv` 54s、`audit` 2m32s、`musl` 2m43s、`test` 6m46s、`macOS (x86_64-apple-darwin)` 4m46s、`macOS (aarch64-apple-darwin)` 12m0s 及 `Verified release archives` 10s）。
  - 下载 `release-archives` 核对 `SHA256SUMS` 与三份 `BUILDINFO`（提交 `de42e0a`、tree `986ede5e…`、目标架构与 `Cargo.lock` SHA-256），确认三平台归档均包含 `skills/radio-cli-{recording,transcript,library}/SKILL.md` 及 `docs/agent-skills*.md` 且无内部文件泄漏；上传草稿并重新下载复核 `SHA256SUMS` 一致后发布 [GitHub Release v0.16.0](https://github.com/hmgle/radio-cli/releases/tag/v0.16.0)（`2026-12-22T03:37:33Z`）。
- **注册表发布与冒烟**：
  - [crates.io 工作流 50964754713](https://github.com/hmgle/radio-cli/actions/runs/50964754713) 成功（1m1s）；公共索引确认 `radio-cli 0.16.0`（`yanked: false`、`rust_version: 1.89`）。
  - [npm 工作流 50964754665](https://github.com/hmgle/radio-cli/actions/runs/50964754665) **4/4 一次全部成功**（`linux-x64` 2m34s、`darwin-arm64` 4m51s、`darwin-x64` 5m10s、`wrapper` 21s）；四个 npm 包（`@hmgle/radio-cli`、`linux-x64`、`darwin-x64`、`darwin-arm64`）均已公开可见 `0.16.0`。
  - 本地 Linux x64 隔离目录 `npm install @hmgle/radio-cli@0.16.0` 实测 `radio --version` 输出 `radio 0.16.0`，`radio --lang en recordings transcript --help` 包含 `"for the requested window"`，`radio doctor` 各项检查（`mpv`、`ffmpeg`、`ffprobe`、`recording_dir`、`recording_space`）全部 `OK`。

## v0.15.0 发版与验证 · 2026-12-19

版本 `v0.15.0`（tag 指向 `f87794d`，含 `#110` 非侵入并发录音/字幕查询/解耦离线 ASR、通过 `--no-ff` 合并提交 `f0a0108` 合入的 `#97`/`#98`/`#101` 全部 9 个历史提交、`serde_json 1.0.157` 与 `serde`/`serde_core`/`serde_derive 1.0.230` 安全更新，以及 `macos-15` 交叉编译 `x86_64-apple-darwin` 归档修复）。保持 Rust 1.89 MSRV 与 schema v11。

- **本地验证（`cab8d60`）**：`cargo fmt --check`、`cargo clippy --all-targets --all-features --locked -- -D warnings`、`cargo audit`（0 漏洞 / 0 警告）、`cargo publish --dry-run --locked --allow-dirty` 及 `setsid -w cargo test --all-targets --all-features --locked` 全部通过；另 `f87794d` 通过 `bash -n scripts/package-release.sh`、工作流 YAML 校验、`release_script_pins_english_generated_files` 及 `bug_history_properties`（6/6）；`44f7fff` 通过 `node --test scripts/tests/publish-npm.test.cjs`（6/6）。
- **CI 过程与修复**：
  - `a50a64a` 原 `main` CI [50316625158](https://github.com/hmgle/radio-cli/actions/runs/50316625158) 因 `serde_json 1.0.154` 三项公告（`RUSTSEC-2026-0649`/`0650`/`0659`）与 Homebrew Intel macOS（Tier 3）`gobject-introspection` 源码构建失败。
  - `cab8d60` 的 `main` CI [50439212198](https://github.com/hmgle/radio-cli/actions/runs/50439212198) 在 5/6 通过后，`macos-15-intel` 再次卡在 `brew install` 超过 21 分钟，遂取消并改为在 `macos-15`（Apple Silicon）上交叉编译 `x86_64-apple-darwin`（`f87794d`）。
  - `f87794d` 的 [main CI 50441347898](https://github.com/hmgle/radio-cli/actions/runs/50441347898) **7/7 全部通过**（`msrv`、`audit`、`musl`、`test`、`macOS (aarch64-apple-darwin)`、`macOS (x86_64-apple-darwin)` 7m13s 及 `Verified release archives`）。
  - 三平台归档与 `SHA256SUMS` / `BUILDINFO`（提交 `f87794d`、tree `a49b14df…`、目标架构与 `Cargo.lock` 摘要）校验一致；上传草稿后再次核对 SHA-256 并发布 [GitHub Release v0.15.0](https://github.com/hmgle/radio-cli/releases/tag/v0.15.0)（`2026-12-19T04:21:03Z`）。
- **注册表发布与冒烟**：
  - [crates.io 工作流 50442749425](https://github.com/hmgle/radio-cli/actions/runs/50442749425) 成功；公共索引确认 `radio-cli 0.15.0`（`yanked: false`、`rust_version: 1.89`）。
  - 首次 [npm 工作流 50442749382](https://github.com/hmgle/radio-cli/actions/runs/50442749382) 中 `linux-x64` 与 `darwin-arm64` 发布成功，`darwin-x64` 因跨架构 `npm install` 触发 `EBADPLATFORM` 失败；提交 `44f7fff` 为跨架构验证增加 `--force` 并支持 `workflow_dispatch -f tag=vX.Y.Z` 检出既有 tag 补发，补发运行 [50443472447](https://github.com/hmgle/radio-cli/actions/runs/50443472447) **4/4 全部成功**（`main` CI [50443466928](https://github.com/hmgle/radio-cli/actions/runs/50443466928) 亦通过）。
  - 四个 npm 包（`@hmgle/radio-cli`、`linux-x64`、`darwin-x64`、`darwin-arm64`）均已公开可见 `0.15.0`；本地 Linux x64 隔离目录 `npm install` 实测 `radio --version` 输出 `radio 0.15.0`，`radio doctor` 各项检查全部 `OK`。
- **Issue 同步**：已核实并关闭 `#99`、`#100`（此前已在 `main` 修复），并在 `v0.15.0` 发布后关闭 `#97`、`#98`、`#101`。

## v0.14.1 发版与本地复核 · 2026-12-18

版本 `v0.14.1`（合并提交 `b1222b3`，2026-12-06 10:02 UTC 发布，保持 Rust 1.89 MSRV 与 schema v11，打开数据库时幂等补建 `station_votes`、`station_custom`、`station_country_sort`、`recording_unfinished`、`podcast_continue` 五个索引）。发版时 [main CI](https://github.com/hmgle/radio-cli/actions/runs/47633304350)（含 Linux `test`、`msrv`、`audit`、`musl`、Intel/Apple Silicon `macOS` 与 `Verified release archives`）、[crates.io 工作流](https://github.com/hmgle/radio-cli/actions/runs/47636310012) 及 [npm 工作流](https://github.com/hmgle/radio-cli/actions/runs/47636309935) 均已通过。[GitHub Release](https://github.com/hmgle/radio-cli/releases/tag/v0.14.1)

2026-12-18 在本地 Linux（Rust 1.100.0、Rust 1.89.0、mpv 0.40.0、FFmpeg 7.1.5）基于 `b1222b3` 复测：

- `cargo fmt --check`、`cargo clippy --all-targets --all-features --locked -- -D warnings`、`cargo +1.89.0 check --all-targets --all-features --locked` 通过。
- 在无外层 `80×24` 控制终端干扰的会话（`setsid -w`）下运行 `cargo test --all-targets --all-features --locked`，共 718 项通过、0 项失败、11 项默认忽略（lib 528、CLI 38、directory 10、media 40、podcast 47、storage 31、TUI 11、`bug_history_properties` 6、`formal_models` 7；另 `lib` 2、`storage` 1、`catalog_perf` 6、`perf_benchmarks` 2 默认忽略）。此前在附带 `80×24` `/dev/tty` 的命令会话中直接运行时，`tests/tui.rs` 有 5 项依赖 `120×60`/`120×30` 布局或 `SIGWINCH` 尺寸变化的真实终端用例因读取父终端尺寸而超时。
- `uv run --no-project --python 3.12 python tests/speech_worker.py` 的 7 项 Python 测试通过；`node --test scripts/tests/publish-npm.test.cjs` 的 6 项 npm 发布脚本测试通过；`uv run --with z3-solver python3 scripts/verify_invariants.py` 的 19 条 Z3 SMT 形式化证明全部验证通过（UNSAT）。
- 本轮未在本地重新执行 release 基准（`catalog_perf` / `perf_benchmarks`）与真实语音模型转录；`2026-12-18` 的 `cargo audit` 报告 3 项新增依赖公告及 `serde_core`/`serde_derive 1.0.229` yanked 警告（发版日 `2026-12-06` 的 CI `audit` 作业通过）。

## v0.14.0 发版验证 · 2026-12-02

候选版本使用 Rust 1.89 和 schema v11。`42af534` 在本地默认并发的全目标全特性测试中 688 项通过，9 项默认忽略。严格 Clippy、格式检查、MSRV 检查、依赖审计、7 项语音工作进程测试、6 项 npm 发布脚本测试和锁定依赖的 crate 发布演练均通过。检查过 crate 内的 86 个文件。

定位了上一轮偶发的播放偏好测试超时。对测试订阅的 HTTPS 请求使用延迟七秒的本地代理，捕获到对 `example.test` 的 CONNECT，并复现了重启前等待锁释放超过三秒。仅在该用例关闭自动刷新后，同样的代理记录到零个请求，原有的播放、持久化及重启断言均通过。

PR 首轮在 Intel macOS 上记录到设备失败后多一次加载。提交 `095a72d` 先采样子进程状态再读 IPC，先派发 mpv 已写入的设备错误，并增加覆盖读缓冲边界的测试。下一轮两种 macOS 架构上的播放器单元测试均通过。两种架构又同时在 TUI 跳转和 zsh Tab 补全夹具处失败，前者等待期间没有消费终端输出，后者在交互 shell 完成初始化前发送了设置命令。提交 `9c383df` 和 `42af534` 修复了这两处测试同步，保留原交互断言。

[PR #108](https://github.com/hmgle/radio-cli/pull/108) 在候选提交 `42af534` 通过全部检查，以 `--no-ff` 合并为 `539cca7`，第一父提交为 `40fc5a9`。PR 和 main 各出现一次 GitHub 托管 Apple Silicon runner 容量不足，作业尚未开始就被取消；单独重跑后均通过。[候选 CI](https://github.com/hmgle/radio-cli/actions/runs/46855980199) · [main CI](https://github.com/hmgle/radio-cli/actions/runs/46861702050)

2026-12-02 11:02 UTC 发布 v0.14.0。Linux musl x86_64、macOS Intel 及 Apple Silicon 三个归档均取自 main CI。已在下载 CI 产物和从 GitHub 草稿重新下载两个阶段核对 SHA-256、提交、源码树、目标平台及 Cargo.lock 哈希。发布标签指向 `539cca7`。[GitHub Release](https://github.com/hmgle/radio-cli/releases/tag/v0.14.0)

crates.io 索引确认 `0.14.0` 可用。四个 npm 包均可从公共注册表查询。用独立目录从注册表安装主包后，Linux x64 实测 `radio --version` 输出 `radio 0.14.0`，`radio doctor` 的 mpv、ffmpeg、ffprobe、录音目录和剩余空间检查全部通过。[crates.io 工作流](https://github.com/hmgle/radio-cli/actions/runs/46867231234) · [npm 工作流](https://github.com/hmgle/radio-cli/actions/runs/46867231321)

## 暂存登记回滚与下载权限 · 2026-12-02

- 在 `8438c4c` 上让 SQLite 触发器拒绝登记暂存文件身份，连续启动三个 CLI 进程执行 `podcast downloads resume`，磁盘暂存目录数依次为 1、2、3。解除故障，成功下载并显式移除后仍有 3 个。对 `b9f1f7f` 运行同一流程，数目为 1、1、1，下载及移除后为 0；下载内容与本地 HTTP 音频逐字节一致，故障期间每个暂存目录权限均为 0700。
- 重复上述 CLI 流程并注入 `fsetxattr=EOPNOTSUPP`，清理结果相同。另复测发布后完成状态写入失败的无扩展属性场景，恢复前后合计一次媒体请求、一次 ffprobe，最终只保留同一路径的一份音频。
- Rust 回归分别在登记语句和提交时触发回滚（后者使用延迟外键），验证持续故障期间直接移除以及解除故障后恢复下载。另模拟登记提交后、清空预留 UUID 前进程退出，确认续传偏移为零，实际 16 字节媒体则按 16 字节续传；等长的外来文件可保留。
- 实际 CLI 下载相同音频，`umask 022` 时 `40fc5a9` 的成品为 0644，`8438c4c` 为 0600。修复后分别以 022、027、077 启动独立的 CLI 子进程，得到 0644、0640、0600。
- 验证范围 `8438c4c..b9f1f7f`。Linux 全目标全特性以 4 个测试线程重跑，687 项通过、0 项失败，默认忽略 9 项。首次默认并发运行时，既有的播放引擎偏好测试在等候后台线程释放锁时超过 3 秒，单独复跑与全量重跑均通过。格式、严格 Clippy 和 Rust 1.89.0 全目标全特性锁定依赖检查通过。本轮仅在 Linux 上运行。

## 公共同名部分文件与切换下载目录 · 2026-12-02

- 在 `14048d5` 上预置 `<episode>.part`，本地 HTTP 服务在收到媒体请求时发现文件已消失，再写回同名文件后执行 CLI 移除也会删除它。修复后用同一 CLI 脚本依次执行 404 下载、移除、成功恢复、再移除，外部文件内容始终一致。独立回归还通过截断的本地 HTTP 响应生成真实托管部分文件，确认显式移除能回收它及私有目录，并保留公开路径上的文件。
- 用已验证音频和数据库中的 UUID 构造进程终止在移入 `.radio-remove-*` 后的磁盘状态，更改配置并用单独的 CLI 进程执行 `podcast downloads resume`。原版下载到新目录后留下旧隐藏目录；修复版先清理旧隐藏目录，再发布到新目录。另用两个不同的外部文件占用暂存位置与原名，确认首次恢复保留两份文件和数据库原路径、UUID，腾出原名后再次执行同一命令可以完成。
- 已复测正常范围续传、HTTP 拒绝续传后的重新下载、暂停、过期的媒体信息、写入新验证器后遭 SIGKILL，以及发布成功、数据库写入失败后的无扩展属性恢复。在实际 CLI 注入 `EOPNOTSUPP` 与数据库完成记录失败时，恢复前后合计一次媒体请求、一次 ffprobe、一份最终音频。
- 在 Linux 上还用 `strace` 延迟私有目录内的 unlink，在已确认音频移入后对 CLI 发送 SIGKILL。确认数据库仍保留旧身份、原音频位于隐藏目录，随后切换目录并恢复，旧暂存被清除且新目录音频可读。
- 验证范围 `14048d5..8438c4c`。Linux 全目标全特性测试最终 683 项通过、0 项失败、默认忽略 9 项。首次全量运行有一项既有的引擎偏好后台写入测试超过 3 秒期限，单独复跑及全量重跑均通过。格式、严格 Clippy、Rust 1.89.0 锁定依赖检查通过。本轮未运行 macOS 原生测试。

## 删除期间文件替换与无扩展属性的发布恢复 · 2026-12-02

- 从 `f58bd28` 的实现确认，手动移除和重新下载清理过期音频时都在验证后对公开路径调用 unlink。修复后的确定性测试在初查与移动之间换入另一个文件，逐字节检查了被换入文件和原下载。另一用例从移动已完成、进程已退出的磁盘状态开始；原名被第二个文件占用时报错并提供保留位置，两个文件都完整。腾出原名后重试，暂存文件恢复原名。
- 实际 CLI 使用本地 HTTP 服务、隔离数据目录、让 `fsetxattr` 返回 `EOPNOTSUPP` 的系统调用故障注入，以及拒绝写入 `complete` 状态的 SQLite 触发器。旧版本的整个下载和恢复过程发出两次媒体请求，落盘两份音频。修复后恢复至首次发布的同一路径，整个过程仅一次媒体请求、一次 ffprobe，目录内仅一份最终音频。
- Rust 回归重新打开数据库，并将 ffprobe 配置成不存在的路径。只存在最终文件、部分文件与最终文件为同一 inode 两种情况都能恢复。在保持长度的情况下改写音频后，恢复会另行下载，首次发布路径上的改动字节保留。另验证了显式移除无标记下载时仍保留原音频。
- 另用实际 CLI 从“已移走已验证音频、原名已有替代文件”的中断状态运行手动移除和过期重下，逐字节核对公开路径上的替代文件。两处各有一个外部文件时，原名与暂存名都可读，腾出原名后重试可恢复。验证范围为 `f58bd28..14048d5`。
- Linux 全目标、全特性锁定依赖测试 681 项通过、0 项失败，默认忽略 9 项。格式、严格 Clippy 和 Rust 1.89.0 全目标全特性检查通过。文件归属与删除模块通过 Darwin arm64 类型检查，本轮没有在 macOS 主机运行。

## 下载文件归属与升级 · 2026-12-02

验证范围为 `d67f72e..f58bd28`。旧版和修复版均在本地构建，HTTP 订阅、音频和 SQLite 数据都在隔离目录中创建。

- 在 ext4 上下载一段 8,403 字节的音频，删除后首次重建同名文件即得到原 inode。将替代文件做成同样的 8,403 字节但写入不同内容。`d67f72e` 的 CLI 会误删，修复版的 `podcast downloads remove` 分别保留了 8,403 字节和 23 字节的替代文件，两次均逐字节核对。自动化用例还在分配器未自然复用 inode 时模拟相同的已存设备号和 inode，保留原下载标记，以便在 tmpfs 和 macOS 的测试运行中覆盖相同条件。
- 用 `40fc5a9` 的 CLI 下载一集，再换到审查分支刷新同一集的时长（1 秒改为 2 秒）。旧库没有下载身份记录。`d67f72e` 的直接下载及移除后恢复均报目标已存在；修复后两条入口都保留旧文件，新的音频能重复复用并单独移除。回归夹具保留旧版实际写出的 MP3 和下载 JSON，并在测试中绑定本地 HTTP 地址、单集 ID 与文件路径。
- 用触发器令新路径发布后的数据库完成记录失败，确认新音频已落盘；禁止再次运行 ffprobe 后重试仍能恢复完成状态。清理用例也验证了自动清理只移除已标记的新路径，原文件继续存在。
- Linux 上用 `strace` 让 `fsetxattr` 返回 `EOPNOTSUPP`。下载与复用成功，显式移除保留无标记音频，再次恢复会使用独立路径。macOS 归属模块通过 Darwin arm64 类型检查，本轮未在 macOS 主机运行。
- 本轮 Linux 全目标、全特性锁定依赖测试 678 项通过、0 项失败，默认忽略 9 项。格式、严格 Clippy 和 Rust 1.89.0 的全目标全特性检查通过。

## 36 个提交的后续复核 · 2026-12-02

验证范围为 `8a31e1d..d67f72e`。先在 `8a31e1d` 上运行回归，分别观察到下载移除后的文件缺失、OPML 的命名用户授权改变、目录回滚后读取到旧报告。修复后在本地 Linux 复测：

- 下载使用本地 HTTP 404，并在下载前写入同名 `.audio`。连续两次移除均保留原内容。正常下载可删除，之后新放入的同名文件也经得住重复移除。自动清理用例同时检查旧版未验证文件及其资料库记录。
- OPML 覆盖用例比较 Linux POSIX 访问 ACL 的完整值及权限位。源文件的命名用户与目标目录默认 ACL 的命名用户不同；再次用普通权限文件覆盖时，额外的继承授权也被清除。部分写入失败仍保留原内容和符号链接，成功写入后也保留文件原有的特殊权限位。macOS 的 ACL 复制模块通过 Darwin arm64 目标类型检查，原生 `chmod +a` 回归需在 macOS 运行。
- SQLite 夹具分别在发布写入时触发 `ABORT`、`ROLLBACK`，以及在 `COMMIT` 时触发延迟外键错误。三种情况下上次成功时间与活动目录都保留，存储的失败报告包含本次服务器、计数及原始错误。另用两个连接确认延迟补写不会覆盖另一同步留下的较新报告。
- 使用编译出的 `radio`、隔离的数据目录和本地 HTTP 服务，再次执行 `podcast download`、两次 `podcast downloads remove`、`podcast export --overwrite` 和注入触发器后的 `sync`。分别检查磁盘字节、`getfacl -cn` 输出以及 SQLite 中的活动电台、上次成功时间和失败报告。
- Linux 上全目标、全特性锁定依赖测试 676 项通过、0 项失败，默认忽略 9 项。其中目录基准单独以 release 模式运行通过，50,000 台搜索 P95 为 23.63 毫秒。格式、严格 Clippy 和 Rust 1.89.0 的全目标、全特性检查通过。

## 全项目复查 · 2026-12-02

验证范围为 `4895ee0..8a31e1d`（后续经 [PR #108](https://github.com/hmgle/radio-cli/pull/108) 合并入 main）。

- 下载发布测试使用本地 HTTP 音频与可控的 ffprobe 替身。在探测期间暂停、在发布前创建冲突目标、在发布后拒绝数据库完成记录，分别验证部分文件保留、原有目标不被覆盖、重启后无需再次探测便可恢复。额外覆盖已完成下载的暂停和取消，以及失败下载清理时保留外部创建的同名文件。
- 子进程测试让 shell 派生一个继承输出的后代后退出，分别验证媒体命令按 150 毫秒预算返回超时，以及桌面启动器允许后代继续运行。实际 CLI 用 7 秒后台休眠的启动器替身复测，耗时 0.069 秒，首轮复现为 7.03 秒。
- OPML 导出注入部分写入后失败并检查旧文件、有效符号链接和权限位。渐进字幕写入乱序窗口、静音窗口并截断最后一条追加记录，重开后只重算未完成窗口。日期输出测试覆盖 1970 年之前、整秒、三位、六位及九位小数的历史精度。
- 大库夹具包含 1 个订阅、10,000 集、50,000 条历史和 10,000 个缺失的已完成音频路径。本地调试构建的真实 CLI 连续运行 5 次取中位数，普通 100 项页面由 252.62 降至 113.95 毫秒；带 `--downloaded` 的同页由 835.25 降至 665.95 毫秒。该筛选返回 0 项。用 `strace` 数目标路径的文件系统检查，普通页 100 次，下载筛选为核实总数检查全部 10,000 个路径。此数据不代表真实磁盘或网络存储的延迟。
- 对同一夹具重放空闲下载扫描 SQL，用 SQLite trace 记录到原流程 30,001 条 SELECT，新流程 1 条，均返回零个可调度或清理项目。计数仅覆盖下载扫描，订阅刷新另行取数。实际 Rust 回归还验证了待下载、已播完且允许清理、加入队列及未知状态。
- 在优化构建中另外运行了两个默认忽略的性能用例。50,000 台目录搜索 P95 为 71.16 毫秒，200,000 台目录性能矩阵通过；从 schema v2 升至 v11 用时 6.31 秒，迁移后包括自定义电台在内共 200,001 台。
- 本地安装了 mpv、FFmpeg、ffprobe。Linux 全目标、全特性 Rust 测试 672 项通过，0 项失败，默认忽略 9 项；上面的两个 release 基准另行通过。其他检查包括严格 Clippy、格式、Rust 1.89.0 全目标全特性锁定依赖检查、7 个 Python 和 6 个 Node 用例。`cargo audit` 扫描 367 个锁定依赖，未报告告警。macOS、musl 发布归档和真实语音模型未在本轮执行。

## Session writer contention review — 2026-11-01

- 复核报告提供的 20 万电台首次发布测量为 stage 2212.64 ms、publish 7516.42 ms，
  相同数据重复发布约 1.7 秒。本次在本地 Linux、Release 构建、隔离临时目录复跑
  `cargo test --release --locked --test catalog_perf unchanged_catalog_publication_cost -- --ignored --nocapture`：
  首次 stage 1487.93 ms、publish 6362.19 ms；三次不变数据发布分别为 2219.81、
  2203.13、2197.69 ms。均使用确定性的 20 万条本地合成电台，无公共网络请求。
- 上述 publish 是 `finish_sync()` 的总墙钟时间，包含提交后的搜索统计与优化维护，
  并非精确的单个 IMMEDIATE 事务持锁时长；夹具未提供地理坐标，也不涉及地理迁移
  回填。这些测量不能直接证明整个耗时都持有写锁，也不是最坏硬件上的时长上限。
- 会话写线程的运行期连续竞争预算从 5 秒提高到 30 秒，为大目录发布和较慢存储
  留出余量，同时仍使无法解除的外部锁最终报错。退出改用独立清理期限，不被此前
  已消耗的运行期预算截断。新增回归使用实际默认预算和 8 秒 IMMEDIATE 锁，确认
  释放后可保存最新偏好及播放历史；短预算测试覆盖退出期限与运行期限的独立性。
- 注入普通 panic 和持有 pending 互斥锁时的 panic，确认 `poll()` 报告一次失败、
  `finished` 同时可见、后续偏好与历史入队被拒绝，`finish()` 返回错误。持锁 panic
  引发的 mutex poison 也能恢复访问并发布终态，不使清理等待耗尽退出预算。
- 本次最终 Linux 全目标、全特性 Rust 测试为 449 passed、0 failed、9 ignored
  （lib 336、CLI 31、directory 8、media 36、storage 30、TUI 8）；Python 5 项通过。
- `cargo fmt --check`、严格 all-target/all-feature Clippy、Rust 1.88.0 全目标全特性
  `cargo check --locked` 均通过。本节记录本地验证，不代表已运行远端或其他平台 CI。

## Unreleased review follow-up — 2026-11-01

该次验证使用的实现迁移至 schema v8：v7 引入相关内容版本表与 12 个触发器，v8 引入录音
开始时间排序索引。本节及下文的 v5、v6、v8 版本号属于注明日期的历史快照。

- Linux `cargo test --all-targets --all-features --locked`：444 passed，零失败
  （lib 331、CLI 31、directory 8、media 36、storage 30、TUI 8）；9 个 ignored
  测试不计入此数量。真实媒体和终端测试使用隔离目录及本地夹具。
- `cargo fmt --check`、严格 all-target/all-feature Clippy、Rust 1.88 全目标检查
  均通过；`uv run --no-project --python 3.12 python tests/speech_worker.py`
  的 5 项 Python 测试通过。
- 显式 Release `storage::catalog_benchmark` 通过：5 万条合成电台混合查询 P95
  为 25.39 ms，低于 100 ms 门槛。这是当前环境的一次观测，不是比较性提速结论。
- 锁竞争回归让每次电台更新、收藏切换、备用地址更新、自定义电台删除和录音索引
  保存都遇到 100 ms 的外部写事务。普通连接保留 5 秒等待，各操作成功；另有测试
  确认锁持有期间音量、来源偏好和历史通过后台队列提交，媒体控制在 250 ms 内返回。
- 注入偏好写入失败，验证 `shutdown()` 继续处理录音收尾并清空持久化句柄；缩短
  测试退出预算后持续占用写锁，验证刷盘报错、录音任务取消，锁释放后不再出现晚到
  写入。写线程错误与 finished 原子发布，观察到错误后无法继续入队。
- 外部 crate 测试通过 `Engine` 完成添加、编辑、备用地址、收藏、删除，以及目录
  bootstrap、同步、带策略同步、刷新与点击上报；全程不取得可变 `Session`。
- 缓存和快照测试统一使用生产的 `list_revision()`，覆盖外部提交、事务回滚与偏好
  更新隔离；旧 `revision()` 保留为连接活动诊断 API。
- crate 文件清单包含 CHANGELOG 和新增代码模块，不包含 npm 文件。以上为本地
  Linux 验证，不代表已运行远端或其他平台 CI。

## 0.8.0 release candidate — 2026-10-22

- Linux all-target/all-feature tests: 345 passed, zero failures (lib 245, cli 29,
  media 34, storage 24, tui 7, directory 6); storage 与 catalog_perf 的 3 个
  ignored 基准不计入。格式化与严格 all-target/all-feature Clippy 在锁定依赖下通过。
  注意：`tests/cli.rs` 的辅助函数只隔离 `--data-dir`，不断开默认配置路径，因此本机
  `~/.config/radio-cli/config.toml` 设 `language = "zh-CN"` 时，两条断言英文文案的
  CLI 用例会失败。本次运行将 `XDG_CONFIG_HOME` 指向空目录（与 CI 无用户配置的条件
  一致）后全部通过。
- The explicit release benchmark passes with 50,000 synthetic stations and
  search P95 30.18 ms, below the 100 ms budget. This is one local observation,
  not a comparative performance claim.
- `bash -n scripts/package-release.sh` passes and `radio --version` reports
  `radio 0.8.0`. Linux x86_64 musl packaging passes architecture and
  static-linkage checks plus version and doctor smoke checks from the extracted
  archive; the archive carries nonempty guides, English completions, the manual
  and `BUILDINFO`, and `SHA256SUMS` covers the produced tarball.
- Release GitHub CI gates all pass for this candidate (run 39814611849 on
  `main`): Linux tests, Rust 1.88 MSRV, RustSec audit, x86_64 musl packaging,
  native macOS Apple Silicon and Intel clippy/tests/packaging, and the verified
  release-archives job. The Intel macOS job first failed on two real-mpv tests
  (`live_stream_reconnects_across_outages_without_duplicate_history`,
  `engine_uses_explicit_backup_without_merging_names`) with 10-second startup
  timeouts; the same tests pass on Linux, on Apple Silicon and locally, and the
  re-run of that job passed, so it is runner timing flakiness rather than a
  regression. Published archives come from the CI artifact and were verified
  against `SHA256SUMS`. Native package checks do not imply Developer ID
  signing, notarization or physical listening.

验证日期：2026-10-22。环境：Debian Linux x86_64，内核 6.12.113+deb13-amd64，
Intel Core i5-8365U（8 个逻辑 CPU），Rust 1.97.1、FFmpeg 7.1.5、mpv 0.40.0。

## 0.7.0 release candidate — 2026-10-21

- Linux all-target/all-feature tests: 234 passed, zero failures; the separate
  catalog benchmark and the 200,000-station performance matrix are excluded from
  that count. Formatting and strict all-target/all-feature Clippy pass with the
  locked dependencies.
- The explicit release benchmark passes with 50,000 synthetic stations and
  search P95 26.92 ms, below the 100 ms budget. This is one local observation,
  not a comparative performance claim.
- Catalog reads move to a persistent reader connection on a dedicated thread, so
  slow searches no longer delay media controls. Requests coalesce, stale
  generations are discarded, exact totals are cached across pages, and queries
  are interrupted during shutdown. A regression test drives a blocked reader
  while a volume command still completes.
- Substring search uses FTS5 trigram candidates chosen from cached per-trigram
  document frequencies, with the exact literal re-checked by `instr`. Queries
  shorter than three characters, queries whose rarest sampled trigram is too
  common, and special characters fall back to scan paths, so Chinese territory
  matching and existing sorting and pagination behavior are unchanged. A
  differential check against brute-force `instr` over 720 filter combinations
  found no row-set, ordering or total differences.
- Distinct facets are cached during publication and maintained incrementally,
  removing catalog-wide token splitting from interactive queries. Normalized
  stream URLs are indexed, so duplicate detection no longer decodes every
  station JSON blob. Station location counts preceding indexed sort ranges
  instead of ranking the whole filtered set.
- Search-planning statistics are collected after catalog publication in a read
  snapshot, then replaced in a short transaction, so advisory maintenance never
  holds the main write lock and cannot fail an already published catalog.
- Existing databases migrate atomically to schema v5 on first open, building
  search indexes and facet caches without requiring a catalog sync. The
  deterministic 200,000-station fixture occupies about 243 MiB with schema v5
  (about 144 MiB for the equivalent v2 fixture) and its first-open v2-to-v5
  migration took about 5.3 seconds locally. Older binaries cannot open the
  upgraded database.
- `bash -n scripts/package-release.sh` passes and `radio --version` reports
  `radio 0.7.0`. Linux x86_64 musl packaging passes architecture and
  static-linkage checks plus version and doctor smoke checks from the extracted
  archive; the archive carries nonempty guides, English completions, the manual
  and `BUILDINFO`, and `SHA256SUMS` covers the produced tarball.
- Release archives still require the final GitHub CI gates for Linux, native
  macOS Apple Silicon and Intel, Rust 1.88 and RustSec auditing, plus the musl
  packaging and extracted-archive smoke checks. Those jobs were not run for this
  candidate. Native package checks do not imply Developer ID signing,
  notarization or physical listening.

验证日期：2026-10-21。环境：Debian Linux x86_64，内核 6.12.113+deb13-amd64，
Intel Core i5-8365U（8 个逻辑 CPU），Rust 1.97.1。

## 0.6.1 release candidate — 2026-10-20

- Linux all-target/all-feature tests: 215 passed, zero failures; the separate
  catalog benchmark is excluded from that count. Formatting and strict
  all-target/all-feature Clippy pass with the locked dependencies.
- The explicit release benchmark passes with 50,000 synthetic stations and
  search P95 28.64 ms, below the 100 ms budget. This is one local observation,
  not a comparative performance claim.
- Chinese territory localization covers display, filtering, search and JSON
  compatibility. Details, the filter popup and its candidates render CLDR names
  while storage, `--json`/`--json-v2` output and `--country` keep upstream codes;
  a cross-language CLI test asserts both catalogs stay byte-identical.
- Search resolves Chinese names to territory codes at query time, so existing
  catalogs need no resync or migration. Two-character queries match territory
  names as substrings; single-character queries match station text only, since
  one character is shared by too many territories (`岛` appears in 32 names).
  Missing and unrecognized codes fall back to the upstream catalog name, then
  the code, then unknown, so no catalog metadata is dropped from details.
- The catalog source notice follows the active interface language; the English
  translation is covered by a test that also asserts the Chinese text is absent
  from the English panel.
- Existing 80×24, 100×24 and 160×48 layout snapshots were reviewed and needed no
  change: every snapshot station uses a recognized code and keeps its CLDR name.
- `bash -n scripts/package-release.sh` passes and `radio --version` reports
  `radio 0.6.1`.
- Release archives still require the final GitHub CI gates for Linux, native
  macOS Apple Silicon and Intel, Rust 1.88 and RustSec auditing, plus the musl
  packaging and extracted-archive smoke checks. Those jobs were not run for this
  candidate. Native package checks do not imply Developer ID signing, notarization
  or physical listening.

验证日期：2026-10-20。环境：Debian Linux x86_64，内核 6.12.113+deb13-amd64，
Intel Core i5-8365U（8 个逻辑 CPU），Rust 1.97.1。

## 0.6.0 release candidate — 2026-10-20

- Linux all-target/all-feature tests: 209 passed, zero failures; the separate
  catalog benchmark is excluded from that count. Formatting, strict Clippy and
  Rust 1.88 checks pass with the locked dependencies.
- A native Apple Silicon macOS run passes 207 tests with zero failures, including
  pseudo-terminal cases; two Linux-only CLI cases are excluded. HTTP fixtures
  explicitly clear inherited nonblocking mode on accepted sockets so Darwin
  tests actually wait for cancellation and connection handoffs.
- The explicit release benchmark passes with 50,000 synthetic stations and
  search P95 33.57 ms, below the 100 ms budget. This is one local observation,
  not a comparative performance claim.
- Artwork coverage uses local HTTP/ICY fixtures for JPEG/PNG validation,
  download/decode limits, persistent cache reuse, URL changes, cancellation,
  track association and the two-upstream-audio-connection budget. Layout tests
  cover placement below details, centering, monochrome/small-screen fallbacks,
  and graphics passing through the terminal writer. Startup regressions cover
  early input, delayed replies, Escape and unknown control reports.
- Linux x86_64 musl packaging passes architecture/static-linkage checks and
  version/doctor smoke checks from the extracted archive. The archive includes
  nonempty guides, English completions, the manual and `BUILDINFO`.
- Release archives require the final GitHub CI gates for Linux, native macOS
  Apple Silicon and Intel, Rust 1.88 and RustSec auditing. CI collects all three
  archives with combined checksums only after those gates pass. Native package
  checks do not imply Developer ID signing, notarization or physical listening.

## 0.5.0 release candidate — 2026-10-20

- Linux all-target/all-feature tests: 171 passed, zero failures; the separate
  catalog benchmark is excluded from that count. Real mpv, FFmpeg/ffprobe, and
  pseudo-terminal tests use isolated data and local HTTP/ICY/HLS fixtures.
- Formatting, strict all-target/all-feature Clippy, and Rust 1.88 checks pass.
- The explicit release benchmark passes with 50,000 synthetic stations and
  search P95 50.04 ms, below its 100 ms absolute budget. This is a single local
  observation, not evidence of a comparative performance improvement.
- Local tools: Rust 1.97.1, mpv 0.40.0, FFmpeg/ffprobe 7.1.5 on Linux x86_64.
- Device-failure regressions cover synchronous and background playback, an
  immediately exiting mpv, preserved JSON v2 error codes/parameters, and a
  catalog station with backups: one loadfile, zero directory requests, no
  reconnect or random fallback. Background missing dependencies retain their
  original domain code. Real mpv covers valid and invalid output devices.
- Normalization tests cover real ICY titles, volume, and mute; concurrent starts
  share one capability probe, and separate executable paths keep separate
  cached results. Missing filters fail before playback; recording stays stream copy.
- TUI tests preserve border single clicks and constrain double-click playback.
  Selection-only restoration handles paging and missing targets once; the worker
  receives the same initial filter even if preferences change before it starts.
  Existing 80×24, 100×24, and 160×48 layout snapshots remain unchanged.
- Real terminal tests audition a URL without saving it and double-click a
  station to play. Recording tests freeze the starting title before synchronous
  or background probing, preserve filenames and metadata through finalization,
  and cover Unicode byte budgets and older records without a track field.
- These are Linux observations. The release gate also requires the GitHub CI
  jobs for Linux, macOS, Rust 1.88, x86_64 musl packaging, and RustSec auditing.
  Physical speaker listening is not part of automated validation.

验证日期：2026-10-17。环境：Debian Linux x86_64，内核 6.12.85，Intel Core i5-8365U（8 个逻辑 CPU），Rust 1.97.1、FFmpeg 7.1.3、mpv 0.40.0。release 构建开启 thin LTO，二进制约 7.61 MiB。

## 功能与工程检查

- `cargo fmt --check`、`cargo clippy --all-targets --locked -- -D warnings`。
- 27 项功能测试通过；另显式运行并通过五万条目录的性能测试。
- 自动测试覆盖目录分页与原子回滚、无效上游条目、中文与字面搜索、组合筛选、收藏保留、全目录随机抽样、CLI JSON 和配置错误。
- 实际 FFmpeg 验证 MP3、AAC、Vorbis、Opus 流拷贝及 HLS AAC；验证文件编码、时长、JSON 元数据、失败文件保留、提前 EOF 和中断恢复。磁盘写入错误使用失败后端模拟，未向真实文件系统灌满数据。
- 实际 mpv 使用 `--ao=null` 验证 ICY 标题、播放、暂停、音量、显式备用地址及起播超时。验证前台 SIGKILL 后子进程停止。
- 伪终端验证 TUI 渲染、调整窗口、`q`、Ctrl-C、SIGTERM，以及终端模式恢复。未进行物理扬声器听音验证。
- 新增 TUI 测试覆盖命令参数与引号、中文编辑与补全、历史草稿恢复、输入模式隔离、搜索取消、面板空间切换、窄布局鼠标焦点、列表按 UUID 保留选择和过时结果保护。
- 渲染测试验证亮青色粗边框、当前电台与选中项的信息分离、目录码率与未知值、当前播放请求地址、帮助与详情滚动边界；伪终端实际执行 `:sync`、添加电台、搜索、收藏、帮助与命令退出。
- 本地慢速分页测试验证同步期间音量命令仍可响应、重复同步报错、取消最后一页时不提交同步数据、之后重新同步成功并刷新列表。
- 本机 mpv 使用 Debian 软件包解压到 `target/tools/` 运行；没有修改系统软件安装。默认使用前仍需安装 mpv 或在配置中指定可用路径。

真实网络冒烟：通过默认服务器发现完成 Radio Browser 全目录同步，获取 62,160 条原始记录，过滤无效条目和去重后保存 **62,158 台**；随后验证中国电台的本地 JSON 搜索。测试目录位于 `target/smoke/`，未写入用户默认数据目录。公开目录数量随时间和服务器变化，不作为自动测试断言。

## 性能

五万条合成目录、100 次本地分页查询，混合中文、英文、数字、无匹配和特殊字符。最新一次搜索 P95 为 **19.70 ms**，低于 100 ms 目标。命令：

```sh
cargo test --release --test storage catalog_benchmark -- --ignored --nocapture
```

通过 `scripts/measure_resources.py` 测量相同规模目录、24×100 TUI、本地按 128 kbps 节奏发送的 MP3。音频输出为空设备；每种模式预热后采样 5 秒，RSS 为采样峰值，CPU 以一个逻辑 CPU 的 100% 为基准。

| 场景 | 进程 | RSS (MiB) | CPU |
|---|---|---:|---:|
| TUI 空闲 | radio | 12.49 | 0.20% |
| 播放 | radio | 12.74 | 0.00% |
| 播放 | mpv | 65.26 | 1.00% |
| 播放并录音 | radio | 12.66 | 0.20% |
| 播放并录音 | mpv | 65.40 | 2.19% |
| 播放并录音 | ffmpeg | 50.29 | 0.40% |

以上为命令模式和五面板界面更新后的测量。应用本体达到 RSS ≤30 MiB、空闲 CPU <1% 的目标；播放并录音的整套 RSS 约 **128.4 MiB**。资源脚本不计其自身和本地测试服务器。五秒采样受系统负载与 CPU 时间分辨率影响，0.00% 表示采样窗口未检测到 CPU tick 增量；实际音频设备、TLS、HLS 和电台编码会改变结果，不能据此承诺所有音源的总占用。

复现需要 mpv、FFmpeg 和 uv：

```sh
cargo build --release --locked
uv run scripts/measure_resources.py --binary target/release/radio
```

## 0.3.0 / S1–S3 validation — 2026-10-19

- All 101 default tests pass, including real mpv/FFmpeg and pseudo-terminal cases;
  the opt-in 50,000-station benchmark also passes. Tests use isolated data and
  local HTTP sources. A null audio backend exercises real IPC and media EOF.
- Coverage includes atomic bootstrap cancellation/rollback, literal Unicode
  search, station editing and duplicate URLs, a ten-second stream outage,
  persisted preferences, automatic sync, local recording playback/deletion,
  impossible-space refusal, versioned JSON and specific process exits.
- TUI snapshots cover list/details at 80×24, 100×24 and 160×48; every media-state
  pair renders, themes preserve focus, light colors contrast, and NO_COLOR
  emits no SGR commands in a pseudo-terminal.
- Shared-view tests assert cached Arc publications and collection sharing;
  station queries do not read corrupt unused recording rows. History retains
  precisely 1000 rows through an indexed threshold. Local benchmark repeats
  measured P95 26.26/21.65 ms; the immediate pre-performance-change baseline
  measured 20.57 ms. The test budget is 100 ms; these timings are environment
  observations, not a statistical claim of a specific speedup.
- Formatting, strict Clippy with all targets/features, Rust 1.88 checks and
  RustSec audit pass. CI installs real media executables and also verifies
  x86_64-unknown-linux-musl static linkage. No advisory ignore list is used.
- Shell generation covers bash/zsh/fish and radio(1) without creating data;
  packaging includes these assets, the lockfile hash and source provenance.

This release implements #36–#57. S4 (#58–#64) remains backlog. Static TUI/Clap
translation is the explicitly separate follow-up to the i18n foundation #42.

The extracted 0.3.0 archive also passes CLI/JSON/exits/doctor and real local mpv
playback-to-EOF/deletion smoke tests. Completion files and man output match the
binary; bash/zsh syntax checks and SHA-256 verification pass. Repackaging the same
commit with the same toolchain and built binary produces the same archive hash.
This is a repackaging check, not a claim of reproducible compilation across
different host toolchains. The internal roadmap is not archived.


## 0.3.1 / review follow-up — 2026-10-19 (release snapshot)

- At the 0.3.1 release snapshot, 118 tests passed with real mpv/FFmpeg,
  including two successive stream outages,
  real ffprobe bitrate preflight for a custom station with bitrate=0, active
  recording playback guards, coalesced refreshes and lazy backup reads.
- Strict all-target/all-feature Clippy, formatting, Rust 1.88 and a fresh RustSec
  audit pass. Candidate filtering, narrow detail navigation, short wide headers,
  observed mute state and localized CLI progress have regression coverage.
- Release packaging uses a clean tracked checkout, fresh staging and an explicit
  guide whitelist (`tui.md`, `json-contract.md`, `validation.md`), and rejects
  empty generated files. The musl CI job runs this packaging path.

### Comparative performance acceptance

The original #55 condition “no P95 regression” was **not demonstrated** by the
single 20.57 ms baseline versus 26.26/21.65 ms release observations. Being below
100 ms alone does not establish comparative non-regression.

Repeated the unchanged 50,000-station release benchmark on the same host/toolchain
(Rust 1.97.1, Linux 6.12.85+deb13-amd64). Compared the immediate pre-#55 commit
`1dea93b` with follow-up runtime code `4bcf9e9`; subsequent changes affect only recording text, version and documentation. Each process creates the same synthetic catalog shape,
then measures 100 queries across five query classes. Discarded one warm-up run
per binary and alternated AB/BA order over ten pairs, without concurrent builds.
UUIDs and host scheduling are not fixed; this is a host observation, not an
exclusive-hardware experiment. Each cell is that run's search P95 in ms.

| Pair | Before #55 | Review fixes |
| --- | ---: | ---: |
| 1 | 23.64 | 26.37 |
| 2 | 26.56 | 26.81 |
| 3 | 28.63 | 27.12 |
| 4 | 27.42 | 27.50 |
| 5 | 28.10 | 27.50 |
| 6 | 21.88 | 25.47 |
| 7 | 23.16 | 22.30 |
| 8 | 22.14 | 23.77 |
| 9 | 22.10 | 22.21 |
| 10 | 24.93 | 21.31 |

The median of the ten P95 values is **24.285 → 25.920 ms (+6.7%)**; the means
are **24.856 → 25.036 ms (+0.7%)**. Ranges overlap (21.88–28.63 versus
21.31–27.50 ms). These observations do not prove either strict equivalence or a
statistically established regression, and no speedup is claimed.

Acceptance clarification: **accept the observed small median increase**, rather
than marking the original comparative gate as proven. The worst follow-up run
is 27.50 ms against the separate 100 ms budget, while the targeted TUI costs
(double refreshes, per-row backup reads, full snapshot cloning and unused-source
reads) are removed and covered by structural/behavioral tests. Preserve these
numbers for future comparison instead of attributing all differences to noise.

Reproduce each sample with the corresponding release test executable:

```sh
cargo test --release --test storage catalog_benchmark -- --ignored --nocapture
```

## 0.4.0 validation — 2026-10-19

- `cargo test --all-targets --all-features --locked`: **139 passed**, with the
  opt-in catalog benchmark excluded (one ignored). Real mpv/FFmpeg and terminal
  tests ran; sources and data directories remain local and isolated.
- `cargo fmt --check`, strict all-target/all-feature Clippy and
  `cargo +1.88.0 check --all-targets --all-features --locked` pass.
- Backup-query regressions cover 2/4/8/16/30-second retry backoff, unchanged-error
  log/redraw suppression, visible error details, recovery and cache invalidation.
- Playing-station location from a randomly sorted search uses the stable default
  order for both rank and page queries. Empty shortcut bindings, incomplete named
  keys and shifted control input have regression coverage.
- Real truncated AAC streams preserve reconnect counts in SQLite and sidecars;
  finalization recovery retains the count. CLI/TUI details warn about possible
  gaps. CLI text lists retain a diagnostic tail beyond 1024 characters while
  stripping terminal control characters.
- The real two-outage playback test also passes with `LANG` and `LC_ALL` set to
  `zh_CN.UTF-8`; it observes playback states instead of localized status text.
- Release manual generation with `--lang en` produces identical bytes under
  English/default and Chinese host language settings, including `RADIO_LANG`.
  Release completion generation is also pinned to English and covered by all
  three shells. A real local HLS fixture with a missing segment records an
  interrupted result, preserves diagnostics, and counts the failure as a
  reconnect. Recording lists retain tab-separated diagnostics and mark rows
  whose reconnect count is positive. `bash -n scripts/package-release.sh`
  passes. A fresh archive reproducibility comparison was not run for this
  review.
