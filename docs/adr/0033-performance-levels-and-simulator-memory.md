# 0033 按名字认性能核，每台模拟器按 10 GB 估

状态：已采纳（2026-12-25，#109，协调者已确认）。修改 ADR 0022「结论与公式」的两处：P 怎么数，以及 `sim` 的内存项。`build`、`light` 的公式和 0022 的其他决定不变。

## 背景

kr 只读 `hw.perflevel0.physicalcpu` 当性能核数 P。M5 Max 的 `perflevel0` 是 6 个 Super 核，12 个 Performance 核在 `perflevel1`，没算进去，所以 18 核、64 GB 的机器被建议成 build 1、sim 3、light 1。

P 改对以后，`sim` 由内存项决定。原来的 `(M-8)/4` 按每台 4 GB 估，64 GB 得 14，等于没有限制。

## 决定

1. **P = `perflevel0` 的核数；`hw.perflevel1.name` 是 `Performance` 时，再加上 `perflevel1` 的核数。**
   - 名字是 `Efficiency`、没见过的名字、空的或读不到，都不加，与原来相同。没见过的芯片只会少算，不会多算。
   - 没有性能分级的 Mac（Intel）仍用全部核数。
2. **`sim = clamp(min(P/2, (M-8)/10), 1, 6)`**，每台模拟器按 10 GB 估。
3. `build = clamp(min(P/5, M/16), 1, 2)`、`light = clamp(P/4, 1, 4)` 不变。

## 依据：怎么区分两种核

- 苹果文档：N 越小，核的性能越高（[Determining system capabilities](https://developer.apple.com/documentation/kernel/1387446-sysctlbyname/determining_system_capabilities)）。它只给出顺序，没有说第二级是哪种核。
- XNU 源码（`xnu-12377.121.6`）：名字只有 `Standard`、`Efficiency`、`Performance`、`Super` 四种（[machine_routines_common.c](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/osfmk/arm/machine_routines_common.c#L68-L77)）。有 M 核的芯片上，M 核叫 `Performance`，P 核叫 `Super`；T8142（基础款 M5）没有 M 核，P 核也叫 `Super`；其他芯片的 P 核叫 `Performance`。分级按 P、M、E 的顺序排（[kern_mib.c](https://github.com/apple-oss-distributions/xnu/blob/xnu-12377.121.6/bsd/kern/kern_mib.c#L245-L281)）。
- 所以 `Performance` 出现在第 0 级时是以前的性能核，出现在第 1 级时是 M5 Pro / Max 的新核。能效核一直叫 `Efficiency`。
- 本机（M5 Max，macOS 27.2）实际输出：`perflevel0` 是 6 个 `Super`，`perflevel1` 是 12 个 `Performance`。录制在 `tests/fixtures/sysctl/m5max-studio.json`。
- 其他机器的输出由用户贴在[这个 gist](https://gist.github.com/chockenberry/1d08129bdf41bfb70e98c3a75ce74578) 里，不是一手资料：M4 Max 和 M5 的第 1 级是 `Efficiency`，M5 Pro 是 `Performance`。
- 新的 Performance 核按一个整核算。苹果说它面向多线程负载，M5 Max 的多线程性能比 M4 Max（12 个性能核加 4 个能效核）最多高 15%（[新闻稿](https://www.apple.com/newsroom/2026/03/apple-debuts-m5-pro-and-m5-max-to-supercharge-the-most-demanding-pro-workflows/)）。没有单独测过一个这样的核能顶多少。

## 依据：为什么是 10 GB

2026-12-25 在 M5 Max（64 GB）上测量。自己的模拟器经 `kr pool lease` 排队，Krill 的那台只读采样。原始数据在 `docs/research/evidence/issue-109/`，采样脚本是 `scripts/sample-machine-memory.py`。

| 模拟器 | 负载 | 各进程 footprint 合计 | 关机时整机占用下降 |
|---|---|---|---|
| iOS 27.3，Krill | 界面测试 | 中位 8.7 GB，最高 8.9 GB（65 次采样） | 约 10 GB |
| iOS 27.3，KrSample | 开机后静置约 25 秒 | 最高 11.9 GB | 约 15 GB |
| iOS 27.3，KrSample | 连续 7 次界面测试 | 稳定在约 10.3 GB | 约 14 GB |
| iOS 18.6，KrSample | 连续 10 次界面测试 | 约 5.0 GB | 约 8 GB（隔了 2 分钟才采到，不准） |

票里 2026-12-24 的那次是 9.3 GB，与上表一致。iOS 27.3 约是 iOS 18.6 的两倍，4 GB 对两者都偏低。「整机占用」是匿名页、wired 和压缩器占用之和，机器上还有别的任务，只能看大致幅度。

单台的整机开销可以到 14 GB，所以 10 GB 不算宽松。选它而不选 12，是看多台同时跑的结果。下表是这台机器 `sim = 6` 时 kr 事件里的内存压力采样（2026-12-24 11:27 到 12-25 12:40，北京时间）：

| 同时占用的 `sim` 名额 | 采样 | warn |
|---:|---:|---:|
| 0 到 4 | 665 | 0 |
| 5 | 75 | 1（1.3%） |
| 6 | 196 | 31（15.8%） |

64 GB 按 10 GB 估得 5，正好是 warn 明显变多之前的一档；按 12 GB 估得 4，按 8 GB 估得 7，会被上限压到 6。没有出现过 critical。

这份数据的局限：占着名额的任务可能还在等设备（#110），实际开着的模拟器比名额少，所以 5 台真正同时跑时的压力可能更高。

## 各机型的建议

写法是 build/sim/light。核数是各型号的最高配置，来源见表后。

| 芯片 | 内存 GB | P 旧 → 新 | 旧建议 | 新建议 |
|---|---:|---|---|---|
| M1 / M2 / M3 / M4 | 8 | 4 | 1/1/1 | 1/1/1 |
| M1 / M2 / M3 / M4 | 16、24 | 4 | 1/2/1 | 1/**1**/1 |
| M4 | 32 | 4 | 1/2/1 | 1/2/1 |
| M1 Pro / M2 Pro | 16 | 8 | 1/2/2 | 1/**1**/2 |
| M1 Pro / M2 Pro / M1 Max / M2 Max | 32 | 8 | 1/4/2 | 1/**2**/2 |
| M1 Max / M2 Max | 64 | 8 | 1/4/2 | 1/4/2 |
| M3 Pro | 18 | 6 | 1/2/1 | 1/**1**/1 |
| M3 Pro | 36 | 6 | 1/3/1 | 1/**2**/1 |
| M4 Pro | 24 | 10 | 1/4/2 | 1/**1**/2 |
| M4 Pro | 48 | 10 | 2/5/2 | 2/**4**/2 |
| M4 Pro | 64 | 10 | 2/5/2 | 2/5/2 |
| M3 Max / M4 Max | 48 | 12 | 2/6/3 | 2/**4**/3 |
| M3 Max / M4 Max | 64 | 12 | 2/6/3 | 2/**5**/3 |
| M3 Max / M4 Max | 128 | 12 | 2/6/3 | 2/6/3 |
| M1 Ultra | 64 | 16 | 2/6/4 | 2/**5**/4 |
| M1 Ultra | 128 | 16 | 2/6/4 | 2/6/4 |
| M5 | 16、24 | 4 | 1/2/1 | 1/**1**/1 |
| M5 | 32 | 4 | 1/2/1 | 1/2/1 |
| M5 Pro（15 核） | 24 | 5 → 15 | 1/2/1 | 1/**1**/**3** |
| M5 Pro（15 核） | 48 | 5 → 15 | 1/2/1 | **2**/**4**/**3** |
| M5 Pro（18 核） | 24 | 6 → 18 | 1/3/1 | 1/**1**/**4** |
| M5 Pro / Max（18 核） | 48 | 6 → 18 | 1/3/1 | **2**/**4**/**4** |
| **M5 Max（本机）** | 64 | 6 → 18 | 1/3/1 | **2**/**5**/**4** |
| M5 Max | 128 | 6 → 18 | 1/3/1 | **2**/**6**/**4** |

核数来源：苹果的 [M1](https://www.apple.com/newsroom/2020/11/apple-unleashes-m1/)、[M1 Pro / Max](https://www.apple.com/newsroom/2021/10/introducing-m1-pro-and-m1-max-the-most-powerful-chips-apple-has-ever-built/)、[M1 Ultra](https://www.apple.com/newsroom/2022/03/apple-unveils-m1-ultra-the-worlds-most-powerful-chip-for-a-personal-computer/)、[M2 Pro / Max](https://www.apple.com/newsroom/2023/01/apple-unveils-m2-pro-and-m2-max-next-generation-chips-for-next-level-workflows/)、[M3 Pro / Max](https://support.apple.com/en-us/117737)、[M4](https://www.apple.com/newsroom/2024/05/apple-introduces-m4-chip/)、[M4 Pro / Max](https://www.apple.com/newsroom/2024/10/apple-introduces-m4-pro-and-m4-max/)、[M5](https://www.apple.com/newsroom/2025/10/apple-unleashes-m5-the-next-big-leap-in-ai-performance-for-apple-silicon/) 页面；M3 的 4 个性能核来自本仓库的录制；M2 的核数和 M5 Pro 15 核的分法没有在苹果页面上核对，后者来自上面的 gist。

### 旧机型为什么变

M1 到 M4 的 P 没有变，`build` 和 `light` 也没有变。变的只有 `sim`，都是变小，原因都是每台从 4 GB 改成 10 GB。

ADR 0022 实测过的两台都受影响：

- **M3 iMac，24 GB：sim 2 → 1。** 当时 2 台同时跑没有出现内存压力，但用的是 iOS 18.6。换成 iOS 27.3，两台要 20 GB 以上，24 GB 放不下。运营者觉得 1 不够用，2026-12-25 在它的 `config.toml` 里手动设成 3，所以升级后实际用的是 3，不受建议值影响；3 台 iOS 27.3 一起跑界面测试会超出 24 GB，出现变慢或偶发失败时先降到 2。
- **M4 Pro，48 GB：sim 5 → 4。** 当时 3、4、5 的快慢分不出来。这台手动设了 `sim = 2`，不受影响。

## 没有做的

- **`build` 上限保持 2。** 这台机器手动设成 3，用了一天几乎不排队。但没有做过 3 个构建并行和串行的对照测量，上限仍按 ADR 0022「只建议已测过的」。
- **不按模拟器系统版本取不同的值。** 容量属于整台机器，由各项目共用，而一个项目可能同时用几个系统版本。按较大的估。
- **不把 `build` 和 `sim` 的内存合起来算。** 与以前一样，两者各算各的。建议值同时用满时可能超过物理内存，由「内存压力 critical 时等待」兜底。
