# Terminal interface

For contributors who work on the code in `src/cli/`.

| File | Contents |
|---|---|
| `editor.rs` | Input line: editing, history, suggestions |
| `steer.rs` | Keyboard input while a turn runs |
| `repl/mod.rs` | Main loop |
| `repl/commands.rs`, `repl/completion.rs` | Slash commands and suggestions |
| `repl/printer.rs` | Live answer, spinner and notes |
| `repl/display.rs` | Boxes, headings and tables |

## Layout

```
  ╭── Helix ────────────────────────╮
  │  content here                   │
  ╰────────── [Elapsed: X.XXs] ─────╯

  ◆ Memory: Found 5 relevant workspace memories
  ▲ Code was changed but not tested
```

- Boxes are as wide as the terminal. `content_width()` is the number of columns minus 8, and at least 40.
- Padding is computed from the display width without color codes, so wide characters stay aligned.
- Notes appear below the box, are indented by two spaces and start with one symbol.
- While the answer arrives, it is shown as plain text. When it is complete, it is replaced by formatted Markdown, unless it has already scrolled off the screen.
- The spinner shows the current step, as in `Thinking (step 3)`. Each tool call prints one line. Lines from a swarm start with the name of the agent.

## Colors

| Element | Color |
|---|---|
| Your request: border and label `You` | Blue |
| Answer: border, label `Helix` and timer | Yellow |
| Logo and spinner | Cyan |
| Memory note `◆` | Cyan, or dimmed if nothing was found |
| Testing note `▲` | Yellow |
| Labels, key hints and token usage | Dimmed |

## Raw mode

- `RawMode` switches the terminal to raw mode and back when it is dropped, even after a panic.
- In raw mode, print `\r\n` instead of `\n`.
- Bracketed paste is on, so pasted lines do not run one by one.

The engine and tools report to the display through `Progress` (`src/core/progress.rs`). Text from the model is never treated as a display command.

## Approval prompts

- The prompt shows the command, the diff or the plan of a swarm.
- `y` approves once. `a` approves until you quit. `n` or `Esc` declines, and you can then type what to do instead.
- Prompts mask only well-known key formats (`redact_known_tokens`), so no part of a command is hidden. Logs mask more (`redact_secrets`).
- Keys are ignored until you stop typing, so you cannot approve something by accident.
