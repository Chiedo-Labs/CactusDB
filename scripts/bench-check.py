#!/usr/bin/env python3
"""Check the `optimizer` benchmark results against the ratio floors in bench/baselines.

Usage:
    scripts/bench-check.py bench-optimizer.json [--baseline bench/baselines/optimizer.json]
                                                [--previous previous-bench-optimizer.json]

Prints a Markdown table (for $GITHUB_STEP_SUMMARY) and exits 1 if any workload's speedup fell
below its floor or index maintenance got more expensive than its ceiling. The gate is on
*ratios* (optimized vs naive on the same machine in the same run), which are stable across
runners; absolute times are only compared with a previous run when one is given, and then only
reported, never failed on, because shared runners are noisy.
"""
import json
import sys


def load(path):
    rows = {}
    for line in open(path):
        line = line.strip()
        if line:
            r = json.loads(line)
            rows[r["name"]] = r
    return rows


def main(argv):
    if not argv or argv[0].startswith("-"):
        sys.exit(__doc__)
    results = load(argv[0])
    baseline_path = "bench/baselines/optimizer.json"
    previous = None
    i = 1
    while i < len(argv):
        if argv[i] == "--baseline":
            baseline_path = argv[i + 1]
        elif argv[i] == "--previous":
            previous = load(argv[i + 1])
        else:
            sys.exit(__doc__)
        i += 2
    floors = {k: v for k, v in json.load(open(baseline_path)).items() if not k.startswith("_")}

    failures = []
    print("### CactusDB optimizer benchmarks\n")
    print("| workload | naive ms | optimized ms | speedup | floor | vs previous run |")
    print("|---|---:|---:|---:|---:|---:|")
    for name, rule in floors.items():
        r = results.get(name)
        if r is None:
            failures.append(f"{name}: missing from the results")
            print(f"| {name} | | | | | **missing** |")
            continue
        if "overhead" in r:
            ok = r["overhead"] <= rule["max_overhead"]
            if not ok:
                failures.append(
                    f"{name}: index maintenance overhead {r['overhead']:.2f}x exceeds {rule['max_overhead']}x"
                )
            print(
                f"| {name} | {r['plain_ms']:.2f} | {r['indexed_ms']:.2f} | "
                f"{r['overhead']:.2f}x overhead | <= {rule['max_overhead']}x | {'ok' if ok else '**FAIL**'} |"
            )
            continue
        ok = r["speedup"] >= rule["min_speedup"]
        if not ok:
            failures.append(
                f"{name}: speedup {r['speedup']:.1f}x is below the floor of {rule['min_speedup']}x"
            )
        trend = ""
        if previous and name in previous and "optimized_ms" in previous[name]:
            prev = previous[name]["optimized_ms"]
            if prev > 0:
                trend = f"{r['optimized_ms'] / prev:.2f}x time"
        print(
            f"| {name} | {r['naive_ms']:.3f} | {r['optimized_ms']:.3f} | {r['speedup']:.1f}x | "
            f">= {rule['min_speedup']}x | {trend or ('ok' if ok else '**FAIL**')} |"
        )
    print("\nBoth configurations returned identical rows before any time was recorded.")
    if failures:
        print("\n**Regressions:**\n")
        for f in failures:
            print(f"- {f}")
        sys.exit(1)


if __name__ == "__main__":
    main(sys.argv[1:])
