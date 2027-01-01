# Adding tools

There are three ways to extend Helix:

- **MCP server**: a separate program in any language. See [MCP servers](mcp_integration.md).
- **Skill**: a text file with instructions. See [Skills](skills.md).
- **Rust tool**: part of Helix itself, described here.

## Writing a tool in Rust

Tools implement the `Tool` trait in `src/tools/mod.rs`. Its main methods are:

```rust
use anyhow::Result;
use async_trait::async_trait;
use serde_json::Value;

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn parameters_schema(&self) -> Value;
    fn requires_confirmation(&self) -> bool { false }
    async fn call(&self, args: Value) -> Result<String>;
}
```

For example:

```rust
use crate::tools::Tool;
use anyhow::Result;
use async_trait::async_trait;
use serde_json::{Value, json};

pub struct AddTool;

#[async_trait]
impl Tool for AddTool {
    fn name(&self) -> &str { "add" }

    fn description(&self) -> &str {
        "Adds two numbers together. Requires 'a' and 'b' parameters."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "a": { "type": "number" },
                "b": { "type": "number" }
            },
            "required": ["a", "b"]
        })
    }

    // Return true if the tool changes something.
    fn requires_confirmation(&self) -> bool { false }

    async fn call(&self, args: Value) -> Result<String> {
        let a = args["a"].as_f64().ok_or_else(|| anyhow::anyhow!("'a' must be a number"))?;
        let b = args["b"].as_f64().ok_or_else(|| anyhow::anyhow!("'b' must be a number"))?;
        
        let sum = a + b;
        Ok(format!("Result: {}", sum))
    }
}
```

Register it in `build_tool_registry` in `src/cli/helpers.rs`:

```rust
registry.register(AddTool);
```
