# 0035 临时点名的测试分到几台模拟器跑，合成一个结论

状态：已采纳（2026-12-25，#117，协调者已确认）。补充 ADR 0005、0010、0015、0034。登记过的场景、套件和门禁的行为不变。

## 背景

项目让 agent 临时点名几组界面测试时，只能走 `kr pool lease -- <脚本>`：一个租约一台设备，脚本自己跑 `xcodebuild`、自己判结论。Krill 24 小时里这样跑了 390 次，点了 2 条以上测试的约占其中 19 小时。

数据、方法和误差在 [named-tests-replay.md](../research/named-tests-replay.md)。那是另写的一次性回放，只给方向；实现时用 `kr simulate` 重算。

**结论：做得干净。** 调度仍只有 `kr_run::schedule` 一份。有一处做不到「全由 kr 包办」：Krill 签名构建的产物仍由项目自己编（见第 4 节）。

## 决定

### 1. 入口：`kr run --only`

```
kr run --only <Target[/Class[/method]]>...
       [--kind <种类> | --name <池设备>]
       [--xctestrun <文件>]
       [--task <名字>]
```

- `--only` 可重复，写法与 `.kr.toml` 的 `only`、`xcodebuild -only-testing` 相同，也接受 kr 自己印出的完整 ID。方法名后面的 `()` 或参数标签（`fails(n:)`）可以不写。`--kind`、`--name`、`--task` 与 `kr pool lease` 同名同义。
- `--only` 不和场景名、套件名、`--changed`、`--also` 混用。两者的结论规则不同（第 5 节），混在一次运行里说不清。
- 不带 `--xctestrun` 时，kr 用 `[project]` 的 scheme 编一次，和场景一样用缓存。
- `--remote`、`--device` 可以用，但不和 `--xctestrun` 一起用。真机只有一台，不切份。
- `kr plan` 收同样的参数。

为什么不是别的形状：

| 做法 | 不选的原因 |
|---|---|
| 新命令 `kr test` | 远程、真机、`--json`、中断、事件都要再接一遍，做的事和 `kr run` 一样 |
| `xcodebuild` 的并行测试 | 见下 |
| 项目脚本自己分片，开几个租约 | 每个项目各写一份调度、合并和让位，正是 #117 要去掉的 |
| 直接写位置参数 `kr run A/B` | 只写 target 时和场景名分不开 |

`xcodebuild` 自带两种并行，都不合适：

- `-parallel-testing-enabled`：「each runner process executes on a separate clone of the selected simulator」（[Xcode 10 Release Notes](https://developer.apple.com/documentation/xcode-release-notes/xcode-10-release-notes)）。克隆不在模拟器池里，违反「只碰池内设备」。
- `-parallelize-tests-among-destinations`：「distribute test classes among the destinations」（`man xcodebuild`，Xcode 27.3）。它可以用池设备，但设备要在开始前全部占好，中途让不出来；只按类分，而最大的类中位占一半耗时；它也不用 kr 的历史。

### 2. 切分：项是类，份是调度单位

两个词：

- **项**：一个测试类。结论、报告、历史都按它记，名字是 `Target/Class`，每次运行都一样。
- **份（Part）**：一次 `xcodebuild test-without-building` 调用，在一台设备上跑一项里的几条。场景和套件永远只有一份。

步骤：

```mermaid
flowchart LR
    S["排队前：用测试包的符号核对名字"] --> A["第一台设备开机"]
    A --> E["按测试目标枚举一次，挑出点名的"]
    E --> P["切成份，长的在前"]
    P --> L["各通道领份来跑"]
    L --> M["按类合并，给一个结论"]
```

- 符号里确定没有的在排队前就报，不占设备：测试目标不存在，或者类名在测试包的符号里一次都没出现。其余说不准的都放行，由设备上的枚举决定，枚举不到就 FAIL。继承来的方法、运行时生成的方法，符号里都看不出来；拒绝设备上真有的测试，比晚二十秒报错更糟。场景的符号核对不变。
- 枚举只做一次，只按点名涉及的**测试目标**过滤，由 kr 从完整的列表里挑出点名的。不把点名的过滤交给 xcodebuild：Xcode 27.3 枚举时不认参数化测试的 ID（`-only-testing:…/fails(n:)` 列出 0 条），真跑时却认（示例工程实测）。两种做法耗时一样。
- 之后每份传的都是枚举出的完整 ID，不再各自枚举（每次约 5 秒）。
- 目标长度 = max(60 秒, 预计总耗时 ÷ 通道数)。超过它的类切成几段。段内的测试是连续的，顺序不变。不把几个小类拼成一份：回放只差 0.05 小时，不值得多一条规则。

**为什么要切到方法。** 142 次运行（8.0 小时）只点了一个类里的几条，按类切它们一点也不快。回放里只按类切，多条的运行合计 14.6 小时（放到 6 台也一样），切到方法、最多 4 台是 12.4 小时。

**类里有先后依赖怎么办。** 默认当作没有：

- Apple 要求每条测试从已知状态开始，并写明「Avoid preparing state for subsequent tests in the teardown methods」（[Set Up and Tear Down State in Your Tests](https://developer.apple.com/documentation/xctest/set-up-and-tear-down-state-in-your-tests)）。类级 `setUp()` 在每份里照常先跑一次。
- agent 本来就常常只点一个方法，kr 的失败重跑也是逐条单独跑（ADR 0005）。能不能单独跑，现在就是前提。
- 真有依赖时，切开后会失败，不会变成假通过。这样的类登记成场景，场景不切。不为它加配置项。

Krill 的界面测试没有类级 `setUp`，每条都用新的隔离库重启 App，测试服务器的端口由系统分配。

**历史与估时。** 历史记在单条测试上，取自已有的 `item_end.cases`，键是测试 ID 加设备种类，取最近 14 天里最近 5 次通过的均值。单条的耗时很稳：离中位数的偏差九成在 13% 内。没有历史的测试按同一个测试目标里已知测试的中位数估，不按全项目：单元测试只要几毫秒，会把界面测试也估成零。目标里一条历史都没有时按 30 秒。估错只影响快慢，不影响结论。

### 3. 台数与让位

- **第一条通道**照 ADR 0034 排队，和现在的 `kr pool lease` 一样公平。
- **加开的通道只用富余**：同时满足「有空名额」「有空的同类设备，且没有别人认领」「没有人在排名额」「负载不用等」才拿。不满足就过 0.5 秒再看，不进队列、不持有任何东西。
- **上限是 `sim` 容量的一半，向上取整**，含第一条。容量 8 是 4 台，5 是 3 台，2 是 1 台。再受同类设备数、预计总耗时 ÷ 60 秒限制。
- **每跑完一份就看一次**：运行占着不止一台，并且有别人在等这台设备或在等名额，就关机归还这一台。富余再出现时可以再加开。至少留一台，所以总能跑完。

为什么是一半：从 4 台加到 6 台，全部任务的合计只再少 0.3 小时，首台等待的 p95 却从 8 秒升到 30 秒。写成比例，小机器上自动变小，不多一个配置项。

为什么不让加开的通道也去排队：排队再让位会来回开关机，回放里比只用富余多花 2.2 小时。

**60 秒下限的依据。** 加开一台的固定开销约 18 秒：开机 2，新设备第一次调用多 9，每次调用 7。每份至少 60 秒，加开的设备约四分之三的时间在跑测试。30 秒能再快 0.4 小时，但每台开销占到近四成，而且开销只量了一台机器，取保守的。

**和 0034 合得上：**

- 加开的通道从不等待，所以不给「谁等谁」增加新的边，不会成环。取的时候先 `try_lock` 设备，再 `try_lock` 名额，缺一个就都放开。
- 判断「有人在等」用 `queue/` 和 `aside/` 里现有的票：名额已满且 `queue/` 有人，或 `aside/` 里有人认领的正是这台。`.idle` 的票已放弃认领，不算。
- 旧全机锁开着时，加开的通道对它也只 `try_lock`。
- 后来的人最多等一份跑完。几台同时在跑，通常等不到一整份。
- kr 被杀时，名额和设备由系统释放，和以前一样。
- 旧版 kr 会占着名额等设备，新版看不见它在等哪台，不会为它让。它最多等到这台跑完，各处升级后消失。

门禁和场景的通道仍按 0034，全部排队、不让位。要不要也改成这条规则，需要另外的数据，不在这里做。

### 4. 产物：默认 kr 编，也收项目编好的 `.xctestrun`

`.xctestrun` 是 Apple 给「编」和「跑」分开用的交接文件：`build-for-testing` 写出它，`test-without-building -xctestrun` 读它，「requires project binaries and does not require project source code」（`man xcodebuild`；格式见 `man 5 xcodebuild.xctestrun`）。所以这不是为 Krill 开的特例。

Krill 该用 `--xctestrun`。让 kr 编出它的签名产物，要补下面这些，每样都是只有它用的配置：

| Krill 的构建需要 | kr 现在 |
|---|---|
| 签名设置与 `.kr.toml` 的 `CODE_SIGNING_ALLOWED=NO` 相反 | 编译设置是整个项目一份 |
| `Secrets.xcconfig` 变了要重编 | 它不在 git 里，输入哈希看不到 |
| 只改 verify-app 的文档不重编 | 哈希包含 git 认得的全部文件 |
| 跨 worktree 共用包检出、锁定 `Package.resolved` | 没有额外参数的位置 |
| 在自己的 `TMPDIR` 里编 | 没有 |
| 编完必须带 `keychain-access-groups` | 只查权限的取值，不查「必须有」 |
| 从日志里数编了哪些 target | kr 带 `-quiet`，日志里没有 |

因此分工是：

- **项目负责产物对不对**：怎么签名、是否过期、缺不缺权限。`verify.sh` 仍在调用 kr 之前拒绝过期的构建，这段判断留着。
- **kr 负责跑的是同一份产物**：
  - **指纹盖住这份 `.xctestrun` 运行时可能用到的全部文件**：
    - `.xctestrun` 本身和它列出的产物（`DependentProductPaths`、测试包、被测 App、测试跑在里面的那个 App）；
    - 它各组环境变量里 `DYLD_FRAMEWORK_PATH`、`DYLD_LIBRARY_PATH` 等 dyld 变量指到的、落在产物目录下的框架与动态库。Xcode 把整个产物目录设成搜索路径，测试和 App 先从那里加载，没嵌进 App 的框架也不会列在产物里。协调者真跑出过一次：中途换掉这样一个框架，两份都通过，指纹没变。
    - 符号链接按指向的内容算。
    - 只有编译才用的（`.swiftmodule`、`.o`、`.a`、dSYM）不算，系统和 Xcode 自带的路径也不算。
    - 不在范围内，变了 kr 看不出来：
      - 测试按绝对路径，或按 `TEST_RUNNER_<VAR>` 传进去的路径自己读的文件。kr 不知道测试会读什么；
      - 产物目录里 App 旁边的资源包（`X_X.bundle`）。Xcode 生成的 `resource_bundle_accessor.swift` 只在 App 和框架自己里面找，运行时用不到旁边那份；用得到的那份在 App 里，已经算了。
  - 按相对路径和内容算，产物搬到别处指纹不变。写进 `identity.products_hash`；`input_hash` 为 null，因为 kr 不知道它是从什么编出来的。开始时缺文件，或正在被写，直接报错，不跑。
  - 每份开始前核对每个文件的大小、修改时间和 `ctime`。对不上的才重算内容：内容相同就不算变（什么都没改的增量构建也会重写文件）。内容变了、被删掉或多出一个，这一份不跑，判 FAIL，写明「the test products changed during the run」和内容真变了的那个文件。kr 不替项目重编。这条是切份后才需要的：各份开始的时间不同，不核对就可能一半跑旧的、一半跑新的。
  - 每份的 `xcodebuild` 一退出就再核对一次，在写结论之前。跑的过程中内容变了或被删掉，这一份判 FAIL，它里面的测试都通过也一样：kr 分不清它跑的是不是开始时那份，就不能算证明过。写明「the test products changed while this part ran」和是哪个文件。
    - 只作废这一份。已经跑完并核对过的份不受影响，没开始的照上一条不跑。
    - 已知限制：一份跑的过程中改了又改回原样，核对不出来。kr 只在跑之前和跑完后各看一次。
    - 它不是测试失败：测试的结果照 `xcodebuild` 报的记，那一项另带 `products_changed`（发生了什么），和 `kr_error` 一样不进任何统计，单条测试的耗时也不用它。核对结果存进 `verdict.json`，`kr rejudge` 不会把它重新判成通过。
  - `[isolation]` 的检查照做。
- 输出里写明用的是哪个 `.xctestrun`，不说「build cached」；`--json` 与 `result.json` 的 `build` 里有 `xctestrun` 和 `products_hash`。
- 这时 `.kr.toml` 不必有 `[project].scheme`。`--xctestrun` 不和 `--remote`、`--device` 一起用；文件不存在、扩展名不对，或内容不是带测试目标的 plist，是参数错误，退出 2。

**`TEST_RUNNER_KRILL_REPO` 不用改 kr。** `man xcodebuild` 规定 `TEST_RUNNER_<VAR>` 会去掉前缀传给测试进程，kr 拉起 `xcodebuild` 时继承自己的环境，所以在 `kr run` 前面设上就行。写进 `kr skill`，并加一条测试钉住。`--remote` 不传环境变量，这一点也写明。

### 5. 结论：点名的每一条都跑到、都通过，才是 PASS

| 情况 | 结论 |
|---|---|
| 点名的某一项枚举不到 | FAIL，写出是哪一项，列出相近的名字；其余照跑 |
| 单独点名的测试被 scheme 或测试计划禁用，或点名的类里一条能跑的都没有 | FAIL，写明是被禁用的 |
| 点名整个类或整个目标，里面有几条被禁用 | 不判 FAIL；写明没跑的是哪几条、是被禁用的 |
| 枚举失败（报错、超时、退出码不是 0），或枚举出 0 条 | FAIL |
| 有测试的结果不是 Passed，或它下面某个配置、某次运行不是 Passed | FAIL，写明哪条、哪个配置或哪次、为什么 |
| 某份崩溃、没有结果包、少跑了几条 | 那一项 FAIL，写「ran k of n」和没跑的名字 |
| 某份超时（每份 20 分钟） | 那一项 FAIL |
| 给定的产物在某份跑的过程中变了或被删掉（第 4 节） | 那一项 FAIL，写明是哪个文件；不是测试失败 |
| 某台设备开不了机 | 它的份由别的通道接着跑；没有通道能跑时 FAIL，写「not run」 |
| 收到停止信号 | 没有结论（`concluded: false`），退出 128+n，列出跑完、中断、没开始的 |
| 全部跑到且通过 | PASS |

**通过只有一种：结果是 Passed，并且它下面每个配置、每次运行、每组参数也都是 Passed。** 其余一律不算：跳过、失败、先失败后通过（测试计划的 `retryOnFailure`）、预期失败（`XCTExpectFailure`、`withKnownIssue`）、`unknown` 和 kr 不认识的取值。只对点名的运行生效，场景、套件、门禁的判定不变。

- 不逐种列「哪些不算」，是因为结果包把这些写在 `Test Case` 的下一层：示例工程实测，French 下跳过、第一次失败重试才过的，`Test Case` 这一层都写着 Passed。以后多出新的取值，也不会默认算过。
- 「被禁用」指 scheme 或测试计划里去掉的，枚举时列在 `disabledTests` 里。写在代码里的 Swift Testing `.disabled()` 照样列为能跑，跑出来是 Skipped，所以按跳过判 FAIL（示例工程实测）。
- Krill 现在的 `verify.sh` 要求 passed == total，预期失败、跳过本来就判 FAIL，所以迁移后规则不变。

- 每份仍由现有的 `judge` 判，「选中的」就是分给它的那几条。类的结论是各份的合并：有一份不过，类就不过。
- 合并后再核对一次：各份跑到的合起来，正好等于枚举出的。这条防的是切份自己出错。

**和场景有三处不同，都是有意的：**

1. **失败不自动重跑，高负载时也不整份重跑。** 没有「偶发」这个结果。
   - 这里 38% 的运行带着失败，多数是作者正在改。没改代码再跑的 36 次里只有 8 次变成通过。
   - 自动重跑在回放里多花 4.5 小时（最多 6 台），省下的时间大半没了，作者也要多等一遍超时才知道失败。
   - Krill 的规矩正是「n 条过 n 条才算」；怀疑偶发时再点名跑一次，过了就记进 `flaky-tests.md`。kr 在失败后打印那条重跑命令，并写明当时负载高不高。两边没有冲突。
2. **不是 Passed 就算没过。** 点名就是要证明它，跳过、预期失败、重试才过都没有证明。场景里的这些是登记时就知道的。
3. **不出判断点，隔离名单也不豁免。** ADR 0015 问「这个失败是不是偶发」，是为了决定门禁放不放行。点名的运行直接答 FAIL，只会退出 0、1、2 或 128+n，不会是 4。

这些结果写进事件，但不算进按项统计的地方：ADR 0015 的「见过」和对账、0019 的共同失败、0021 的偶发，以及场景的历史耗时。只有第 2 节的单条测试耗时用它们。否则作者写到一半的失败，会让门禁里真正的新失败被当成见过的。

### 6. 证据

```
build/kr/evidence/<run id>/
  result.json                     和 --json 的输出相同
  enumerate.log                   设备上的枚举
  KrillUITests-iOS.MusicUITests/
    part-1/run.xcresult
    part-1/xcodebuild.log
    part-1/attachments/           全部附件和 manifest.json；失败的有录屏
    part-2/…
```

- 目录按运行 ID 分，同一个 worktree 里同时跑两次也不会互相覆盖。场景现在的 `build/kr/results/<名字>` 每次覆盖，不能用在这里。
- `result.json` 先写成临时文件再改名，看得到它就是完整的。它写不成时只提醒，不改结论，输出里也不指向它。每条测试带 `outcome`、`failure`、`device`、`part`、`xcresult`、`log`、`attachments`（名字和文件）。没有结果的测试也在里面，`outcome` 是 `not_run`，`failure` 是原因，`log`、`xcresult` 指到它那一份留下的文件；没留下就是 null。kr 自己崩溃时正在跑的那个类也一样列出。顶层有 `evidence`（目录）和 `disabled`。这些不写进事件，事件要反复读。agent 找失败的那条：`.items[].cases[] | select(.outcome == "failed")`。
- 人读输出每个类最多写三行原因，没写到的失败还有几条、有几条没跑或没跑完，都写明数目、去 `result.json` 看。印出的重跑命令包含没跑的那几条。下面写这一份的目录，结果包、日志、附件都在里面；最后一行写整次运行的目录。被中断的运行也写。
- 构建失败，或排队前核对没过时，什么都没跑，没有这个目录。
- 附件导不出来，或对不上任何测试，只在这一项下面注明，不影响结论。
- 点名运行的人读输出只有一处来写，照 `--json` 的文档印，本机和 `--remote` 共用；远程的路径写明在哪台机器上。远程的结果记进本机事件时，也只留有结果的测试，不带这些路径。
- 附件每份导出一次，162 MB 的结果包约 0.4 秒。
- kr 不清理，和现在一样；保留多久由项目定。

### 7. 其他命令

- **`kr queue`**：第一条通道显示 `--task` 的名字（默认 `run --only <第一个过滤> +N`），加开的显示 `<名字> (extra lane 2)`。「平均占用」照旧按每个租约算。
- **事件**：
  - 新增 `parts_planned`：枚举的条数、每份的测试和预计耗时、通道数。
  - `item_start`、`item_end` 的 `kind` 是 `tests`；`item_end` 每个类写一条，带 `parts`（设备、起止、结果包）。
  - `slot_acquired` 加 `kind`、`lane`、`extra`；`slot_released` 加 `yielded`。
  - 字段只加不改。
- **`kr report`**：一次点名是一次运行，排队、开机、跑测试都在同一个运行 ID 下。时长按墙钟算，不把几条通道的时间加起来当耗时。另列加开了几台、让出几次。
- **`kr plan --only`**：不占设备，用测试包的符号展开类，给出份、通道数和预计时间，标明「真正运行时以设备上的枚举为准」。
- **`kr simulate`**：
  - `Virtual` 执行器加「枚举」和「只用富余」两个动作，和真实运行走同一个 `drive`。
  - 通道种类改读 `slot_acquired.kind`；没有这个字段的旧事件仍从任务名里解析。
  - 加 `--arrivals`：按录下的到达时间一起重放多个任务。没有它就验不了第 3 节的让位。

### 8. Krill 的迁移

以 Krill 的 `origin/main`（0fd59813d）为准，两台 iPad、两台 Duo 和按种类租设备（krill #2411）已经合入。一个 PR 做完，不留两条路。

| 文件 | 改动 |
|---|---|
| `verify.sh` | 删 `cmd_test` 里的租约重入、`xcodebuild`、`xcresulttool`、Python 判定（231–310 行），换成约 10 行：查 `build_current`，再 `exec env TEST_RUNNER_KRILL_REPO=… kr run --only … --xctestrun … --kind … --task …` |
| `verify.sh` | 留 `build`、`tree_id`、`build_current`、`signed`、`write_secrets`、`doctor`、`cleanup`。`VERIFY_KIND`、`VERIFY_DEVICE`、`VERIFY_TASK` 改成传参 |
| `Scripts/native.sh` | 删 `run_remote_tests` 整段和 `KRILL_REMOTE_TESTS_LEASED`；`tvos-remote` 和 `ipad-smoke` 共用 `run_smoke`，从 `--json` 取条数，不再用 `sed` 解析 `PASS n/n` |
| `Scripts/nightly.sh` | 清理的目录从 `build/VerifyApp/evidence` 换成 `build/kr/evidence` |
| `SKILL.md` | 改 Drive 与 Evidence 两节 |
| `tests/workflow-test.sh` | 去掉假的 `xcodebuild`、`xcresulttool` 判定用例，换成「传给 kr 的参数对」「kr 失败就失败」 |
| `AGENTS.md`、ADR 0020 | 「n 条里过 n 条」一行，执行者改成 kr |
| 不动 | `.kr.toml`、`debug-play.sh`（它要在租约里手动操作，仍用 `kr pool lease`）、`KrillLauncher.swift` |

`ipad-smoke`、`tvos-remote` 是固定的集合，按理可以登记成场景。但场景的规则是「重跑过了就算过」「跳过不算失败」，比这两个套件现在的规则松。它们继续用 `--only`。

`kr pool lease` 保留，它还有别的用处。

## 实现分步

每步一个 PR，各自能验证。1 到 3 步不改变已有命令的结果。

| 步 | 内容 | 怎么验证 |
|---|---|---|
| 1 | 把「项」和「份」分开：调度走份，结论按项合并。场景仍是一项一份 | 现有回放测试和快照不变；合并规则的单元测试 |
| 2 | `kr run --only`、`--kind/--name/--task`：枚举一次、切份、第 5 节的结论。只开一条通道 | 回放录制：写错名字、跳过、少跑、崩溃、中断各一条；示例工程真跑一次 |
| 3 | `--xctestrun`、产物指纹与中途核对、证据目录和附件 | 回放；克隆出的产物；跑到一半改掉产物 |
| 4 | 加开通道：只用富余、一半上限、份间让位；`kr simulate --arrivals` | 多个真实 kr 进程争抢：不超额、不撞设备、有人等就让、被杀后无残留；与 0.1.8 混跑；用 `simulate` 重算本文的表 |
| 5 | `kr queue`、`kr report`、`kr plan`、`kr skill` | 快照测试 |
| 6 | 发版后迁移 Krill（Krill 仓库的 PR） | 同一组测试新旧各跑一次，条数与结论一致；故意写错名字、改坏一条测试，都判 FAIL；`ipad-smoke`、`tvos-remote` 各跑一次 |

第 4 步合入前，点名的运行就能用，只是不更快。第 4 步的数字若和回放对不上，可以停在第 3 步，Krill 仍能删掉自己的判定代码。

## 预计效果

242 次点了多条测试的运行，合计从 18.4 小时降到 12.4 小时，约三分之一。issue 里 26 分钟的例子约 8 分钟。全部 487 个任务合计从 29.9 小时降到 24.2 小时。

- 假设：`sim = 8`、iPhone 6 台，同时跑不变慢。每多一台慢 5% 时，仍是 19.3 降到 13.6 小时。
- 代价：每次点名多一次枚举，约 5 秒，只点一条时也一样。模拟器总占用多约 7%。

比 issue 估的 6.5 小时少，因为只按测试耗时拆没有算固定开销。

## 风险和没把握的

1. **同时跑的模拟器变多，偶发可能变多。** 没有数据。#112 测到占 6 个名额时有 16% 的采样出现内存压力。第 6 步后用 `kr report` 比较迁移前后一周的失败率和负载；变差就先调低 `sim`。
2. **固定开销只在一台机器上量过。** 新设备第一次启动测试 8 到 29 秒不等。下限 60 秒要在第 4 步按事件重核。
3. **没有实测过 kr 切份后真的跑一遍 Krill。** 已核实的是枚举、ID 写法、产物可搬动，以及几台设备能同时用一份产物：协调者 2026-12-25 在 Krill 上让两台 iPad、两台 Duo 同时从同一份 `.xctestrun` 跑，四台都跑了起来（iPad 各 4/4 通过，跑过两次；Duo 那条用例有已知偶发 krill #2409，两台同时重跑各 1/1 通过）。改用工程加 scheme 时，几台才会互相踩依赖检出。
4. **类内顺序依赖可能藏在别的项目里。** 表现是切开后失败，不会假通过。
5. **单条很长的测试切不开。** 最长 194 秒，它决定一次运行的下限，也决定让位最多要等多久。

## 不做的

- 不改场景、套件、门禁的重跑、判断点和通道规则。
- 不缓存点名运行的结果。
- 不跨机器切份。
- 不给台数、每份长度、重跑次数加配置项。有数据说明固定值不合适时再加。
