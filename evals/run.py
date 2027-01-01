#!/usr/bin/env python3
"""Run Helix on small coding tasks and report how many it solves.

    python3 evals/run.py --validate                         # check the tasks themselves, no model
    python3 evals/run.py --model qwen2.5-coder:7b --ollama  # a local Ollama model
    python3 evals/run.py --model M --api-base URL           # OpenAI-compatible, key in OPENAI_API_KEY
    python3 evals/run.py --model M ... -- --no-reflection   # pass flags to `helix run`

Tasks run with --yes: model-written commands execute on this machine unless --sandbox docker is given.
"""
import argparse
import concurrent.futures
import json
import os
import pathlib
import signal
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(pathlib.Path(__file__).parent))
from tasks import TASKS  # noqa: E402

ROOT = pathlib.Path(__file__).resolve().parent.parent


def write_files(root, files):
    for name, text in files.items():
        path = root / name
        if text is None:
            path.unlink()
        else:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text)


def passes(root, check):
    """Run the hidden check in the workspace. Returns (passed, last line of output)."""
    env = {**os.environ, "PYTHONPATH": str(root), "PYTHONDONTWRITEBYTECODE": "1"}
    try:
        p = subprocess.run([sys.executable, "-c", check], cwd=root, env=env, timeout=30,
                           capture_output=True, text=True)
    except subprocess.TimeoutExpired:
        return False, "check timed out"
    return p.returncode == 0, (p.stderr.strip().splitlines() or [""])[-1]


def validate(tasks):
    def problem_with(t):
        with tempfile.TemporaryDirectory() as d:
            root = pathlib.Path(d)
            write_files(root, t["files"])
            before, _ = passes(root, t["check"])
            write_files(root, t["solution"])
            after, why = passes(root, t["check"])
        return "passes without a solution" if before else "" if after else f"solution fails: {why}"

    with concurrent.futures.ThreadPoolExecutor(os.cpu_count() // 2 or 1) as pool:
        problems = list(pool.map(problem_with, tasks))
    bad = 0
    for t, problem in zip(tasks, problems):
        bad += bool(problem)
        print(f"{'BAD' if problem else 'ok ':4}{t['id']:22}{problem}")
    print(f"\n{len(tasks) - bad}/{len(tasks)} tasks are valid")
    return bad == 0


def config(args):
    quote = json.dumps  # JSON strings are valid TOML strings
    lines = [
        'active_provider = "Eval"', f"active_model = {quote(args.model)}",
        f"sandbox_mode = {quote(args.sandbox)}",
    ]
    if args.context_window:
        lines.append(f"context_window_override = {args.context_window}")
    kind = "ollama_native" if args.ollama else "open_ai_compatible"
    lines += ["[[providers]]", 'name = "Eval"', f"base_url = {quote(args.api_base)}",
              f'api_format = "{kind}"']
    return "\n".join(lines) + "\n"


def run_task(t, args):
    with tempfile.TemporaryDirectory(prefix="helix-eval-") as d:
        base = pathlib.Path(d)
        work, home = base / "work", base / "home"
        work.mkdir()
        (home / "config").mkdir(parents=True)
        (home / "config" / "config.toml").write_text(config(args))
        write_files(work, t["files"])
        for git in (["init", "-q"], ["add", "-A"],
                    ["-c", "user.name=eval", "-c", "user.email=eval@localhost", "commit", "-qm", "start"]):
            subprocess.run(["git", *git], cwd=work, check=True)
        trajectory = base / "trajectory.json"
        cmd = [args.helix, "run", t["prompt"], "--yes", "--no-memory",
               "--output-trajectory", str(trajectory), *args.helix_args]
        env = {**os.environ, "HELIX_HOME": str(home)}
        if args.ollama:  # keys in the environment must not reach a local server
            env = {k: v for k, v in env.items() if not k.endswith("_API_KEY")}
        for name in ("HELIX_API_BASE", "OPENAI_BASE_URL", "HELIX_MODEL"):
            env.pop(name, None)
        start = time.time()
        timed_out = False
        with open(base / "log", "w") as log:
            p = subprocess.Popen(cmd, cwd=work, env=env, stdin=subprocess.DEVNULL, stdout=log,
                                 stderr=subprocess.STDOUT)
            try:
                p.wait(args.timeout)
            except subprocess.TimeoutExpired:
                timed_out = True
                p.send_signal(signal.SIGINT)  # lets Helix stop its own children
                try:
                    p.wait(15)
                except subprocess.TimeoutExpired:
                    p.kill()
                    p.wait()
        seconds = time.time() - start
        ok, why = passes(work, t["check"])
        info = json.loads(trajectory.read_text()) if trajectory.exists() else {}
        if args.keep:
            out = pathlib.Path(args.keep)
            out.mkdir(parents=True, exist_ok=True)
            (out / f"{t['id']}.log").write_text((base / "log").read_text())
            if trajectory.exists():
                (out / f"{t['id']}.json").write_text(trajectory.read_text())
    usage = info.get("usage", {})
    note = "" if ok else "timed out" if timed_out else info.get("error") or why
    return dict(id=t["id"], passed=ok, seconds=round(seconds, 1), steps=info.get("steps"),
                tokens_in=usage.get("input", 0), tokens_out=usage.get("output", 0),
                tools=info.get("tools", []), verification=info.get("verification"), note=note)


def main():
    argv = sys.argv[1:]
    split = argv.index("--") if "--" in argv else len(argv)
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--validate", action="store_true", help="check the tasks and exit")
    ap.add_argument("--model")
    ap.add_argument("--api-base")
    ap.add_argument("--ollama", action="store_true", help="use Ollama's native API")
    ap.add_argument("--context-window", type=int)
    ap.add_argument("--sandbox", default="local", choices=["local", "docker", "worktree"])
    ap.add_argument("--only", help="comma-separated task ids")
    ap.add_argument("--jobs", type=int, default=1)
    ap.add_argument("--timeout", type=int, default=300, help="seconds per task")
    ap.add_argument("--helix", default=str(ROOT / "target/release/helix"))
    ap.add_argument("--keep", help="directory for logs and trajectories")
    ap.add_argument("--out", help="write results as JSON")
    ap.add_argument("--min-solved", type=int, default=0, help="exit with 1 if fewer tasks are solved")
    args = ap.parse_args(argv[:split])
    args.helix_args = argv[split + 1:]

    tasks = TASKS
    if args.only:
        wanted = args.only.split(",")
        unknown = set(wanted) - {t["id"] for t in TASKS}
        if unknown:
            ap.error(f"unknown tasks: {', '.join(sorted(unknown))}")
        tasks = [t for t in TASKS if t["id"] in wanted]
    if args.validate:
        sys.exit(not validate(tasks))
    if not args.model:
        ap.error("--model is required")
    args.api_base = args.api_base or ("http://localhost:11434" if args.ollama else "https://api.openai.com/v1")
    args.helix = str(pathlib.Path(args.helix).resolve())

    results = []
    with concurrent.futures.ThreadPoolExecutor(args.jobs) as pool:
        for r in pool.map(lambda t: run_task(t, args), tasks):
            results.append(r)
            print(f"{'PASS' if r['passed'] else 'FAIL'}  {r['id']:22}{r['seconds']:>6}s  "
                  f"steps {r['steps'] or '-':<4} {r['note'][:90]}", flush=True)
    solved = sum(r["passed"] for r in results)
    total = lambda key: sum(r[key] or 0 for r in results)  # noqa: E731
    print(f"\n{solved}/{len(results)} solved, {total('tokens_in')} tokens in, "
          f"{total('tokens_out')} out, {total('steps')} steps")
    if args.out:
        summary = dict(model=args.model, helix_args=args.helix_args, solved=solved, results=results)
        pathlib.Path(args.out).write_text(json.dumps(summary, indent=2))
    if solved < args.min_solved:
        sys.exit(f"Fewer than {args.min_solved} tasks were solved.")


if __name__ == "__main__":
    main()
