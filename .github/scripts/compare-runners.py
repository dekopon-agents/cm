"""Time the same checks twice and write the comparison on the second runner."""

import contextlib
import json
import os
import re
import subprocess
import time

CHECKS = {
    "Rust": """
        if ! command -v rustup >/dev/null; then
            curl -fsSL https://sh.rustup.rs | sh -s -- -y --default-toolchain none
        fi
        rustup toolchain install
    """,
    "Format": "cargo fmt --all --check",
    "Clippy": "cargo clippy --workspace --all-targets --locked -- -D warnings",
    "Tests": "cargo test --workspace --locked --no-fail-fast --color never",
}


def measure():
    start = float(os.environ["START"])
    times = {"Checkout": f"{time.time() - start:.1f}s"}
    failed = None  # Setup or compilation may fail before any tests run.
    success = True
    os.environ["PATH"] = os.path.expanduser("~/.cargo/bin") + ":" + os.environ["PATH"]
    for name, command in CHECKS.items():
        print(f"::group::{name}", flush=True)
        before = time.monotonic()
        with subprocess.Popen(
            ["bash", "-eo", "pipefail", "-c", command],
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
        ) as proc:
            target, failures = "", []
            for line in proc.stdout:
                print(line, end="")
                if name != "Tests":
                    continue
                # Keep the test executable's name, dropping its build hash.
                if match := re.match(r"\s*Running .*\(.*/([^/]+)-[0-9a-f]+\)", line):
                    target = match[1] + "::"
                if match := re.fullmatch(r"test (.+) \.\.\. FAILED", line.strip()):
                    failures.append(target + match[1])
        times[name] = f"{time.monotonic() - before:.1f}s"
        print("::endgroup::")
        if name == "Tests" and (not proc.returncode or failures):
            failed = failures
        if proc.returncode:
            times[name] += " FAILED"
            success = False
            if name == "Rust":
                break
    times["Total"] = f"{time.time() - start:.1f}s"
    return {"load": os.environ["LOAD"], "times": times, "failed": failed}, success


def summary(own, hosted):
    print("| | Our own runner | GitHub |")
    print("|---|---|---|")
    print(f"| Starting load (1 min) | {own['load']} | {hosted['load']} |")
    for step in ["Checkout", *CHECKS, "Total"]:
        cells = [r["times"].get(step, "skipped") for r in (own, hosted)]
        print(f"| {step} | {cells[0]} | {cells[1]} |")

    print("\n### Failed tests\n")
    if own["failed"] is None or hosted["failed"] is None:
        print("Incomplete comparison. See the job logs.\n")
        groups = [("Our own runner", own["failed"]), ("GitHub", hosted["failed"])]
    else:
        a, b = set(own["failed"]), set(hosted["failed"])
        groups = [("Our own runner only", a - b), ("GitHub only", b - a), ("Both", a & b)]
    for label, tests in groups:
        names = "Unknown" if tests is None else ", ".join(f"`{t}`" for t in sorted(tests))
        print(f"- **{label}**", names or "None")


if __name__ == "__main__":
    result, success = measure()
    if "OWN_RESULT" in os.environ:
        saved = os.environ["OWN_RESULT"]
        own = json.loads(saved) if saved else {"load": "Unknown", "times": {}, "failed": None}
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as out, contextlib.redirect_stdout(out):
            summary(own, result)
    else:
        with open(os.environ["GITHUB_OUTPUT"], "a") as out:
            print("result=" + json.dumps(result), file=out)
    raise SystemExit(not success)
