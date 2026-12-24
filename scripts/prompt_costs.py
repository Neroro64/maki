import argparse
import json
import subprocess
from pathlib import Path


def measure(binary):
    def prompt(*args):
        return subprocess.check_output([binary, "--no-plugins", "prompt", *args])

    tools = json.loads(prompt("--tools", "--costs"))
    costs = {f"Prompt: {role}": len(prompt(role)) for role in ("system", "research", "general")}
    costs["Tools: initial"] = tools["initial_bytes"]
    costs["Tools: all eager"] = tools["eager_bytes"]
    costs.update({f"Initial: {name}": size for name, size in tools["initial_tool_bytes"].items()})
    costs.update({f"Deferred: {row['name']}": tools["eager_tool_bytes"][row["name"]]
                  for row in tools["definitions"] if row["deferred"]})
    return costs


def main():
    parser = argparse.ArgumentParser(description="Report prompt and tool schema byte budgets without inference")
    parser.add_argument("binary", type=Path)
    parser.add_argument("--baseline", type=Path)
    parser.add_argument("--save", type=Path)
    args = parser.parse_args()
    costs = measure(args.binary.resolve())
    baseline = json.loads(args.baseline.read_text(encoding="utf-8")) if args.baseline else {}
    print("### Model-facing costs\n\nUTF-8 bytes, not billed tokens. Deferred definitions are excluded from initial cost.\n")
    print("| Component | Bytes | Change |\n|---|---:|---:|")
    for key in dict.fromkeys([*costs, *baseline]):
        size = costs.get(key, 0)
        delta = f"{size - baseline.get(key, 0):+d}" if baseline else ""
        print(f"| {key} | {size} | {delta} |")
    if args.save:
        args.save.write_text(json.dumps(costs, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
