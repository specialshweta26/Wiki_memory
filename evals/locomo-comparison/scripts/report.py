#!/usr/bin/env python3
"""Summarise LOCOMO results for several backends into one table.

  report.py <label>=<results dir> ...   (dir holds locomo_results_*.json)

Prints J score (judge-labelled CORRECT share) per LOCOMO category and
overall, median / p95 retrieval latency, and the average characters of
retrieved text the answerer saw. Writes the same as JSON and Markdown
next to the first results dir's parent (comparison.json / comparison.md).
"""
import glob
import json
import os
import statistics
import sys

ORDER = [("single_hop", "Single-hop"), ("multi_hop", "Multi-hop"),
         ("open_domain", "Open-domain"), ("temporal", "Temporal")]
ALIASES = {"single-hop": "single_hop", "single_hop": "single_hop",
           "multi-hop": "multi_hop", "multi_hop": "multi_hop",
           "open-domain": "open_domain", "open_domain": "open_domain",
           "temporal": "temporal"}


def latest(path):
    files = sorted(glob.glob(os.path.join(path, "locomo_results_*.json")))
    if not files:
        sys.exit(f"no locomo_results_*.json in {path}")
    return files[-1]


def pct(values, q):
    values = sorted(values)
    return values[min(len(values) - 1, int(round(q * (len(values) - 1))))]


def summarise(path):
    data = json.load(open(latest(path)))
    meta = data["metadata"]
    label = meta["top_k_cutoffs"][0]
    by_cat = {key: [] for key, _ in ORDER}
    lat, chars = [], []
    for e in data["evaluations"]:
        cut = e.get("cutoff_results", {}).get(label, {})
        cat = ALIASES.get(e.get("category_name", "").lower().replace(" ", "_"))
        if cat:
            by_cat[cat].append(cut.get("score", 0.0) >= 0.5)
        lat.append(e["retrieval"]["search_latency_ms"])
        chars.append(cut.get("context_chars", 0))
    allv = [v for vs in by_cat.values() for v in vs]
    return {
        "questions": len(allv),
        "categories": {k: {"n": len(v), "j": 100 * sum(v) / len(v) if v else None} for k, v in by_cat.items()},
        "overall": 100 * sum(allv) / len(allv) if allv else None,
        "latency_ms_median": statistics.median(lat) if lat else None,
        "latency_ms_p95": pct(lat, 0.95) if lat else None,
        "context_chars_avg": statistics.mean(chars) if chars else None,
        "settings": {k: meta.get(k) for k in ("answerer_model", "judge_model", "top_k", "chunk_size",
                                              "context_char_budget", "date_in_content", "backend")},
    }


def main():
    runs = dict(arg.split("=", 1) for arg in sys.argv[1:])
    rows = {label: summarise(path) for label, path in runs.items()}
    head = ["System"] + [name for _, name in ORDER] + ["Overall", "Latency p50 (ms)", "Latency p95 (ms)", "Avg context chars", "Questions"]
    lines = ["| " + " | ".join(head) + " |", "|" + "---|" * len(head)]
    for label, r in rows.items():
        j = lambda v: "–" if v is None else f"{v:.1f}"  # noqa: E731
        cells = [label] + [j(r["categories"][k]["j"]) for k, _ in ORDER] + [
            f"**{r['overall']:.1f}**", f"{r['latency_ms_median']:.0f}", f"{r['latency_ms_p95']:.0f}",
            f"{r['context_chars_avg']:.0f}", str(r["questions"])]
        lines.append("| " + " | ".join(cells) + " |")
    ns = next(iter(rows.values()))["categories"]
    lines.append("")
    lines.append("Questions per category: " + ", ".join(f"{name} {ns[k]['n']}" for k, name in ORDER))
    table = "\n".join(lines)
    print(table)
    out = os.path.dirname(os.path.abspath(next(iter(runs.values()))))
    json.dump(rows, open(os.path.join(out, "comparison.json"), "w"), indent=2)
    open(os.path.join(out, "comparison.md"), "w").write(table + "\n")
    print(f"\nwritten: {out}/comparison.md, comparison.json")


if __name__ == "__main__":
    main()
