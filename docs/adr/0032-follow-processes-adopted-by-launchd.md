# 0032 卡死判断跟踪被 launchd 收养的子孙进程

状态：已接受（2026-12-09，#104；运营者在任务里要求跟踪父进程退出后被收养的子孙）。修改 ADR 0030 的一条：「不追踪离开进程树的进程」。0030 和 0031 的其他决定不变。排队者凭记录结束孤儿的部分已由 ADR 0036 取消（2026-12-26），下面「怎么认出子孙」的规则不变，现在也用在 kr 停下自己每条命令的时候。

## 背景

#104 报告：`kr lock light -- Scripts/native.sh 作者 packages Features`（`swift test --parallel`）跑到 3 分钟被判卡死，「kr ended the command (2 processes)」。报告推测 kr 只数到外层的 bash 和 swift，漏掉了换了进程组、换了会话或被收养的 `swiftpm-testing-helper`/`xctest`。

2026-12-09 本机（macOS 27.0）核对的结果：

- **那次收回没有漏数。** 当天 `作者 packages` 被收回 4 次（3 次在 3 分钟，1 次在临时调到的 15 分钟）。正在跑的一次，槽位文件记下的进程是 `[55314, 56213]`：`swift-test` 和 `swiftpm-testing-helper`。helper 自己一个进程组，父进程仍是 `swift-test`，0030 按父进程号向下找，已经能找到它。这次的日志 `build/Packages/Features.log` 在开跑 18 秒时写出 875 条 ✔，然后停在半行，之后 12 分钟两个进程的 CPU 时间一点没涨。这是测试自己卡住了，卡死判断是对的。「2 processes」就是这两个进程。
- **真实的 `swift test --parallel` 不会被误判。** 一个两条 swift-testing 用例、一条 XCTest 用例、各算 40 秒的包，用未修改的 kr 0.1.7 跑 `kr lock light --stall-after 20s -- bash -c 'swift test --parallel'`，以 0 结束。
- **真正的漏洞在父进程退出之后。** 一个后代另起会话后，只要它的父进程还在，就能按父进程号找到。父进程一退出，它被 launchd（1 号进程）收养，父进程号成了 1，从命令往下找不到它：它吃的 CPU 不算进展，kr 结束命令时也不结束它。`crates/kr/tests/lock.rs` 的两条用例在修复前分别以 124 结束、留下这个进程。

## 决定

- **采样时把 launchd 收养的、来自这棵树的进程算进来。** 每个进程有一个内核分配、开机期间不复用的 64 位唯一 ID，进程还记着 fork 它的父进程的唯一 ID。采样时除了 0030 的进程组和后代，再看本用户里父进程是 launchd 的进程：它自己的唯一 ID 或它父进程的唯一 ID 在上一次采样里，就算树里的进程，它的后代照常按父进程号找。每次采样记下树里所有进程的唯一 ID（`progress.ids`，存在槽位文件里），所以 `kr queue` 也用同一个判断。kr 不在了以后，只有记录里的命令还带着这个名额的锁时才这样看（ADR 0036），否则它的号可能已经是别人的。
- **收回时一起结束。** SIGTERM 和 SIGKILL 发给采样到的每个进程，包括收养来的，发之前核对唯一 ID（ADR 0036）。进程组只在组里还有进程时才发，因为树里还有收养的进程不代表组还在。
- **只看本用户、只认这棵树。** 候选只取本用户的进程。唯一 ID 不复用，别的命令的进程对不上。
- **唯一 ID 怎么读**：`proc_pidinfo(pid, PROC_PIDT_BSDINFOWITHUNIQID)` 一次给出 `proc_bsdinfo`（用户、父进程号）和 `proc_uniqidentifierinfo`（`p_uniqueid`、`p_puniqueid`）。这两个定义在 XNU 的 `bsd/sys/proc_info_private.h`，SDK 里没有，kr 照源码声明同样的结构（56 字节，源码里有静态断言）。`p_puniqueid` 只在 fork 时由 `pinsertchild` 写入（`bsd/kern/kern_proc.c`），收养时 `proc_reparentlocked`（`bsd/kern/kern_exit.c`）只改父进程指针和父进程号，所以收养后它仍指向原来的父进程。本机实测：父进程退出前后，子进程的 `p_puniqueid` 都是父进程的 `p_uniqueid`。

## 不做的

- **不用环境变量做记号。** 先试过：kr 在命令的环境里放一个唯一记号，后代都会继承，再按记号找收养的进程。macOS 27 上 `KERN_PROCARGS2` 只给出参数，不给其他进程的环境，同一用户也不行，所以读不到。
- **看不到的情况**：一个进程 fork 出子进程后，在 kr 两次采样之间（1 秒）就退出了，kr 从没见过它，它的子进程被收养后就对不上。`swift test`、`xcodebuild` 这类长时间运行的父进程不受影响。要补上这一点得逐个监听 fork（macOS 10.5 起 kqueue 不再支持 `NOTE_TRACK`，见 SDK 的 `sys/event.h`），代价和收益不相称。
- **Linux** 没有唯一 ID，不跟踪收养的进程（kr 只在 macOS 上用，Linux 实现只为测试）。

## 验证

- `crates/kr/tests/lock.rs`（真实 kr 进程）：一个后代另起会话，父进程 5 秒后退出，它被 launchd 收养后持续算 25 秒，命令本身只是 `sleep 10`，`--stall-after 4s` 下以 0 结束，没有收回。同样形状但后代只是 `sleep 60`：以 124 收回，记下的进程数是 2（`sleep` 和收养的后代），后代已经结束。两条在修复前都失败（124；后代还活着）。
- 父进程活着的另起会话的后代在修复前就能找到（见背景），不另加用例。

## 来源

- XNU `bsd/sys/proc_info_private.h`：<https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/proc_info_private.h>
- XNU `bsd/kern/kern_proc.c`（`pinsertchild`）：<https://github.com/apple-oss-distributions/xnu/blob/main/bsd/kern/kern_proc.c>
- XNU `bsd/kern/kern_exit.c`（`proc_reparentlocked`）：<https://github.com/apple-oss-distributions/xnu/blob/main/bsd/kern/kern_exit.c>
