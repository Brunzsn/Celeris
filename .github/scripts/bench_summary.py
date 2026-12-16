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


def load_allocations(root: Path) -> dict[str, dict]:
    path = root / "allocations.json"
    if not path.is_file():
        return {}
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}
    out: dict[str, dict] = {}
    if not isinstance(data, list):
        return out
    for row in data:
        if not isinstance(row, dict):
            continue
        name = row.get("benchmark")
        if not isinstance(name, str):
            continue
        try:
            peak = row.get("peak_bytes")
            retained = row.get("retained_bytes")
            out[name] = {
                "allocations": int(row["allocations"]),
                "bytes": int(row["bytes"]),
                "reallocations": int(row["reallocations"]),
                "deallocations": int(row["deallocations"]),
                "peak_bytes": int(peak) if peak is not None else None,
                "retained_bytes": int(retained) if retained is not None else None,
            }
        except (KeyError, TypeError, ValueError):
            continue
    return out


def load_steps(root: Path) -> dict[str, dict]:
    path = root / "steps.json"
    if not path.is_file():
        return {}
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}
    out: dict[str, dict] = {}
    if not isinstance(data, list):
        return out
    for row in data:
        if not isinstance(row, dict):
            continue
        name = row.get("benchmark")
        if not isinstance(name, str):
            continue
        try:
            opcodes = row.get("opcodes", {})
            if not isinstance(opcodes, dict):
                opcodes = {}
            out[name] = {
                "steps": int(row["steps"]),
                "calls": int(row["calls"]),
                "method_calls": int(row["method_calls"]),
                "awaits": int(row["awaits"]),
                "opcodes": {str(k): int(v) for k, v in opcodes.items()},
            }
        except (KeyError, TypeError, ValueError):
            continue
    return out

def fmt_count(value: int | None) -> str:
    if value is None:
        return "—"
    return f"{value:,}"


def fmt_count_delta(delta: int | None) -> str:
    if delta is None:
        return "—"
    return f"{delta:+,}"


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


def allocation_section(
    input_allocations: dict[str, dict],
    output_allocations: dict[str, dict],
) -> list[str]:
    if not input_allocations and not output_allocations:
        return []
    lines: list[str] = ["## Allocations", ""]
    all_ids = sorted(set(input_allocations) | set(output_allocations))
    changed = []
    unchanged = 0
    new_count = 0
    removed_count = 0
    for bench_id in all_ids:
        base = input_allocations.get(bench_id)
        head = output_allocations.get(bench_id)
        if base is None:
            new_count += 1
            changed.append((bench_id, None, head))
        elif head is None:
            removed_count += 1
            changed.append((bench_id, base, None))
        elif base == head:
            unchanged += 1
        else:
            changed.append((bench_id, base, head))

    lines.append(
        f"- {len(changed)} changed, {unchanged} unchanged, {new_count} new, "
        f"{removed_count} removed ({len(all_ids)} tracked)"
    )
    lines.append("")
    if not changed:
        lines.append("Allocation counts are identical between input and output.")
        lines.append("")
    else:
        lines.append(
            "| Benchmark | Input allocs | Output allocs | Δ allocs | Input bytes | Output bytes | Δ bytes | Input peak | Output peak | Δ peak | Input retained | Output retained |"
        )
        lines.append("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|")
        for bench_id, base, head in changed:
            base_allocs = base["allocations"] if base else None
            head_allocs = head["allocations"] if head else None
            base_bytes = base["bytes"] if base else None
            head_bytes = head["bytes"] if head else None
            base_peak = base.get("peak_bytes") if base else None
            head_peak = head.get("peak_bytes") if head else None
            base_retained = base.get("retained_bytes") if base else None
            head_retained = head.get("retained_bytes") if head else None
            delta_allocs = (
                head_allocs - base_allocs
                if base_allocs is not None and head_allocs is not None
                else None
            )
            delta_bytes = (
                head_bytes - base_bytes
                if base_bytes is not None and head_bytes is not None
                else None
            )
            delta_peak = (
                head_peak - base_peak
                if base_peak is not None and head_peak is not None
                else None
            )
            lines.append(
                f"| `{bench_id}` | {fmt_count(base_allocs)} | {fmt_count(head_allocs)} | "
                f"{fmt_count_delta(delta_allocs)} | {fmt_count(base_bytes)} | "
                f"{fmt_count(head_bytes)} | {fmt_count_delta(delta_bytes)} | "
                f"{fmt_count(base_peak)} | {fmt_count(head_peak)} | "
                f"{fmt_count_delta(delta_peak)} | {fmt_count(base_retained)} | "
                f"{fmt_count(head_retained)} |"
            )
        lines.append("")

    display = output_allocations or input_allocations
    if display:
        top = sorted(
            display.items(),
            key=lambda item: (item[1]["bytes"], item[1]["allocations"]),
            reverse=True,
        )[:15]
        lines.append("<details>")
        lines.append("<summary>Largest allocation consumers</summary>")
        lines.append("")
        lines.append(
            "| Benchmark | Allocations | Bytes | Reallocations | Deallocations | Peak live | Retained |"
        )
        lines.append("|---|---:|---:|---:|---:|---:|---:|")
        for bench_id, row in top:
            lines.append(
                f"| `{bench_id}` | {fmt_count(row['allocations'])} | "
                f"{fmt_count(row['bytes'])} | {fmt_count(row['reallocations'])} | "
                f"{fmt_count(row['deallocations'])} | {fmt_count(row.get('peak_bytes'))} | "
                f"{fmt_count(row.get('retained_bytes'))} |"
            )
        lines.append("")
        lines.append("</details>")
        lines.append("")
    return lines


def top_opcodes(opcodes: dict[str, int], total: int, limit: int = 5) -> str:
    if not opcodes:
        return "—"
    denom = total if total > 0 else 1
    ordered = sorted(opcodes.items(), key=lambda item: (-item[1], item[0]))[:limit]
    return ", ".join(f"{name} {count / denom * 100.0:.1f}%" for name, count in ordered)


def opcode_changes(base: dict[str, int], head: dict[str, int], limit: int = 4) -> str:
    deltas: list[tuple[str, int]] = []
    for name in set(base) | set(head):
        delta = head.get(name, 0) - base.get(name, 0)
        if delta != 0:
            deltas.append((name, delta))
    if not deltas:
        return "—"
    deltas.sort(key=lambda item: (-abs(item[1]), item[0]))
    return ", ".join(f"{name} {delta:+,}" for name, delta in deltas[:limit])


def steps_section(
    input_steps: dict[str, dict],
    output_steps: dict[str, dict],
) -> list[str]:
    if not input_steps and not output_steps:
        return []
    lines: list[str] = ["## VM steps", ""]
    all_ids = sorted(set(input_steps) | set(output_steps))
    changed = []
    unchanged = 0
    new_count = 0
    removed_count = 0
    for bench_id in all_ids:
        base = input_steps.get(bench_id)
        head = output_steps.get(bench_id)
        if base is None:
            new_count += 1
            changed.append((bench_id, None, head))
        elif head is None:
            removed_count += 1
            changed.append((bench_id, base, None))
        elif base == head:
            unchanged += 1
        else:
            changed.append((bench_id, base, head))

    lines.append(
        f"- {len(changed)} changed, {unchanged} unchanged, {new_count} new, "
        f"{removed_count} removed ({len(all_ids)} tracked)"
    )
    lines.append("")
    if not changed:
        lines.append("VM step counts are identical between input and output.")
        lines.append("")
    else:
        lines.append(
            "| Benchmark | Input steps | Output steps | Δ steps | Δ calls | Δ method calls | Δ awaits | Opcode changes |"
        )
        lines.append("|---|---:|---:|---:|---:|---:|---:|---|")
        for bench_id, base, head in changed:
            base_steps = base["steps"] if base else None
            head_steps = head["steps"] if head else None
            delta_steps = (
                head_steps - base_steps
                if base_steps is not None and head_steps is not None
                else None
            )
            delta_calls = head["calls"] - base["calls"] if base and head else None
            delta_methods = (
                head["method_calls"] - base["method_calls"] if base and head else None
            )
            delta_awaits = head["awaits"] - base["awaits"] if base and head else None
            opcode_text = (
                opcode_changes(base.get("opcodes", {}), head.get("opcodes", {}))
                if base and head
                else "—"
            )
            lines.append(
                f"| `{bench_id}` | {fmt_count(base_steps)} | {fmt_count(head_steps)} | "
                f"{fmt_count_delta(delta_steps)} | {fmt_count_delta(delta_calls)} | "
                f"{fmt_count_delta(delta_methods)} | {fmt_count_delta(delta_awaits)} | "
                f"{opcode_text} |"
            )
        lines.append("")

    display = output_steps or input_steps
    if display:
        lines.append("<details>")
        lines.append(f"<summary>All step counts ({len(display)})</summary>")
        lines.append("")
        lines.append(
            "| Benchmark | Steps | Calls | Method calls | Awaits | Top opcodes |"
        )
        lines.append("|---|---:|---:|---:|---:|---|")
        for bench_id in sorted(display):
            row = display[bench_id]
            lines.append(
                f"| `{bench_id}` | {fmt_count(row['steps'])} | "
                f"{fmt_count(row['calls'])} | {fmt_count(row['method_calls'])} | "
                f"{fmt_count(row['awaits'])} | "
                f"{top_opcodes(row.get('opcodes', {}), row['steps'])} |"
            )
        lines.append("")
        lines.append("</details>")
        lines.append("")
    return lines

def single_allocation_section(allocations: dict[str, dict]) -> list[str]:
    if not allocations:
        return []
    lines: list[str] = ["## Allocations", ""]
    lines.append(
        f"- {len(allocations)} benchmarks tracked (per iteration, counting allocator; "
        f"peak live/retained bytes per measured region)"
    )
    lines.append("")
    lines.append("<details>")
    lines.append(f"<summary>All allocation counts ({len(allocations)})</summary>")
    lines.append("")
    lines.append(
        "| Benchmark | Allocations | Bytes | Reallocations | Deallocations | Peak live | Retained |"
    )
    lines.append("|---|---:|---:|---:|---:|---:|---:|")
    ordered = sorted(
        allocations.items(),
        key=lambda item: (-item[1]["bytes"], -item[1]["allocations"], item[0]),
    )
    for bench_id, row in ordered:
        lines.append(
            f"| `{bench_id}` | {fmt_count(row['allocations'])} | "
            f"{fmt_count(row['bytes'])} | {fmt_count(row['reallocations'])} | "
            f"{fmt_count(row['deallocations'])} | {fmt_count(row.get('peak_bytes'))} | "
            f"{fmt_count(row.get('retained_bytes'))} |"
        )
    lines.append("")
    lines.append("</details>")
    lines.append("")
    return lines


def build_single_markdown(
    output_results: dict[str, Result],
    output_allocs: dict[str, dict],
    output_steps: dict[str, dict],
    output_label: str,
    section_text: str,
    filter_text: str,
) -> str:
    lines: list[str] = []
    lines.append("# Levitas benchmark results")
    lines.append("")
    lines.append(f"- **Ref:** `{output_label}`")
    if section_text:
        lines.append(f"- **Section:** `{section_text}`")
    if filter_text:
        lines.append(f"- **Filter:** `{filter_text}`")
    lines.append(f"- **Summary:** {len(output_results)} benchmarks measured")
    lines.append("")

    if not output_results:
        lines.append("No benchmark timing results were found.")
        lines.append("")
    else:
        lines.append("<details>")
        lines.append(f"<summary>All benchmark timings ({len(output_results)})</summary>")
        lines.append("")
        lines.append("| Benchmark | Mean |")
        lines.append("|---|---:|")
        for bench_id in sorted(output_results):
            lines.append(f"| `{bench_id}` | {fmt_time(output_results[bench_id].mean_ns)} |")
        lines.append("")
        lines.append("</details>")
        lines.append("")

    if output_steps:
        lines.append("## VM steps")
        lines.append("")
        lines.append(
            f"- {len(output_steps)} benchmarks tracked (deterministic instruction counts, "
            f"one run per script)"
        )
        lines.append("")
        lines.append("<details>")
        lines.append(f"<summary>All step counts ({len(output_steps)})</summary>")
        lines.append("")
        lines.append(
            "| Benchmark | Steps | Calls | Method calls | Awaits | Top opcodes |"
        )
        lines.append("|---|---:|---:|---:|---:|---|")
        for bench_id in sorted(output_steps):
            row = output_steps[bench_id]
            lines.append(
                f"| `{bench_id}` | {fmt_count(row['steps'])} | "
                f"{fmt_count(row['calls'])} | {fmt_count(row['method_calls'])} | "
                f"{fmt_count(row['awaits'])} | "
                f"{top_opcodes(row.get('opcodes', {}), row['steps'])} |"
            )
        lines.append("")
        lines.append("</details>")
        lines.append("")
    lines.extend(single_allocation_section(output_allocs))
    return "\n".join(lines)


def build_markdown(
    input_results: dict[str, Result],
    output_results: dict[str, Result],
    input_allocs: dict[str, dict],
    output_allocs: dict[str, dict],
    input_steps: dict[str, dict],
    output_steps: dict[str, dict],
    input_label: str,
    output_label: str,
    filter_text: str,
    threshold: float,
    section_text: str = "",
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
    if section_text:
        lines.append(f"- **Section:** `{section_text}`")
    if filter_text:
        lines.append(f"- **Filter:** `{filter_text}`")
    lines.append(
        f"- **Summary:** {faster} faster, {slower} slower, {same} within "
        f"±{threshold:g}%, {new_count} new, {removed_count} removed "
        f"({len(counted)} compared)"
    )
    lines.append("")

    if not rows:
        lines.append("No benchmark timing results were found.")
        lines.append("")
        lines.extend(steps_section(input_steps, output_steps))
        lines.extend(allocation_section(input_allocs, output_allocs))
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

    lines.extend(steps_section(input_steps, output_steps))
    lines.extend(allocation_section(input_allocs, output_allocs))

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
    parser.add_argument(
        "--input",
        help="Criterion output directory for the input ref (omit for single-ref results)",
    )
    parser.add_argument("--output", required=True, help="Criterion output directory for the output ref")
    parser.add_argument("--input-label", default="input")
    parser.add_argument("--output-label", default="output")
    parser.add_argument("--section", default="")
    parser.add_argument("--filter", default="")
    parser.add_argument("--threshold", type=float, default=5.0, help="Delta percent treated as noise")
    parser.add_argument("--markdown", help="Write markdown to this file")
    args = parser.parse_args()

    output_results = load_results(Path(args.output))
    output_allocs = load_allocations(Path(args.output))
    output_steps = load_steps(Path(args.output))
    if args.input:
        input_results = load_results(Path(args.input))
        input_allocs = load_allocations(Path(args.input))
        input_steps = load_steps(Path(args.input))
        markdown = build_markdown(
            input_results,
            output_results,
            input_allocs,
            output_allocs,
            input_steps,
            output_steps,
            args.input_label,
            args.output_label,
            args.filter,
            args.threshold,
            args.section,
        )
    else:
        markdown = build_single_markdown(
            output_results,
            output_allocs,
            output_steps,
            args.output_label,
            args.section,
            args.filter,
        )
    if args.markdown:
        Path(args.markdown).write_text(markdown, encoding="utf-8")
    else:
        sys.stdout.write(markdown)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
