# Resource locks for scripts
Replace the entire old mkdir/owner/trap lock dance with:

    kr lock build --task legacy-build -- bash scripts/build.sh
    kr lock light --task module-test -- swift test --filter MyModuleTests

No project config is required for `kr lock`. One call takes one slot; use the
capacity from `kr doctor --json`, including its source and config overrides.
For simulator scripts use `kr pool lease -- <command>` in a configured project:
it takes a sim slot, leases one pool device, sets KR_SIM_UDID/KR_SIM_NAME, and
shuts it down on return. `kr lock sim -- <command>` takes only a slot, not a
device; never start multiple simulators inside that slot. Build and test in
separate slots. Do not take the old mkdir lock inside either command.

Use `kr pool lease --name Krill-Verify-1 -- <command>` or `--udid <UDID>` to wait
for exactly one project pool device. --name, --udid and explicit --kind conflict;
without them, kind defaults to `default`. A busy target never falls back to another
device. Notices name the device, UDID and holder task; `kr queue` tasks show the target.
Unknown targets exit 2: use `kr pool status`.
A lease by kind uses every healthy pool device of that kind on this Mac, also those
beyond this worktree's `count`; `count` only says how many `kr pool sync` creates.
Prefer it: name a device only when the task needs that very one.
kr takes the slot and the device together. While no device that would do is to be had,
the task holds nothing, others use the slot, and it keeps its place; devices go to
waiting tasks in the order they came (ADR 0034). The same goes for `kr run`/`kr gate`.
With --json, lease notices go to stderr with selection {by: name|udid|kind, value};
sim_leased/sim_released events carry fields.selection. Child stdout stays unchanged.
A task that waits for a device says so on stderr (`{"waiting": "pool_device", ...}`),
for a kind as well as for one device. `kr queue sim` lists it as `waiting for a device`
(`--json`: `device_waiters`). `kr report` counts the wait as queued, lists it under
"Device waits", and says what to change when a kind or a named device is often waited
for: raise `count`, or lease with --kind instead of naming the device.

`kr lock build --compilation-cache --task <t> -- <xcodebuild …>` compiles through the
project's shared compilation cache (ADR 0013, 0028): kr writes an xcconfig with the
cache settings for this worktree and passes it as XCODE_XCCONFIG_FILE, which
overrides every other setting for every target. It needs `compilation_cache = true`
in `.kr.toml`; otherwise, and when XCODE_XCCONFIG_FILE is already set, the worktree is
under /tmp or /var, or the command archives, kr prints why and runs without it.
slot_released then carries compilation_cache {enabled, dir, xcconfig | ignored}.
The xcconfig also sets COMPILATION_CACHE_LIMIT_SIZE from the machine's
`[compilation_cache] limit` (ADR 0029); Xcode prunes the cache to it at each build.
`kr doctor` shows each project's cache size and last use.
Keep -derivedDataPath inside the worktree: with DerivedData elsewhere, targets that
import Clang modules miss the cache in every worktree. Never use it for builds you
ship: debug info gets /^worktree paths.

`kr lock` passes through stdout, stderr and the child's exit code, including 4.
A child killed by signal n returns 128+n. Queue cancellation and kr errors return 1; argument errors
return 2. Queue notices go to stderr; --json does not wrap the child's output.
SIGINT/SIGTERM/SIGHUP are forwarded to the child's group; slots return on exit.
A waiter killed by a signal before it got a slot (often a tool timeout) keeps its
place for 10 minutes: run the same --task from the same worktree again and it goes
back to that place. Its place never holds others back while it is away. When `kr queue`
estimates a wait longer than your tool's timeout, start kr lock in the background and
poll it instead of letting the timeout kill it.
kr takes a slot back from a stuck or overlong holder (ADR 0030, 0031). Stuck: for
`--stall-after` (default 10m for build and light, off for sim) the command's whole
process tree (including descendants launchd adopted after their parent exited,
ADR 0032) started or ended no process and used less than 1s of CPU per 10m of that
window. Overlong: held for `--max-hold` (default 1h30m for light, off for build
and sim). Machine
defaults live under `[hold.<resource>]`; each flag takes a duration or `off`. kr
ends the tree (SIGTERM, SIGKILL 5s later), gives the slot back and exits 124 with
the task, how long it was still or held, and how to raise the limit (`--json`:
`{"reclaimed": {...}}` on stderr). If kr itself was killed and its command is
stuck, the next waiter ends it the same way. kr only ends commands kr started.
Such a command keeps its slot, and its simulator, while it runs or processes of its group
do (`ORPHAN` in `kr queue`); both are free by themselves once it ends. Waiters end it only
at a limit: for `sim` set `[hold.sim] max_hold`. What kr cannot prove to belong to the
command holds nothing and is never ended: late background processes of a command that
itself has ended, or records of older kr. If such a process still uses a simulator, end
it yourself. To end an orphan yourself, use what `kr queue` prints (`end_command` in its
JSON): `kill -- -<group>`, with the two dashes. It ends the whole group and works when the
command itself has ended and only its background processes are left; `kill <pid>` does not.
kr cannot end a command that runs as another user (sudo): it says so, keeps the slot held,
lets others wait undisturbed and tries again every 10 minutes; use `sudo kill -- -<group>`.
On macOS before 14.4 kr ends no orphans. A real device has no limit and is not in
`kr queue`: the group is `child_pid` in
`<state dir>/resources/devices/<UDID>/device/slot-1.lock`. A simulator stays booted after
such a command until its next lease.
A long build or test that computes is never taken for stuck; pass `--stall-after
off` only for a command that legitimately waits without CPU for that long (e.g. on
the network). `kr pool lease --max-hold` has no stall limit: the simulator works
outside kr's tree. `kr queue` marks holders without CPU progress as
`suspected_stall`; `kr report` counts reclaimed slots.
Nested locks re-enter only after checking that an ancestor owns the slot.
Keep [legacy] until the migration checklist is confirmed: install the new kr on
each machine, switch scripts, switch AGENTS.md, then remove [legacy].
`kr doctor` lists non-kr legacy owners observed in the past seven days; its
absence of observations cannot prove all scripts were migrated.
