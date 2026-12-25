#!/usr/bin/env python3
"""从 Krill verify-app 的证据目录取出每条测试的耗时，写成 `kr simulate --arrivals --tests` 的输入。

    python3 -I named-tests-from-evidence.py <事件目录> <输出.json> <证据目录>...

证据目录是 build/VerifyApp/evidence 下的一次运行，用到里面的 tests.json 和 summary.json。
按设备名和起止时间对上事件里的租约；对不上的不写。只读，不改证据和事件。
"""
import json
import os
import sys
from datetime import datetime


def cases(node, target, out):
    kind = node.get("nodeType")
    if kind in ("UI test bundle", "Unit test bundle"):
        target = node["name"]
    if kind == "Test Case":
        if node.get("durationInSeconds") is not None:
            out.append({
                "id": f"{target}/{node.get('nodeIdentifier', node['name'])}",
                "duration_s": node["durationInSeconds"],
                "passed": node.get("result") == "Passed",
            })
        return
    for child in node.get("children", []):
        cases(child, target, out)


def leases(events):
    """设备 -> [(开始, 结束, 运行 ID)]，只取恰好一个租约的运行。"""
    runs = {}
    for name in sorted(os.listdir(events)):
        with open(os.path.join(events, name)) as lines:
            for line in lines:
                e = json.loads(line)
                runs.setdefault(e["run_id"], []).append(e)
    at = lambda e: datetime.fromisoformat(e["ts"].replace("Z", "+00:00")).timestamp()
    found = {}
    for run, of_run in runs.items():
        leased = [e for e in of_run if e["type"] == "sim_leased"]
        released = [e for e in of_run if e["type"] == "slot_released" and e["fields"]["resource"] == "sim"]
        if len(leased) == 1 and released:
            span = (at(leased[0]), at(released[-1]), run)
            found.setdefault(leased[0]["fields"]["device"], []).append(span)
    return found


def main(events, output, *evidence):
    by_device = leases(events)
    tests, unread, unmatched = {}, 0, 0
    for directory in evidence:
        try:
            with open(os.path.join(directory, "tests.json")) as f:
                results = json.load(f)
            with open(os.path.join(directory, "summary.json")) as f:
                summary = json.load(f)
            device = results["devices"][0]["deviceName"]
            span = (summary["startTime"], summary["finishTime"])
        except (OSError, ValueError, KeyError, IndexError):
            unread += 1
            continue
        runs = [r for a, b, r in by_device.get(device, []) if a - 2 <= span[0] and span[1] <= b + 2]
        if len(runs) != 1:
            unmatched += 1
            continue
        found = []
        for node in results["testNodes"]:
            cases(node, None, found)
        # 一个租约里可能先后跑了几次 xcodebuild。
        tests.setdefault(runs[0], []).extend(found)
    with open(output, "w") as f:
        json.dump(tests, f, ensure_ascii=False)
    print(f"{len(tests)} 个租约，{sum(map(len, tests.values()))} 条测试；"
          f"{unread} 份证据读不出，{unmatched} 份对不上租约")


if __name__ == "__main__":
    main(*sys.argv[1:])
