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
A child killed by signal n returns 128+n, and so does a kr that was told to stop by one,
also while it waits. Other kr errors return 1; argument errors return 2. Queue notices go to stderr; --json does not wrap the child's output.
A slot or simulator goes back once the command is done: when it exits by itself, even
if it leaves programs in the background. SIGINT/SIGTERM/SIGHUP are forwarded to the
child's group; then kr waits until all of that group is gone, SIGKILL after 15s (5s
inside another kr). A second signal, at least 1s after the first, means SIGKILL at once.
A leased simulator (`kr pool lease`, `kr run`, `kr gate`) is told to shut down 0.3s after
the signal and again when the command is gone, 30s at most for both. So let kr finish:
usually a few seconds, at most about 50s. One that does not shut down is the last choice
of the next leases for 10 minutes.
If kr is killed before that, the next kr command that queues for any slot shuts the
simulator down first, once nothing uses it (a few seconds, 30s at most, on stderr).
`kr pool status` and `kr doctor` list simulators that are on without a lease, also ones
kr did not start (`not_shut_down` in JSON). kr leaves those alone; so should you unless
you started them.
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
ends the tree (SIGTERM, then SIGKILL as above), gives the slot back and exits 124 with
the task, how long it was still or held, and how to raise the limit (`--json`:
`{"reclaimed": {...}}` on stderr). Only the kr that started a
command ends it. If a kr is killed (SIGKILL), its command keeps the slot and the simulator
until it ends, for every kr command, and no limit applies. Whoever waits for it is told so
once on stderr (`--json`: `{"without_kr": {...}}`). `kr queue` marks it ORPHAN, lists the
processes that have it, and prints the `kill` line to end them (`--json`: `processes`).
Nobody gets the result of that command. Wait if it still works; if it is stuck
(`SUSPECTED STALL`), end it with that line right after you read it: the IDs can be somebody
else's later.
A long build or test that computes is never taken for stuck; pass `--stall-after
off` only for a command that legitimately waits without CPU for that long (e.g. on
the network). `kr pool lease --max-hold` has no stall limit: the simulator works
outside kr's tree. `kr queue` marks holders without CPU progress as
`suspected_stall`; `kr report` counts reclaimed slots.
A `kr lock` inside a command that has a slot of that resource runs at once, without a second
slot. It knows this from KR_HELD, which kr sets for the command: pass it on, never set it
yourself. What the command leaves in the background has it too, and queues like anybody
else once the slot is given back.
A command gets its slot as an open file numbered 100 or higher: leave those open, and if kr
says it cannot, raise `ulimit -n`.
