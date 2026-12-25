# --json output

- Every `--json` document is one JSON object on stdout with `schema_version` (now 1)
  and `decisions` (the decision points to hand back; empty for most commands). Errors
  are `{"schema_version": 1, "error": {"code", "message", ...}}`.
- Fields are only added. An existing field does not change its meaning, type or name and
  is not removed, so read the fields you know and ignore the others.
- `kr run` / `kr gate` / `kr decide`: `ok` (every item passed), `concluded` (false while
  decision points wait), `passed`, `total`, `items` (each with `passed`, `tests` counts
  per outcome, `flaky`, `summary`, `xcresult`, `cases`, and `decisions`: the IDs of its
  decision points), `build`, `duration_ms`, `aborted`. An item with `kr_error` failed
  because kr itself did while running it: run it again, and report the error as a kr bug.
  One with `not_run` (why) failed, and no test of it is known to have started.
  With `kr run --only` (`--kind iPad` picks the simulator), an item is a test class (`kind`
  "tests") and `parts` says where it ran. A skip, a known issue or a pass on a retry fails
  it, no failure is run again (`notes` has the command that does), and it never exits 4.
  Every case has `failure` (why), `xcresult`, `log` and `attachments` [{name, file}]; a test
  without a result has the outcome "not_run". `evidence` is the run's directory; its
  `result.json` is this document. `disabled` are tests the scheme or test plan leaves out.
- `kr run --only … --xctestrun <file>` runs products you built: `build` has `xctestrun` and
  `products_hash` (of their content), and `identity.input_hash` is null. Do not build into
  that directory during the run: when the content changed, the part that was running fails
  (`products_changed` of its item says what happened) and those not started do not run.
- `TEST_RUNNER_<VAR>=… kr run …` sets `<VAR>` for the tests, as with `xcodebuild`. `--remote`
  does not pass your environment on.
- Exit codes: 0 passed, 1 failed, 2 bad arguments, 4 decision points pending (only
  check, run, gate and decide), 3 only `kr plan --exit-code` with work to do, 124
  `kr lock` / `kr pool lease` took the slot back (stall or max hold, ADR 0030).
- `kr queue`: each holder has `held_seconds`, `stall_after_seconds`,
  `max_hold_seconds` (null when off), `no_progress_seconds` (null before kr sampled
  it) and `suspected_stall` (no CPU progress for 2 minutes, or half its stall limit).
  An `orphan` (its kr was killed, the command still runs) also has `end_command`, a shell
  command that ends it, and `not_ended`, true if kr itself could not. A waiter that finds one
  it cannot end prints `{"not_ended": {slot, task, reason, end_command, retry_seconds}}` on
  stderr.
  `device_waiters` are the tasks waiting for a pool device: {project, task, pid, kind,
  device, waited_seconds}; `device` is null when any device of the kind will do. They
  hold no slot, are not in `waiters`, and have waited since they joined the queue.
- `kr report`: `reclaimed_slots` {count, stall, max_hold, by_waiter, held_ms, slots};
  `device_waits` {min_wait_ms, leases_without_wait_time, kinds: [{project, kind, device,
  leases, waits, waited_ms, max_waited_ms, unfinished, candidates, suggestion}]}. Its
  `waited_ms` adds up leases. `time` and each run have `device_wait_ms`, the part of
  `queued_ms` in which the run waited for a device: lanes waiting at once count once.
  `leases_without_wait_time` are leases by kr 0.1.8 or older, whose wait is unknown and
  sits in their running time.
- Events: `sim_leased` has `device_wait_ms` and `boot_ms` (the boot alone). Without
  `device_wait_ms` the event is from kr 0.1.8 or older and `boot_ms` contains the wait.
  `device_wait` is written when a wait starts, `device_unneeded` when a lane of a run
  left it because the other lanes had done the work. `slot_acquired` of a lease has
  `device_wait_ms` too, the part of its `waited_ms` spent waiting for a device.
