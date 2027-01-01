# Helix Terminal UI Design

This document describes the terminal interface.

| File in `src/cli/` | Contents |
| --- | --- |
| `editor.rs` | Input line: editing, history, suggestions |
| `steer.rs` | Keyboard while a turn runs |
| `repl/mod.rs` | The loop: read, run, summarize |
| `repl/commands.rs`, `completion.rs` | Slash commands, their list and suggestions |
| `repl/printer.rs` | Live answer, spinner and notes |
| `repl/display.rs` | Boxes, headings and tables |

---

## 1. Dynamic Layout

Boxes are as wide as the terminal, asked again for every line, so resizing takes effect at once. `content_width()` is the number of columns minus 8 for borders and padding, and at least 40.

### Raw Mode & Stdin Event Loop
The REPL uses a native `crossterm` event loop instead of synchronous blocking reads.
- **`RawMode`**: An RAII guard that manages the raw terminal transition. It automatically disables raw mode upon drop (even during panic) to prevent terminal state leakage.
- **Input editor (`src/cli/editor.rs`)**: The text and cursor live in `Buffer`; `layout` wraps them by display width, so wide characters and multi-line input keep the cursor in place. Suggestions for `/` commands and `@` files appear below the input.
- **Bracketed Paste**: Enabled via `crossterm::event::EnableBracketedPaste`, allowing multi-line code blocks to be pasted without executing intermediate lines.
- **Carriage Returns**: In raw mode, all newline operations must print carriage returns (`\r\n`) to prevent diagonal cascading text.

---

## 2. Box Math

Given `content_width = W`, every line of a box is `W + 6` columns wide after an indentation of two. Padding is computed from the display width, without color codes, so wide characters such as `日本語` stay aligned. `display.rs` has a test for this.

### Rounded corners

All boxes use Unicode rounded box-drawing corners for a clean console layout. Indentation is exactly 2 spaces:

```
  ╭── Label ────────────────────────╮
  │  content here                   │
  ╰────────── [Elapsed: X.XXs] ─────╯
```

---

## 3. Color Tokens

### Startup banner (`src/cli/helpers.rs :: print_banner`)

| Element | Color | Description |
|---------|-------|-------------|
| Logo | Cyan (Bold) | Adaptive cyan |
| Labels (model, workspace, …) and key hints | Dimmed | Muted text |
| Values | Default | Shortened to the terminal width |

### Your request

| Element | Color | Description |
|---------|-------|-------------|
| Border / corners | Blue | Standard blue |
| Header label `You` | Blue (Bold) | Bold blue |
| Body text | Default | Terminal default text |

### Answer

| Element | Color | Description |
|---------|-------|-------------|
| Border / corners | Yellow | Standard yellow |
| Header label `Helix` | Yellow (Bold) | Bold yellow |
| Elapsed timer label | Yellow (Bold) | Bold yellow (same as header) |

### Spinner

| Element | Color | Description |
|---------|-------|-------------|
| Spinner frame | Cyan (Bold) | Cyan frame |
| Spinner suffix text | Dimmed | Dimmed/grey text |

### Post-response footnotes (`src/core/engine.rs`)

| Element | Color | Description |
|---------|-------|-------------|
| Memory bullet `◆` | Cyan | Soft cyan |
| Memory no-match bullet `◇` | Dimmed | Dim grey |
| Verification warning `▲` | Yellow | Terminal yellow |
| Token usage | Dimmed | Dim grey |

---

## 4. The Answer

- **While it arrives**, text is shown in an open box and wrapped at spaces. A spinner shows what is running before that and between steps.
- **When it is complete**, the box is replaced by the same text rendered as Markdown with `termimad`. An answer that has already scrolled off the screen stays as it is, because it cannot be replaced.

The engine and the tools report with `Progress` (`src/core/progress.rs`): text, reasoning, status, notes, busy and idle. Text from the model can never be mistaken for a signal.

---

## 5. Notes

Notes that arrive while the box is open are printed below it:

```
  ╰──────────────── [Elapsed: 6.18s] ─────────────────╯

  ◆ Memory: Found 5 relevant workspace memories
  ▲ Code was changed but not tested
```

**Rules for notes:**
- Indent with 2 spaces (`"  "`).
- Use a single character bullet/symbol prefix, not box-drawing characters (no `│`, `└`, `┌`).
- No trailing horizontal dashes or separators — these visually anchor to nothing after the box has closed.

---

## 6. Agent Loop Counter

The engine can run up to `max_iterations` (20 in the terminal, 30 in `helix run`) tool-use iterations per turn. The spinner shows the current one:

```
  ⠋ Thinking (step 3)
```

Each tool call also prints one line describing it. Lines from subagents start with the name of the agent. Text typed during the turn replaces the spinner line until it is sent.

---

## 7. Verification Footnote

If a turn changed code and no test, build or similar command ran afterwards, or the last one failed, a yellow `▲` line says so. Nothing is shown when the change was checked or no code changed.

---

## 8. Approval Prompts & Security Redaction

- **Contents**: Shell calls show the command, file edits show a diff, a swarm shows its plan.
- **Keys**: `y` approves once, `a` approves what the prompt names for the rest of the session, `n` or `Esc` declines. After declining you can type what Helix should do instead; `Enter` alone stops the turn.
- **Approval prompts (`redact_known_tokens`)**: Mask only keys in well-known formats. Masking more could hide the part of a command that you have to judge.
- **Logs (`redact_secrets`)**: Mask known credential formats (API keys, GitHub/GitLab/Slack/AWS/Hugging Face tokens, JWTs, private keys) and assignments such as `DB_PASSWORD=...`. All other text, including whitespace, is unchanged.
- **Spinner**: Nothing else draws on the screen while a prompt is open.
