#!/usr/bin/env python3
"""Build a markdown delta summary from two Criterion output trees."""

from __future__ import annotations

import argparse
import json
import os
import sys
from dataclasses import dataclass
from pathlib import Path


@dataclass
class Result:
    bench_id: str
    mean_ns: float


def load_results(root: Path) -> dict[str, Result]:
    results: dict[str, Result] = {}
    if not root.is_dir():
        return results
    for dirpath, dirnames, filenames in os.walk(root):
        if "estimates.json" not in filenames or Path(dirpath).name != "new":
            continue
        estimates_path = Path(dirpath) / "estimates.json"
        try:
            estimates = json.loads(estimates_path.read_text(encoding="utf-8"))
            mean = estimates["mean"]["point_estimate"]
        except (OSError, ValueError, KeyError, TypeError):
            continue
        directory_name = Path(dirpath).parent.relative_to(root).as_posix()
        benchmark_path = Path(dirpath) / "benchmark.json"
        bench_id = directory_name
        if benchmark_path.is_file():
            try:
                benchmark = json.loads(benchmark_path.read_text(encoding="utf-8"))
                bench_id = benchmark.get("full_id") or benchmark.get("title") or directory_name
            except (OSError, ValueError):
                pass
        results[bench_id] = Result(bench_id=bench_id, mean_ns=float(mean))
    return results


def fmt_time(ns: float | None) -> str:
    if ns is None:
        return "—"
    if ns >= 1e9:
        return f"{ns / 1e9:.3f} s"
    if ns >= 1e6:
        return f"{ns / 1e6:.3f} ms"
    if ns >= 1e3:
        return f"{ns / 1e3:.2f} us"
    return f"{ns:.1f} ns"


def fmt_delta(delta_pct: float | None) -> str:
    if delta_pct is None:
        return "—"
    return f"{delta_pct:+.2f}%"


def status_for(delta_pct: float | None, threshold: float) -> str:
    if delta_pct is None:
        return "n/a"
    if abs(delta_pct) < threshold:
        return "~same"
    return "slower" if delta_pct > 0 else "faster"


def delta_cell(delta_pct: float | None, threshold: float) -> str:
    if delta_pct is None:
        return "—"
    status = status_for(delta_pct, threshold)
    if status == "slower":
        icon = "🔴 "
    elif status == "faster":
        icon = "🟢 "
    else:
        icon = "⚪ "
    return f"{icon}{delta_pct:+.2f}%"


def build_markdown(
    input_results: dict[str, Result],
    output_results: dict[str, Result],
    input_label: str,
    output_label: str,
    filter_text: str,
    threshold: float,
) -> str:
    all_ids = sorted(set(input_results) | set(output_results))
    rows = []
    for bench_id in all_ids:
        base = input_results.get(bench_id)
        head = output_results.get(bench_id)
        delta_pct = None
        if base is not None and head is not None and base.mean_ns > 0:
            delta_pct = (head.mean_ns - base.mean_ns) / base.mean_ns * 100.0
        if base is None:
            status = "new"
        elif head is None:
            status = "removed"
        else:
            status = status_for(delta_pct, threshold)
        rows.append(
            {
                "id": bench_id,
                "input": base.mean_ns if base else None,
                "output": head.mean_ns if head else None,
                "delta": delta_pct,
                "status": status,
            }
        )

    counted = [row for row in rows if row["status"] in {"faster", "slower", "~same"}]
    faster = sum(1 for row in counted if row["status"] == "faster")
    slower = sum(1 for row in counted if row["status"] == "slower")
    same = sum(1 for row in counted if row["status"] == "~same")
    new_count = sum(1 for row in rows if row["status"] == "new")
    removed_count = sum(1 for row in rows if row["status"] == "removed")

    lines: list[str] = []
    lines.append("# Levitas benchmark comparison")
    lines.append("")
    lines.append(f"- **Input (baseline):** `{input_label}`")
    lines.append(f"- **Output (candidate):** `{output_label}`")
    if filter_text:
        lines.append(f"- **Filter:** `{filter_text}`")
    lines.append(
        f"- **Summary:** {faster} faster, {slower} slower, {same} within "
        f"±{threshold:g}%, {new_count} new, {removed_count} removed "
        f"({len(counted)} compared)"
    )
    lines.append("")

    if not rows:
        lines.append("No benchmark results were found.")
        lines.append("")
        return "\n".join(lines)

    compared = [row for row in rows if row["delta"] is not None]
    regressions = sorted(
        (row for row in compared if row["delta"] is not None and row["delta"] > 0),
        key=lambda row: row["delta"],
        reverse=True,
    )[:15]
    improvements = sorted(
        (row for row in compared if row["delta"] is not None and row["delta"] < 0),
        key=lambda row: row["delta"],
    )[:15]

    lines.append("## Largest regressions")
    lines.append("")
    if regressions:
        lines.append("| Benchmark | Input | Output | Δ |")
        lines.append("|---|---:|---:|---:|")
        for row in regressions:
            lines.append(
                f"| `{row['id']}` | {fmt_time(row['input'])} | "
                f"{fmt_time(row['output'])} | {delta_cell(row['delta'], threshold)} |"
            )
    else:
        lines.append("None.")
    lines.append("")

    lines.append("## Largest improvements")
    lines.append("")
    if improvements:
        lines.append("| Benchmark | Input | Output | Δ |")
        lines.append("|---|---:|---:|---:|")
        for row in improvements:
            lines.append(
                f"| `{row['id']}` | {fmt_time(row['input'])} | "
                f"{fmt_time(row['output'])} | {delta_cell(row['delta'], threshold)} |"
            )
    else:
        lines.append("None.")
    lines.append("")

    lines.append("<details>")
    lines.append(f"<summary>All benchmark deltas ({len(rows)})</summary>")
    lines.append("")
    lines.append("| Benchmark | Input | Output | Δ | Status |")
    lines.append("|---|---:|---:|---:|---|")
    for row in rows:
        lines.append(
            f"| `{row['id']}` | {fmt_time(row['input'])} | {fmt_time(row['output'])} | "
            f"{delta_cell(row['delta'], threshold)} | {row['status']} |"
        )
    lines.append("")
    lines.append("</details>")
    lines.append("")
    return "\n".join(lines)


def main() -> int:
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(encoding="utf-8")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--input", required=True, help="Criterion output directory for the input ref")
    parser.add_argument("--output", required=True, help="Criterion output directory for the output ref")
    parser.add_argument("--input-label", default="input")
    parser.add_argument("--output-label", default="output")
    parser.add_argument("--filter", default="")
    parser.add_argument("--threshold", type=float, default=1.0, help="Delta percent treated as noise")
    parser.add_argument("--markdown", help="Write markdown to this file")
    args = parser.parse_args()

    input_results = load_results(Path(args.input))
    output_results = load_results(Path(args.output))
    markdown = build_markdown(
        input_results,
        output_results,
        args.input_label,
        args.output_label,
        args.filter,
        args.threshold,
    )
    if args.markdown:
        Path(args.markdown).write_text(markdown, encoding="utf-8")
    else:
        sys.stdout.write(markdown)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
