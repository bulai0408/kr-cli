#!/bin/bash
# 提交前的检查。本机和 CI 都跑这一份：
#   scripts/check.sh                                  依次跑 fmt、clippy、test
#   scripts/check.sh fmt | clippy | test              只跑一项
#   scripts/check.sh test -p kr --test lock <用例名>  test 后面的参数原样交给 cargo test
# 在 macOS 上，测试只在沙箱里跑，只能给沙箱内的进程发信号；起不了沙箱就不跑。
set -euo pipefail
cd "$(dirname "$0")/.."

case "${1-all} $#" in
    "all "[01] | "fmt 1" | "clippy 1" | "test "*) ;;
    *)
        echo "usage: scripts/check.sh [fmt | clippy | test [cargo test arguments]]" >&2
        exit 2
        ;;
esac

# 编译和测试能占满机器：先经已安装的 kr 拿一个 light 名额，拿到后 kr 再起一遍这个脚本。
# 外层已经拿着 light 时，kr 不再排队，直接跑。没有 kr 的机器（CI）也直接跑。
if [[ -z "${CHECK_SH_QUEUED:-}" ]]; then
    if command -v kr >/dev/null; then
        export CHECK_SH_QUEUED=1
        exec kr lock light --task "kr-cli check${*:+ $*}" -- "$BASH" scripts/check.sh "$@"
    fi
    echo "scripts/check.sh: kr is not on PATH, running without a light slot" >&2
fi
unset CHECK_SH_QUEUED

run() {
    echo "==> $*" >&2
    "$@"
}

step=${1-all}
[[ $# -eq 0 ]] || shift

# kr 会结束进程，写错的测试或改坏的代码曾经结束过整台机器上用户的程序。
sandbox=()
if [[ ($step == all || $step == test) && $(uname) == Darwin ]]; then
    sandbox=(sandbox-exec -p '(version 1)(allow default)(deny signal)(allow signal (target same-sandbox))')
    # 沙箱外的一个进程，只用来试：先在这里试，再由 crates/kr/tests/sandbox.rs 试。
    sleep 7200 </dev/null >/dev/null 2>&1 &
    export CHECK_SH_OUTSIDE=$!
    trap 'kill "$CHECK_SH_OUTSIDE" 2>/dev/null || true' EXIT
    # 沙箱起不来，或起来了却拦不住信号，都不是 0。
    if ! "${sandbox[@]}" /bin/sh -c 'if kill -0 "$1" 2>/dev/null; then exit 1; fi' sh "$CHECK_SH_OUTSIDE"; then
        echo "scripts/check.sh: cannot keep the tests in a sandbox (sandbox-exec failed, or this shell is in one already); not running them" >&2
        exit 1
    fi
fi
if [[ $step == all || $step == fmt ]]; then run cargo fmt --check; fi
if [[ $step == all || $step == clippy ]]; then run cargo clippy --all-targets -- -D warnings; fi
if [[ $step == all || $step == test ]]; then run ${sandbox[@]+"${sandbox[@]}"} cargo test "$@"; fi
