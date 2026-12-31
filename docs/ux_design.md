# Helix Terminal UI Design

This document describes the terminal UI system used in `src/cli/repl.rs` and `src/core/engine.rs`.

---

## 1. Dynamic Layout

All UI element widths are computed dynamically at runtime during each stream cycle from the active terminal column count. Rather than hardclamping at a maximum of 110 columns, the layout dynamically adjusts:

```rust
let terminal_width = console::Term::stdout()
    .size_checked()
    .map(|(_, cols)| cols as usize)
    .unwrap_or(80);

let content_width = terminal_width.saturating_sub(8).max(40);
```

- **`terminal_width`**: Actual terminal columns, queried live.
- **`content_width`**: The writable area inside a box. Scales to full screen on large monitors, with a minimum fallback to 40.
- **Outer box width**: `content_width + 8` characters.

### Raw Mode & Stdin Event Loop
The REPL uses a native `crossterm` event loop instead of synchronous blocking reads.
- **`RawModeGuard`**: An RAII guard that manages the raw terminal transition. It automatically disables raw mode upon drop (even during panic) to prevent terminal state leakage.
- **Input editor (`src/cli/editor.rs`)**: The text and cursor live in `Buffer`; `layout` wraps them by display width, so wide characters and multi-line input keep the cursor in place. Suggestions for `/` commands and `@` files appear below the input.
- **Bracketed Paste**: Enabled via `crossterm::event::EnableBracketedPaste`, allowing multi-line code blocks to be pasted without executing intermediate lines.
- **Carriage Returns**: In raw mode, all newline operations must print carriage returns (`\r\n`) to prevent diagonal cascading text.

---

## 2. Box Math

Given `content_width = W`:

| Element | Width formula |
|---------|--------------|
| Top border dashes | `W - title.len()` |
| Content row padding | `format!("  {:W$}  ", line)` → `W + 4` chars |
| Bottom border dashes | `W + 4` |
| Outer box total | `W + 8` |

### Rounded corners

All boxes use Unicode rounded box-drawing corners for a clean console layout. Indentation is exactly 2 spaces:

```
  ╭── Label ────────────────────────╮
  │  content here                   │
  ╰────────── [Elapsed: X.XXs] ─────╯
```

### Avoiding ANSI color bleed on headers

The top border is printed as **separate `print!` calls** — never as a single nested `format!`. This prevents the inner `\x1b[0m` reset from the styled label from stripping the border color applied to the trailing dashes:

```rust
// CORRECT — three separate calls
print!("  ");
print!("{}", border_color.apply_to("╭── "));
print!("{}", header_color.apply_to(title));
println!("{}", border_color.apply_to(format!(" {}╮", "─".repeat(dashes_count))));

// WRONG — inner reset bleeds into trailing dashes
println!("{}", border_color.apply_to(format!("╭── {} {}╮",
    header_color.apply_to(title),   // emits \x1b[0m, resets border_color
    "─".repeat(dashes_count)        // now renders in terminal default white
)));
```

---

## 3. Color Tokens

### Startup banner (`src/cli/helpers.rs :: print_banner`)

| Element | Color | Description |
|---------|-------|-------------|
| Logo | Cyan (Bold) | Adaptive cyan |
| Labels (model, workspace, …) and key hints | Dimmed | Muted text |
| Values | Default | Shortened to the terminal width |

### User Input box (`src/cli/repl.rs`)

| Element | Color | Description |
|---------|-------|-------------|
| Border / corners | Blue | Standard blue |
| Header label `You` | Blue (Bold) | Bold blue |
| Body text | Default | Terminal default text |

### Agent Response box (`src/cli/repl.rs`)

| Element | Color | Description |
|---------|-------|-------------|
| Border / corners | Yellow | Standard yellow |
| Header label `Helix` | Yellow (Bold) | Bold yellow |
| Elapsed timer label | Yellow (Bold) | Bold yellow (same as header) |

### Spinner (`src/cli/repl.rs`)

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

## 4. Word Wrapping & Markdown Rendering

We use a hybrid approach to balance streaming response indicators with high-fidelity markdown rendering:

- **Buffer and Spin**: During token generation, tokens are buffered into a complete response string while displaying an async tick spinner (`⠋ thinking...`).
- **Markdown Formatting**: When token generation completes, the full response is rendered via `termimad` (using a default responsive terminal skin) to wrap text to `content_width` and handle rich formatting (bold, lists, headers, code blocks).
- **ANSI-Aware Border Alignment**: The rendered lines (containing ANSI formatting escape sequences) are parsed line-by-line. We use `console::strip_ansi_codes` to determine each line's actual display width, ensuring spaces are padded correctly and the box's borders stay aligned.

---

## 5. Post-Response Telemetry Format

All post-box telemetry is sent via the `\x1b[T` token prefix through the streaming channel and printed *after* the response box closes. The intended visual layout is:

```
  ╰──────────────── [Elapsed: 6.18s] ─────────────────╯

  ◆ Memory: Found 5 relevant workspace memories
  ▲ Code was changed but not tested
```

**Rules for all telemetry messages:**
- Indent with 2 spaces (`"  "`).
- Use a single character bullet/symbol prefix, not box-drawing characters (no `│`, `└`, `┌`).
- No trailing horizontal dashes or separators — these visually anchor to nothing after the box has closed.

---

## 6. Agent Loop Counter

The engine can run up to `max_iterations` (default: 20) tool-use iterations per turn. The spinner shows the current one:

```
  ⠋ Working (step 3)...
```

Each tool call also prints one line describing it. Lines from subagents start with the name of the agent. Text typed during the turn replaces the spinner line until it is sent.

The counter gives developers visibility into agentic behavior without overwhelming regular users with implementation detail.

---

## 7. Verification Footnote

If a turn changed code and no test, build or similar command ran afterwards, or the last one failed, a yellow `▲` line says so. Nothing is shown when the change was checked or no code changed.

---

## 8. Approval Prompts & Security Redaction

- **Contents**: Shell calls show the command, file edits show a diff, a swarm shows its plan.
- **Keys**: `y` approves once, `a` approves what the prompt names for the rest of the session, `n` or `Esc` declines. After declining you can type what Helix should do instead; `Enter` alone stops the turn.
- **Redaction (`redact_secrets`)**: Masks known credential formats (API keys, GitHub/GitLab/Slack/AWS/Hugging Face tokens, JWTs, private keys) and assignments such as `DB_PASSWORD=...`. All other text, including whitespace, is unchanged.
- **Spinner**: Nothing else draws on the screen while a prompt is open.
