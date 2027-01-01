# Skills

A skill is a text file with instructions that the model can load when a task needs them. For rules that always apply to a project, use `AGENTS.md` instead.

## Adding a skill

Create a `.md` or `.txt` file in the skills directory and restart Helix:

| System | Directory |
|---|---|
| Linux | `~/.local/share/helix/skills/` |
| macOS | `~/Library/Application Support/com.helix.helix/skills/` |
| Windows | `%APPDATA%\helix\helix\data\skills\` |

For example, `rust_guidelines.md`:

```markdown
Use standard library error types in small command-line tools.
Do not add dependencies unless asked.
```

Keep each file to one subject and give it a clear name, because the model chooses by name.

## How it works

The model lists skills with `list_available_tools_and_skills` and loads one with `load_tool_or_skill`. A loaded skill is sent with every model call until it is unloaded. Skills that are not loaded use no tokens.
