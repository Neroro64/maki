#!/usr/bin/env python3
"""Run the offline continuation benchmark in a fresh process for every sample."""

import argparse
import json
import math
import os
import statistics
import subprocess
import sys
from pathlib import Path

METRICS = ("load_ns", "restore_ns", "display_ns", "continuation_ns", "request_construction_ns")
INVARIANTS = ("messages", "requests", "tool_calls", "final_messages")
FORMAT = 1


def positive_int(value):
    number = int(value)
    if number <= 0:
        raise argparse.ArgumentTypeError("must be positive")
    return number


def nonnegative_float(value):
    number = float(value)
    if not math.isfinite(number) or number < 0:
        raise argparse.ArgumentTypeError("must be a finite nonnegative number")
    return number


def summarize(samples):
    if not samples:
        raise ValueError("no benchmark samples")
    first = samples[0]
    if first.get("format") != FORMAT:
        raise ValueError("unsupported benchmark sample format")
    for sample in samples:
        if sample.get("format") != FORMAT or any(sample.get(key) != first.get(key) for key in INVARIANTS):
            raise ValueError("benchmark workload changed between samples")
        if any(not isinstance(sample.get(key), int) or sample[key] < 0 for key in METRICS + INVARIANTS + ("session_bytes", "request_bytes_total")):
            raise ValueError("missing or invalid benchmark metric")
    return {
        "format": FORMAT,
        "workload": {key: first[key] for key in INVARIANTS},
        "samples": len(samples),
        "median_ns": {key: statistics.median(sample[key] for sample in samples) for key in METRICS},
        "median_request_bytes": statistics.median(sample["request_bytes_total"] for sample in samples),
        "runs": samples,
    }


def compare(current, baseline, max_regression_pct):
    if not math.isfinite(max_regression_pct) or max_regression_pct < 0:
        raise ValueError("regression threshold must be finite and nonnegative")
    if baseline.get("format") != FORMAT or current.get("format") != FORMAT:
        raise ValueError("unsupported report format")
    if baseline.get("workload") != current.get("workload"):
        raise ValueError("baseline workload differs from current workload")
    before_bytes = baseline.get("median_request_bytes")
    after_bytes = current.get("median_request_bytes")
    if not isinstance(before_bytes, (int, float)) or not isinstance(after_bytes, (int, float)):
        raise TypeError("missing request byte median")
    if not math.isfinite(before_bytes) or not math.isfinite(after_bytes) or before_bytes <= 0 or after_bytes <= 0:
        raise ValueError("invalid request byte median")
    regressions = {}
    for metric in METRICS:
        before = baseline.get("median_ns", {}).get(metric)
        after = current.get("median_ns", {}).get(metric)
        if not isinstance(before, (int, float)) or not isinstance(after, (int, float)):
            raise TypeError(f"missing {metric} median")
        if not math.isfinite(before) or not math.isfinite(after) or before <= 0 or after < 0:
            raise ValueError(f"invalid {metric} median")
        if after > before * (1 + max_regression_pct / 100):
            regressions[metric] = (after / before - 1) * 100
    return regressions


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", help="path to compiled continuation benchmark executable")
    parser.add_argument("--messages", type=positive_int, default=10_000)
    parser.add_argument("--runs", type=positive_int, default=5)
    parser.add_argument("--baseline", help="compare medians against this JSON report")
    parser.add_argument("--max-regression-pct", type=nonnegative_float, default=20.0)
    parser.add_argument("--output", help="write report to this file instead of stdout")
    args = parser.parse_args()
    if args.messages > 100_000 or args.messages % 4:
        parser.error("--messages must be divisible by 4 and at most 100000")
    environment = os.environ.copy()
    environment["MAKI_DISABLE_AUTOCOMPACT"] = "1"
    samples = []
    try:
        for _ in range(args.runs):
            result = subprocess.run(
                [args.binary, str(args.messages)],
                check=True,
                capture_output=True,
                text=True,
                encoding="utf-8",
                env=environment,
            )
            samples.append(json.loads(result.stdout))
        report = summarize(samples)
        if args.baseline:
            with open(args.baseline, encoding="utf-8") as source:
                baseline = json.load(source)
            report["regressions_pct"] = compare(report, baseline, args.max_regression_pct)
            report["request_bytes_change_pct"] = (
                report["median_request_bytes"] / baseline["median_request_bytes"] - 1
            ) * 100
        rendered = json.dumps(report, indent=2, sort_keys=True) + "\n"
        if args.output:
            if args.baseline and Path(args.output).resolve() == Path(args.baseline).resolve():
                raise ValueError("output must not overwrite the baseline")
            with open(args.output, "w", encoding="utf-8") as target:
                target.write(rendered)
        else:
            sys.stdout.write(rendered)
        return 1 if report.get("regressions_pct") else 0
    except (OSError, TypeError, ValueError, subprocess.CalledProcessError) as error:
        print(f"benchmark failed: {error}", file=sys.stderr)
        if isinstance(error, subprocess.CalledProcessError) and error.stderr:
            print(error.stderr, file=sys.stderr, end="")
        return 2


if __name__ == "__main__":
    sys.exit(main())
