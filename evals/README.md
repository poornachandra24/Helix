# Helix evals

28 small tasks, mostly Python with some Rust, that measure whether a change to the harness helps or hurts: bug fixes, features, refactorings, finding things, following project rules and ignoring injected instructions. Each starts from its own files and is graded by a hidden check.

```bash
python3 evals/run.py --validate                                   # check the tasks, no model needed
python3 evals/run.py --model qwen2.5-coder:7b --ollama            # local Ollama
python3 evals/run.py --model NAME --api-base URL --jobs 4         # OpenAI-compatible API
```

Build first with `cargo build --release`, or point `--helix` at another binary. You need Python 3 and git, and `cargo` for the `rust_*` tasks.

**Comparing two versions or settings:** pass flags for `helix run` after `--`, and save the results:

```bash
python3 evals/run.py --model M --out base.json
python3 evals/run.py --model M --out noreflect.json -- --no-reflection
```

To compare a single agent with a swarm: `--only three_modules -- --swarm`.

Results vary between runs. With 28 tasks, a difference of one or two is noise; repeat the runs before drawing conclusions.

**Safety:** tasks run with `--yes`, so commands written by the model execute on your machine. Use `--sandbox docker` to contain them.

**Adding a task:** append to `tasks.py` and run `--validate`. The check must fail on the starting files and pass with the reference solution.
