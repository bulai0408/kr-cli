# kr-cli 开发约定

## 先读
- `docs/spec.md`：要做什么、分几个阶段。
- `docs/adr/`：每个设计决定和理由。改变已有决定前，先写一篇新 ADR 并请协调者确认。
- `docs/research/`：参考过的开源项目和流程调研。新增设计时先看这里是否已有结论；没有就查官方文档和优秀开源项目，写出来源。
- `CONTEXT.md`：术语。代码、文档、`--help` 都用这些词。

## Rust
- stable 最新版，edition 2024。workspace：`crates/kr`（命令行入口）加按职责拆分的库 crate。
- clap derive、figment、tracing、miette（配置错误）、anyhow（其余错误）、serde。依赖要有理由，优先成熟、维护活跃的 crate。
- 测试先行。外部命令一律经过可替换的命令执行器；单元测试回放录制的真实输出（ADR 0008）。
- 提交前：`scripts/check.sh` 通过（fmt、clippy、test，CI 跑的也是它）。它先经已安装的 kr 拿一个 `light` 名额；不要直接跑 `cargo test`、`cargo clippy`：kr 看不见它们，会继续往外放名额。
- 只跑一部分：`scripts/check.sh test -p kr --test lock <用例名>`，`test` 后面的参数原样交给 `cargo test`；`fmt`、`clippy` 也能单独跑。
- 起 kr 的测试先 `env_clear`，再给它自己的 `HOME` 和 `KR_STATE_DIR`：测试可能在 kr 的名额或模拟器租约里跑，外层的 `KR_*` 不能传进去（`KR_INNER` 会把 15 秒的时限变成 5 秒，要用就明确设上）。

## 命令行体验
- 命令名、`--help`、错误信息、JSON 字段用英文；README 和 docs 用中文。
- 每个命令都有 `--json`。人读输出简短：先给结论，失败时说清楚原因和下一步。
- 错误信息要能直接照着做：写明哪个文件、哪一项、怎么改。

## 机器安全
- 只操作模拟器池里的设备（`<项目>-Verify-<N>`），不碰其他设备和其他项目的进程。
- 不激活、不点击其他窗口，不截全屏。
- 开发 kr 时需要真正调用 Xcode 的集成测试，要先通过 kr 自己的资源层排队。
- 在 macOS 上，`cargo test`、`cargo run` 起的程序都在沙箱里（`.cargo/config.toml` 的 `runner`，即 `scripts/sandbox.sh`），只能给沙箱内的进程发信号，起不了沙箱就不跑。cargo 按当前目录找这个配置，所以要站在仓库里跑，不要从外面用 `--manifest-path`。不要绕过它；直接执行编出来的测试程序时，前面加 `scripts/sandbox.sh`。测试和变异检查仍只经 `scripts/check.sh` 跑，因为要排队。原因：2026-12-26 一次变异去掉了收回前的检查，而测试里的记录指向 1 号进程，结果结束了运营者账号下几乎所有程序。
- 沙箱里不能再起沙箱，SwiftPM 会失败。要用开发中的 kr 编真实项目，先 `cargo build`，再直接执行 `target/debug/kr`。
- 测试里的记录不许指向自己没起过的进程去走收回。要「别的用户的进程」或「SIGKILL 也结束不了的进程」时用假的 `System`（`kr-process`）。
- 起进程、发信号只在 `crates/kr-process`（ADR 0036），别处由 `clippy.toml` 禁止。例外：`Runner::run`（从不发信号，到 0036 第 3 步为止）；测试，但只对自己起的进程发信号。
- 凭证只从配置里声明的位置读取，不出现在代码、日志、测试素材和提交里。

## 交付
- 每张票一个分支、一个 PR（指向 main），PR 描述写清楚：做了什么、怎么验证的、还有什么没验证。
- 不合并自己的 PR，由协调者审查后合并。
- 示例用户 Krill 改名前的长名字不再出现在路径、内容、gzip、zip 与 base64 里，由 `cargo test` 的 `crates/kr/tests/old_name.rs` 查。
