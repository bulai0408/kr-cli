# 0008 kr 自己怎么测

状态：已采纳（2026-10-14）

## 背景
kr 调用的 xcodebuild、simctl 很慢且依赖本机状态。如果 kr 的测试都真跑 Xcode，测一次几十分钟还经常因环境失败，开发 kr 本身会被它要解决的排队问题拖住。

## 决定
- 所有外部命令经过一个可替换的命令执行器。单元测试用假执行器，回放仓库里录制的真实输出（xcodebuild、simctl、xcresulttool 的 JSON），毫秒级、结果稳定。
- CLI 整体行为用 `assert_cmd` + `insta` 快照测试。
- 锁和队列用多个真实进程互相争抢来测（包括进程被杀后槽位自动释放）。
- 真正调用 Xcode 的集成测试默认不跑，用环境变量显式打开。
- CI 只跑 `cargo fmt --check`、`cargo clippy -- -D warnings`、`cargo test`。
- 2026-12-26 补充：在 macOS 上，cargo 起的程序（`cargo test`、`cargo run`、doctest）都在沙箱里，只能给沙箱内的进程发信号。
  - 只在一处设：`.cargo/config.toml` 的 [`runner`](https://doc.rust-lang.org/cargo/reference/config.html#targetcfgrunner) 指向 `scripts/sandbox.sh`。`scripts/check.sh` 和 CI 也靠它。放在 cargo 这一层，是因为忙的时候最容易直接敲 `cargo test`。
  - 它每次先试：沙箱起不来，或拦不住信号，就报错不跑。`sandbox-exec` 的手册写着已弃用，但系统没有给命令行工具的替代；哪天失效，测试会停下来，不会悄悄不带沙箱跑。
  - 拦不住的：cargo 按当前目录找配置，从仓库外用 `--manifest-path` 跑，或用环境变量、`--config` 换掉 `runner`，都不进沙箱。这时只有 `crates/kr/tests/sandbox.rs` 会失败，其余照跑。
  - 不经 cargo 直接执行的二进制不在沙箱里，发版脚本编出来的也一样。
  - 沙箱里不能再起规则不同的沙箱。SwiftPM 编 `Package.swift` 时要起，所以 `cargo run` 起的 kr 用不了 SwiftPM；它也看不到沙箱外的进程是否活着、不能执行 `ps`、收不回别的 kr 留下的命令。这些情况先 `cargo build` 再直接执行。
