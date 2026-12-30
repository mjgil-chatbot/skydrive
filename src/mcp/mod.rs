// 0BSD — see LICENSE.
//! §6/§11.2 stdio MCP bridge: thin stateless forwarder to the daemon socket.
//! Auto-starts the daemon when the socket is missing. stdout is JSON-RPC only.

use std::future::Future;
use std::sync::Arc;

use rmcp::model::{
    CallToolRequestParams, CallToolResult, Content, Implementation, InitializeResult, JsonObject,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerInfo, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ServerHandler, ServiceExt};
use serde_json::{Value, json};

use crate::api::*;
use crate::daemon::server;

fn schema(value: Value) -> Arc<JsonObject> {
    Arc::new(value.as_object().cloned().unwrap_or_default())
}

pub fn tool_definitions() -> Vec<Tool> {
    let point = json!({
        "oneOf": [
            {"type": "object", "properties": {"ref": {"type": "string"}}, "required": ["ref"]},
            {"type": "object", "properties": {
                "x": {"type": "number"}, "y": {"type": "number"},
                "space": {"type": "string", "enum": ["px", "norm"], "default": "px"}
            }, "required": ["x", "y"]}
        ]
    });
    let app_selector = json!({
        "type": "object",
        "properties": {
            "app": {"type": "string"},
            "bundle_id": {"type": "string", "description": "Preferred: selects exactly one app (e.g. com.mjgil.terminal)"},
            "name": {"type": "string"},
            "path": {"type": "string", "description": "Application bundle path (e.g. /Applications/Terminal.app)"},
            "pid": {"type": "integer"},
            "window_title": {"type": "string", "description": "Select one window of the app by case-insensitive title substring (use for multi-window apps)"},
            "window_id": {"type": "integer", "description": "Select one window of the app by platform window id from an earlier observe reply"}
        }
    });
    let action = json!({
        "type": "object",
        "description": "One action: {move:{target}} | {click:{target,button?,count?}} | {drag:{from,to,button?}} | {scroll:{target,dx,dy}} | {key:{chord}} | {hold:{chord,duration_ms}} | {release:{chord}} | {type:{text,delay_ms?}} | {focus:{ref}} | {press:{ref}} | {activate_app:{bundle_id?,path?,name?,app?,pid?}} | {open_app:{bundle_id?,path?,name?,app?,pid?}} | {wait:{ms}}",
        "properties": {
            "move": {"type": "object", "properties": {"target": point}},
            "click": {"type": "object", "properties": {"target": point, "button": {"type": "string", "enum": ["left", "right", "middle"]}, "count": {"type": "integer"}}},
            "drag": {"type": "object", "properties": {"from": point, "to": point, "button": {"type": "string"}}},
            "scroll": {"type": "object", "properties": {"target": point, "dx": {"type": "integer"}, "dy": {"type": "integer"}}},
            "key": {"type": "object", "properties": {"chord": {"type": "array", "items": {"type": "string"}}}},
            "hold": {"type": "object", "properties": {"chord": {"type": "array", "items": {"type": "string"}}, "duration_ms": {"type": "integer"}}},
            "release": {"type": "object", "properties": {"chord": {"type": "array", "items": {"type": "string"}}}},
            "type": {"type": "object", "properties": {"text": {"type": "string"}, "delay_ms": {"type": "integer"}}},
            "focus": {"type": "object", "properties": {"ref": {"type": "string"}}},
            "press": {"type": "object", "properties": {"ref": {"type": "string"}}},
            "activate_app": app_selector,
            "open_app": app_selector,
            "wait": {"type": "object", "properties": {"ms": {"type": "integer", "maximum": 2000}}}
        }
    });
    let observe_schema = json!({
        "type": "object",
        "properties": {
            "monitor_id": {"type": "string"},
            "roi": {"type": "object", "properties": {"x": {"type": "integer"}, "y": {"type": "integer"}, "width": {"type": "integer"}, "height": {"type": "integer"}}},
            "include_image": {"type": "boolean", "default": true},
            "include_semantics": {"type": "boolean", "default": true},
            "max_size": {"type": "array", "items": {"type": "integer"}, "minItems": 2, "maxItems": 2},
            "format": {"type": "string", "enum": ["png", "jpeg"]},
            "text_limit": {"type": "integer"},
            "app": {"type": "string", "description": "Walk this application's focused/main window instead of the ambient frontmost one (bundle id, name, or bundle path)"},
            "window_title": {"type": "string", "description": "With app: select one window by case-insensitive title substring (use when the app has several windows). Reply lists windows and focused_window.window_id."},
            "window_id": {"type": "integer", "description": "With app: select one window by platform window id from an earlier reply"},
            "ocr": {"type": "boolean", "description": "Run native on-device OCR (macOS Vision) on the captured frame and return recognized lines in ocr.lines ({text,confidence,bbox})"},
            "ocr_level": {"type": "string", "enum": ["accurate", "fast"], "description": "OCR recognition level (default accurate; fast is the ~60-100 ms path)"},
            "image": {"type": "string", "enum": ["always", "changed"], "description": "Image delivery mode: always (default) or changed (omit image_b64 and set image_unchanged:true when the view is identical to the previous observation); frame_hash is always returned when a frame was captured"},
            "crop_to_window": {"type": "boolean", "description": "With app: crop the returned image to the selected window's bounds (reported in image.roi_origin); cannot be combined with roi"}
        }
    });
    let act_schema = json!({
        "type": "object",
        "properties": {
            "action": action,
            "update": {"type": "array", "items": action, "maxItems": 12},
            "monitor_id": {"type": "string"},
            "return_observation": {"type": "boolean", "default": false},
            "verify": {"type": "boolean", "default": true},
            "stop_on_error": {"type": "boolean", "default": false},
            "app": {"type": "string", "description": "Activate this application (bundle id, name, or bundle path) before running the steps"},
            "window_title": {"type": "string", "description": "With app: activate/select this window by case-insensitive title substring"},
            "window_id": {"type": "integer", "description": "With app: activate/select this window by platform window id"},
            "dry_run": {"type": "boolean", "description": "Plan and validate every step without activating apps, injecting input or verifying; results carry plan and timings_ms"},
            "settle_ms": {"type": "integer", "description": "Wait before the return_observation capture (default 120, max 2000)"}
        }
    });
    let overlay_schema = json!({
        "type": "object",
        "properties": {
            "shapes": {"type": "array", "items": {"type": "object"}},
            "hover_to_clear": {"type": "boolean"},
            "auto_clear_ms": {"type": "integer"}
        }
    });
    vec![
        Tool::new(
            TOOL_OBSERVE,
            "Read the screen: fresh screenshot (image block) + accessibility element table + focused element + active_window/focused_window ({app,name,path,pid,title,bounds,layer,window_id,source}; check active_window.app before app-specific keys). Never acts. Use max_size:[1280,800] and format:\"jpeg\" for small frames; app:<bundle id|name|path> targets a specific application, and window_title/window_id select one window of a multi-window app (reply lists candidate windows; degraded carries semantics:multiple-windows / semantics:selected-window-not-frontmost). Input is refused with window_mismatch if it would reach a different window than the selected one.",
            schema(observe_schema),
        ),
        Tool::new(
            TOOL_ACT,
            "Submit one action or an ordered batch (<=12 steps) of mouse/keyboard/element/activate_app/open_app/wait actions. Returns landed, observed_change, per-step results[] (elapsed_ms, plan in dry_run, timings_ms), total elapsed_ms, active_window, and (with return_observation) a settle-delayed observation. app:<bundle id|name|path> activates that app first; add window_title/window_id to select one window of a multi-window app (raises it and verifies it is frontmost). open_app launches by bundle id (a name or path is resolved to one first). Steps fail with window_mismatch when input would reach a different window than the last app/window-targeted observe or act selected. dry_run:true validates and resolves every step and returns each step's plan without activating apps, injecting input or verifying.",
            schema(act_schema),
        ),
        Tool::new(
            TOOL_SESSION_STATUS,
            "Daemon status: phase, capabilities, degraded reasons, displays, held inputs, recording state.",
            schema(json!({"type": "object", "properties": {}})),
        ),
        Tool::new(
            TOOL_SESSION_STOP,
            "Release held keys/buttons and cancel the in-flight batch. Never stops the daemon.",
            schema(json!({"type": "object", "properties": {"scope": {"type": "string"}}})),
        ),
        Tool::new(
            TOOL_SESSION_RESUME,
            "Liveness probe; returns {can_accept_actions}. Idempotent, never clears state.",
            schema(json!({"type": "object", "properties": {}})),
        ),
        Tool::new(
            TOOL_OVERLAY_ANNOTATE,
            "Optional visual hint: shapes ([] clears); click-through, never in captures.",
            schema(overlay_schema),
        ),
        Tool::new(
            TOOL_RECORD_START,
            "Start (or return the active) local recording of observe/act events and frames.",
            schema(json!({"type": "object", "properties": {}})),
        ),
        Tool::new(
            TOOL_RECORD_STOP,
            "Stop the active recording; returns {id, dir, bytes, events, frames, dropped}.",
            schema(json!({"type": "object", "properties": {}})),
        ),
    ]
}

/// The ready-to-paste `mcpServers.skydrive` entry.
pub fn print_config() -> String {
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "skydrive".into());
    serde_json::to_string_pretty(&json!({
        "mcpServers": {
            "skydrive": {"command": exe, "args": ["mcp"]}
        }
    }))
    .unwrap_or_default()
}

fn to_call_result(name: &str, reply: Reply) -> CallToolResult {
    let mut value = reply.to_value();
    let image = value
        .get("image_b64")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mime = value
        .get("image_mime")
        .and_then(Value::as_str)
        .unwrap_or("image/png")
        .to_string();
    if let Some(obj) = value.as_object_mut() {
        obj.remove("image_b64");
        obj.remove("image_mime");
    }
    if name == TOOL_OBSERVE && reply.ok {
        let mut content = Vec::new();
        if let Some(b64) = image {
            content.push(Content::image(b64, mime));
        }
        content.push(Content::text(value.to_string()));
        CallToolResult::success(content)
    } else if reply.ok {
        CallToolResult::success(vec![Content::text(value.to_string())])
    } else {
        CallToolResult::error(vec![Content::text(value.to_string())])
    }
}

fn forward(name: &str, arguments: Option<JsonObject>) -> CallToolResult {
    let args = match arguments {
        Some(map) => Value::Object(map),
        None => json!({}),
    };
    if !MCP_TOOLS.contains(&name) {
        let err = ApiError::bad_request(format!("unknown tool: {name}"));
        return CallToolResult::error(vec![Content::text(
            json!({"ok": false, "error": err}).to_string(),
        )]);
    }
    match server::request(name, args) {
        Ok(reply) => to_call_result(name, reply),
        Err(err) => CallToolResult::error(vec![Content::text(
            json!({"ok": false, "error": err}).to_string(),
        )]),
    }
}

#[derive(Clone, Copy)]
pub struct SkyDriveMcp;

impl ServerHandler for SkyDriveMcp {
    fn get_info(&self) -> ServerInfo {
        InitializeResult::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("skydrive", VERSION))
            .with_instructions(
                "SkyDrive gives desktop eyes and hands: desktop_observe (screenshot + active_window + focused_window + accessibility elements), desktop_act (mouse/keyboard/element actions, activate_app/open_app/wait), session_status, session_stop, session_resume, overlay_annotate, record_start, record_stop. Coordinates: screenshot pixels (§5), normalized 0-1, or element refs from the last observe. Every observe reply includes active_window {app,name,pid,title,bounds,layer,window_id,source}; verify its app before sending app-specific shortcuts. Multi-window apps: select the window with window_title or window_id (reply lists windows and focused_window.window_id); input is refused with window_mismatch if it would land in a different window. Prefer max_size:[1280,800] and format:\"jpeg\" for full-screen observations.",
            )
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, rmcp::ErrorData>> + Send + '_ {
        std::future::ready(Ok(ListToolsResult::with_all_items(tool_definitions())))
    }

    fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CallToolResult, rmcp::ErrorData>> + Send + '_ {
        let name = request.name.to_string();
        let arguments = request.arguments;
        let result = tokio::task::block_in_place(move || forward(&name, arguments));
        std::future::ready(Ok(result))
    }
}

/// Run the stdio MCP bridge until the host closes stdin.
pub fn run() -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()?;
    runtime.block_on(async {
        let service = SkyDriveMcp.serve(rmcp::transport::io::stdio()).await?;
        service.waiting().await?;
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}
