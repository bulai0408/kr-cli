#!/bin/bash
# scripts/sandbox.sh <程序> [参数…]：在沙箱里跑，只能给沙箱内的进程发信号。
# cargo 起的程序都经过它（.cargo/config.toml）；直接执行编出来的测试程序时自己加上。
# kr 会结束进程，写错的测试或改坏的代码曾经结束过用户的几乎所有程序。
set -euo pipefail
profile='(version 1)(allow default)(deny signal)(allow signal (target same-sandbox))'

# 先从沙箱里给外面的这个脚本发信号 0。沙箱起不来，或起来了却拦不住，都不跑。
if ! sandbox-exec -p "$profile" /bin/sh -c 'if kill -0 "$1" 2>/dev/null; then exit 1; fi' sh $$; then
    echo "scripts/sandbox.sh: cannot keep signals in a sandbox (sandbox-exec failed, or this shell is in one already); not running $1" >&2
    exit 1
fi
exec sandbox-exec -p "$profile" "$@"
