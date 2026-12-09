# 0030 kr 收回卡死或超时的持有者的槽位

状态：提议（2026-11-29，#89，待协调者在 PR 审查时确认）。补充 ADR 0004：槽位仍是文件锁、进程退出即归还；新增「持有者还在但不干活或占太久时，kr 结束它自己拉起的命令并归还槽位」。0004 的其他决定和 ADR 0027 不变。

## 背景

2026-11-29 Krill 的 iMac（8 核、24 GB）上，一条 `kr lock light --task 作者-scratch489old -- swift test …` 的测试进程卡在 0% CPU，占着唯一的 light 槽位 88 分钟（约 18:45 到 20:13），全机的包测试都排在后面。它的 agent 已经因为自己的时间上限退出（`/tmp/kq/gateperf/REPORT.md`）。`kr lock` 没有持有上限，也不看持有者是否还在干活。

## 决定

- **信号是整棵进程树的 CPU 时间。** 树 = kr 为命令建的进程组，加上组里每个进程的全部后代（按父进程号找，所以另开进程组的后代也算：`xcodebuild` 拉起的 `SWBBuildService` 自己一个进程组，父进程是 `xcodebuild`，2026-11-29 本机 `ps` 核对；它再拉起 `swift-frontend`，见 `docs/research/issue-69-conflux-build-calibration.md`）。kr 每秒采样一次：进程列表和 CPU 时间总和（`proc_pidinfo(PROC_PIDTASKINFO)` 的 user + system）。和上次进展相比，列表变了或总和变了，就算有进展；进程起落也算，所以不断拉起短命 worker 的测试框架不会被误判。
- **卡死**：连续 `stall_after` 没有进展。**超时**：持有满 `max_hold`。两者都到时按超时算。
- **默认值**：`build`、`light` 的 `stall_after` 为 10 分钟，`max_hold` 关闭；`sim` 两项都关闭。在干活的构建和单模块测试，每分钟都在用 CPU。卡住的进程（等锁、等一个不会来的回调、音频设备挂起）CPU 时间不动。10 分钟远长于正常的静默期（链接前等待、拉包），又远短于 88 分钟。不设默认持有上限，因为长构建不等于卡死，而且构建时长因项目差别很大；需要时按机器在 `[hold.<资源>]` 里设。
- **`kr pool lease` 和 `sim` 不看 CPU。** UI 测试的活在模拟器里：`CoreSimulator`、被测 App 和 `XCTRunner` 都不是 kr 进程树里的进程。`xcodebuild test` 可以长时间几乎不用 CPU，而测试正在正常进行。所以 `kr pool lease` 只有 `--max-hold`（默认取 `[hold.sim] max_hold`，再默认关闭）；`kr lock sim` 的 `stall_after` 默认关闭，用户可以自己打开。
- **怎么收回**：对进程组和采样到的每个进程发 SIGTERM，5 秒后发 SIGKILL（与 ADR 0020 的清理相同），然后归还槽位。SIGKILL 不沿用 SIGTERM 时的进程列表：重新采样一次进程树，再加上 SIGTERM 时记下的、进程号和启动时间都没变的进程；进程组本身只在还有进程时才发，因为空组的组号可能已经分给别人。kr 只结束自己拉起的命令：进程组是 kr 建的，其余进程来自这个组的后代采样。`kr lock` 和 `kr pool lease` 以退出码 124 结束（与 GNU `timeout` 超时的退出码一致：<https://www.gnu.org/software/coreutils/manual/html_node/timeout-invocation.html>），stderr 写明资源、槽位、任务名、多久没有进展或持有了多久、上限，以及怎么调（`--stall-after` / `--max-hold <时长|off>`，或机器配置的 `[hold.<资源>]`）；`--json` 时是一行 `{"reclaimed": {...}}`。子进程自己以 124 退出时和收回无法从退出码区分，看 `slot_reclaimed` 事件或这行输出。
- **kr 自己不在了**：槽位文件里记下上限和最近一次进展（树刚停下时立即写，一直在变时最多每 5 秒写一次）。kr 被 SIGKILL 后，命令成为孤儿，槽位仍算被占用（ADR 0004）。这时由排队者每 5 秒检查一次：没有排队者，就没人被挡住，也就不必收回。排队者拿到槽位文件的锁后，用新的采样更新进展，超过上限时同样结束这棵树，槽位随即可用。没有记录上限的槽位（旧版 kr 写的）不收回。进程组号在进程组结束前不会被系统复用（POSIX 4.17 Process ID Reuse：<https://pubs.opengroup.org/onlinepubs/9799919799/basedefs/V1_chap04.html>）。但记录会比进程组活得久：kr 被 SIGKILL、它的命令结束后，记录还在，组号之后可能分给一个无关的新进程组（#90 审查复现）。所以记录里还有组长的启动时间（macOS `proc_pidinfo(PROC_PIDTBSDINFO)` 的 `pbi_start_tvsec`/`pbi_start_tvusec`，Linux `/proc/<pid>/stat` 第 22 项），排队者按它判断：
  - 组号对应的进程还在、启动时间相同：是 kr 拉起的那组，可以按上限收回。
  - 组号对应的进程启动时间不同：kr 那组已经不在，组号被复用了。清空这条记录，槽位空出，不发任何信号。
  - 记录没有启动时间（旧版 kr 写的），或组长已经退出、组里还有进程：无法证明是 kr 那组。照 ADR 0004 的老规则，组还在就算占用，组没了就交接，从不发信号。所以升级本身不会结束任何进程。
- **持有者已经不在**：kr 和它的命令都退出时，锁由系统释放，下一个排队者在下一次轮询（0.5 秒）拿到槽位。这在 ADR 0004 里已经成立，这里只加测试覆盖。
- `kr queue` 和 `--json` 给每个持有者加 `stall_after_seconds`、`max_hold_seconds`、`no_progress_seconds`（对照新的采样）和 `suspected_stall`。没有进展满 2 分钟，或满上限的一半（取较短者），就标为疑似卡死。
- 每次收回写一条 `slot_reclaimed` 事件（resource、slot、task、reason、limit/held/no_progress 秒数、结束了几个进程、by：holder 或 waiter），`slot_released` 加 `reclaimed`。`kr report` 的 `reclaimed_slots` 统计时间范围内的收回（按事件时间和项目筛选，不按批次的运行筛选：卡住的持有者挡住的是所有人）。

## 不做的

- 不看负载、不看 I/O。CPU 时间是每个进程都有、单调增加、不需要额外权限的量。I/O 等待的进程 CPU 也不动，所以确实长时间只等网络的命令要传 `--stall-after off`。
- 不追踪离开进程树的进程（两次 fork 后由 launchd 收养的守护进程）。它们也不在 ADR 0004 的孤儿判断里。（卡死判断和收回这部分已由 ADR 0032 修改：收养的进程按唯一 ID 认回树里。）
- 不收回 `kr run` / `kr gate` / `kr check` 内部拿的槽位。它们的步骤已有各自的超时（套件 `timeout`、准备步骤），这张票只管 `kr lock` 和 `kr pool lease`。

## 验证

- `crates/kr-resource/src/hold.rs` 单元测试：回放每分钟一次的采样序列，不占 CPU 的树在第 10 分钟判为卡死；一直在算的不判；进程起落算进展；卡死计时从最后一次进展算起；`max_hold` 会结束忙的树；上限关闭时从不结束；真实的 `sleep` 子进程采样不变，退出后进程组消失。
- `crates/kr/tests/lock.rs`（真实 kr 进程）：配置的 2 秒卡死上限到点收回，退出码 124，信息写明任务与调法，命令进程组已结束，排队者接着运行，事件和 `kr report` 都记下；一直在算的命令不被判卡死，但 `--max-hold 4s` 到点收回；在上限内结束的命令退出码原样传出；kr 被 SIGKILL 后，排队者结束卡住的孤儿并拿到槽位；`kr queue` 在过半上限时标出疑似卡死；错误的时长指明是哪个参数或哪个配置项。
- PID 复用（#90 审查）：`crates/kr-resource/tests/processes.rs` 里，记录指向一个启动时间不同的无关进程组时，排队者不结束它，槽位空出；没有启动时间的旧记录从不被结束，组没了照常交接；启动时间相同的才被收回。前两条在 33682300 上失败。`crates/kr/tests/lock.rs` 用真实 kr 重做审查的复现脚本：kr 被 SIGKILL，组被结束，记录指向一个无关进程组，排队者立即拿到槽位，那个进程组还活着。
