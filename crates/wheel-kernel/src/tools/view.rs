// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

//! What an agent sees of a tool node's operations.
//!
//! A pure projection of a [`ToolConfig`](wheel_board::ToolConfig) into the
//! JSON schema an agent is offered: only the fields it may supply, only the
//! enabled operations. It lives in the kernel rather than in the API's
//! `tool_routes` because the MCP server needs the same view, and both the API
//! and the MCP server sit above the kernel — so the view has to be below both.

/// The operations an agent can call, with only the fields it may supply.
pub fn agent_view(tool: &str, cfg: &wheel_board::ToolConfig) -> Vec<serde_json::Value> {
    cfg.operations
        .iter()
        .filter(|o| o.enabled)
        .map(|o| {
            let mut properties = serde_json::Map::new();
            let mut required = Vec::new();
            for p in o.agent_params() {
                let mut schema = p
                    .schema
                    .clone()
                    .unwrap_or(serde_json::json!({"type": "string"}));
                if let (Some(obj), Some(d)) = (schema.as_object_mut(), p.description.as_ref()) {
                    obj.entry("description")
                        .or_insert_with(|| serde_json::json!(d));
                }
                properties.insert(p.name.clone(), schema);
                if p.required {
                    required.push(p.name.clone());
                }
            }
            serde_json::json!({
                "id": o.id,
                "name": o.mcp_name(tool),
                "method": o.method.as_str(),
                "path": o.path,
                "summary": o.summary,
                "input_schema": {
                    "type": "object",
                    "properties": properties,
                    "required": required,
                },
            })
        })
        .collect()
}
