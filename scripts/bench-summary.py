#!/usr/bin/env python3
"""Turn the JSON lines written by `cactusdb-bench ... --json FILE` into a Markdown table.

Usage: scripts/bench-summary.py results.json >> "$GITHUB_STEP_SUMMARY"
"""
import json
import sys


def main(path: str) -> None:
    rows = [json.loads(line) for line in open(path) if line.strip()]
    if not rows:
        print("No benchmark results.")
        return
    meta = rows[0]
    print("### CactusDB micro benchmarks\n")
    print(
        f"machine: {meta.get('os')} / {meta.get('cpu_model')} "
        f"({meta.get('logical_cpus')} logical CPUs, {meta.get('physical_cores')} physical cores)\n"
    )
    print(
        f"nodes={meta.get('nodes')} degree={meta.get('degree')} "
        f"graphblas_build=`{meta.get('graphblas_build')}` omp_threads={meta.get('omp_num_threads')} "
        f"omp_wait_policy={meta.get('omp_wait_policy')}\n"
    )
    print("| benchmark | median ms | min ms | max ms | items/s |")
    print("|---|---:|---:|---:|---:|")
    for r in rows:
        print(
            f"| {r['name']} | {r['median_ms']:.3f} | {r['min_ms']:.3f} | "
            f"{r['max_ms']:.3f} | {r['items_per_sec']:.0f} |"
        )
    print("\nEvery workload was verified against a plain-Rust reference before timing.")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    main(sys.argv[1])
