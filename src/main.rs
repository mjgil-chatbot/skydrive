// 0BSD — see LICENSE.
//! `skydrive` CLI: daemon, mcp bridge, observe, act, status, doctor, self-check,
//! events, record, replay.

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use serde_json::{Value, json};

use skydrive::api::*;

// macOS malloc caches multi-MB PNG/base64 buffers in its large zone and grows RSS
// ~5-10 MB per observe; jemalloc with decay 0 returns freed pages promptly.
#[cfg(target_os = "macos")]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[cfg(target_os = "macos")]
#[allow(non_upper_case_globals)]
#[unsafe(export_name = "_rjem_malloc_conf")]
pub static malloc_conf: &[u8] = b"dirty_decay_ms:0,muzzy_decay_ms:0\0";
use skydrive::config::Config;
use skydrive::daemon::server;
use skydrive::paths;
use skydrive::record::reader;
use skydrive::record::replay::{self, FrameMode, ReplayOptions};

#[derive(Parser)]
#[command(
    name = "skydrive",
    version,
    about = "Minimal desktop eyes & hands for rust-chatbot (0BSD)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Hidden OCR helper worker (spawned by the daemon; not a user command)
    #[command(name = "__ocr", hide = true)]
    OcrWorker,
    /// Daemon lifecycle: start | stop --final | status | run | install
    Daemon {
        #[command(subcommand)]
        cmd: DaemonCmd,
    },
    /// stdio MCP server bridging to the daemon
    Mcp {
        /// Print the ready-to-paste mcpServers.skydrive JSON entry and exit
        #[arg(long)]
        print_config: bool,
        /// Accepted for compatibility; the bridge never touches the desktop itself
        #[arg(long)]
        headless: bool,
    },
    /// One-shot observation (fresh screenshot + semantics)
    Observe {
        #[arg(long)]
        json: bool,
        /// Write the screenshot PNG to this file
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long)]
        monitor: Option<String>,
        /// ROI as x,y,width,height in screenshot pixels
        #[arg(long)]
        roi: Option<String>,
        #[arg(long)]
        no_image: bool,
        #[arg(long)]
        no_semantics: bool,
        /// Downscale cap as WxH
        #[arg(long)]
        max_size: Option<String>,
        /// Image format: png or jpeg (default: [observe] format from config, png)
        #[arg(long)]
        format: Option<String>,
        /// Walk this application's focused/main window (bundle id or name)
        #[arg(long)]
        app: Option<String>,
        /// With --app: select a specific window by title substring (case-insensitive)
        #[arg(long)]
        window_title: Option<String>,
        /// With --app: select a specific window by platform window id
        #[arg(long)]
        window_id: Option<u64>,
        /// Run on-device OCR (macOS Vision) and include recognized lines in the reply
        #[arg(long)]
        ocr: bool,
        /// OCR recognition level: accurate (default) or fast
        #[arg(long)]
        ocr_level: Option<String>,
        /// Image delivery mode: always (default) or changed (skip unchanged frames)
        #[arg(long)]
        image: Option<String>,
        /// With --app: crop the image to the selected window's bounds
        #[arg(long)]
        crop_to_window: bool,
    },
    /// One-shot action: JSON action object or {"action":...}/{"update":[...]}
    Act {
        action: String,
        /// Print machine-readable JSON (always the default for act)
        #[arg(long)]
        json: bool,
    },
    /// Event ring: last 512 SessionFacts
    Events {
        #[arg(long)]
        jsonl: bool,
        #[arg(long)]
        json: bool,
        #[arg(long, default_value_t = 0)]
        after: u64,
        /// Read the persisted event log instead of the live ring
        #[arg(long)]
        from_log: bool,
        /// With --from-log: how many trailing lines to show (0 = all)
        #[arg(long, default_value_t = 100)]
        tail: usize,
    },
    /// Recording: start | stop | status
    Record {
        #[command(subcommand)]
        cmd: RecordCmd,
    },
    /// Replay a recording (never touches the desktop)
    Replay {
        /// Recording directory, id, or unique id prefix
        recording: String,
        #[arg(long)]
        json: bool,
        /// Pace the text table by the recorded timestamps (1.0 = real time, 2.0 = twice as fast)
        #[arg(long)]
        speed: Option<f64>,
        #[arg(long, default_value = "on-change")]
        frames: String,
        #[arg(long)]
        open: bool,
    },
    /// Permissions, display, socket, capabilities, measured latency
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// Strictly offline checks (no capture, no daemon)
    SelfCheck {
        #[arg(long)]
        json: bool,
    },
    /// Daemon status (shortcut for `daemon status`)
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Internal: macOS HUD helper process spawned by the daemon
    #[command(name = "__hud", hide = true)]
    HudHelper {
        #[arg(long, default_value = "top-right")]
        anchor: String,
    },
    /// macOS permissions: request (pop the prompts / add to System Settings) or status
    Permissions {
        #[command(subcommand)]
        cmd: PermissionsCmd,
    },
}

#[derive(Subcommand)]
enum PermissionsCmd {
    /// Prompt for Screen Recording + Accessibility so skydrive appears in System Settings
    Request {
        #[arg(long)]
        json: bool,
    },
    /// Show current permission state and remediation hints (no prompt)
    Status {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum DaemonCmd {
    /// Idempotently start the daemon
    Start {
        #[arg(long)]
        foreground: bool,
        #[arg(long)]
        log: Option<String>,
    },
    /// The only way to stop the daemon for good
    Stop {
        #[arg(long)]
        r#final: bool,
    },
    /// Print daemon status
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Internal foreground loop used by `daemon start`
    Run,
    /// Write a LaunchAgent (macOS) or systemd user unit (Linux)
    Install {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum RecordCmd {
    Start {
        #[arg(long)]
        json: bool,
    },
    Stop {
        #[arg(long)]
        json: bool,
    },
    Status {
        #[arg(long)]
        json: bool,
    },
}

fn main() {
    let cli = Cli::parse();
    // `daemon start --log <spec>` must take effect before the logger is initialized.
    if let Commands::Daemon {
        cmd: DaemonCmd::Start {
            log: Some(spec), ..
        },
    } = &cli.command
    {
        // SAFETY: single-threaded CLI argument handling before any threads spawn.
        unsafe {
            std::env::set_var("SKYDRIVE_LOG", spec);
        }
    }
    let cfg = Config::load().unwrap_or_default();
    skydrive::log::init(&skydrive::log::effective_spec(&cfg.runtime.log));
    let code = match run(cli) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("{err}");
            1
        }
    };
    std::process::exit(code);
}

fn run(cli: Cli) -> anyhow::Result<i32> {
    match cli.command {
        Commands::Daemon { cmd } => run_daemon(cmd),
        Commands::OcrWorker => {
            return Ok(skydrive::ocr::worker_main());
        }
        Commands::Mcp {
            print_config,
            headless: _,
        } => {
            if print_config {
                println!("{}", skydrive::mcp::print_config());
                return Ok(0);
            }
            skydrive::mcp::run()?;
            Ok(0)
        }
        Commands::Observe {
            json,
            out,
            monitor,
            roi,
            no_image,
            no_semantics,
            max_size,
            format,
            app,
            window_title,
            window_id,
            ocr,
            ocr_level,
            image,
            crop_to_window,
        } => {
            let mut args = ObserveArgs {
                monitor_id: monitor,
                include_image: !no_image || out.is_some(),
                include_semantics: !no_semantics,
                format,
                app,
                window_title,
                window_id,
                ocr,
                ocr_level,
                image,
                crop_to_window,
                ..ObserveArgs::default()
            };
            if let Some(raw) = roi {
                let parts: Vec<i64> = raw
                    .split(',')
                    .map(|p| p.trim().parse::<i64>())
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| anyhow::anyhow!("--roi expects x,y,width,height integers"))?;
                if parts.len() != 4 {
                    anyhow::bail!("--roi expects x,y,width,height");
                }
                args.roi = Some(Roi {
                    x: parts[0],
                    y: parts[1],
                    width: parts[2].max(0) as u32,
                    height: parts[3].max(0) as u32,
                });
            }
            if let Some(raw) = max_size {
                let parts: Vec<u32> = raw
                    .split(['x', 'X'])
                    .map(|p| p.trim().parse::<u32>())
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| anyhow::anyhow!("--max_size expects WxH"))?;
                if parts.len() != 2 {
                    anyhow::bail!("--max_size expects WxH");
                }
                args.max_size = Some([parts[0], parts[1]]);
            }
            let reply = match server::request(TOOL_OBSERVE, serde_json::to_value(&args)?) {
                Ok(r) => r,
                Err(e) => return Ok(report_api_error(&e)),
            };
            if !reply.ok {
                println!("{}", reply.to_value());
                return Ok(1);
            }
            let mut value = reply.to_value();
            if let Some(obj) = value.as_object_mut() {
                if let Some(b64) = obj
                    .remove("image_b64")
                    .and_then(|v| v.as_str().map(str::to_string))
                {
                    if let Some(out_path) = &out {
                        let bytes = base64::Engine::decode(
                            &base64::engine::general_purpose::STANDARD,
                            b64,
                        )?;
                        std::fs::write(out_path, bytes)?;
                    }
                }
                obj.remove("image_mime");
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&value)?);
            } else {
                print_observe_summary(&value, out.as_deref());
            }
            Ok(0)
        }
        Commands::Act { action, json: _ } => {
            let parsed: Value = serde_json::from_str(&action)
                .map_err(|e| anyhow::anyhow!("action must be valid JSON: {e}"))?;
            let act_args: Value = match parsed.as_object() {
                Some(o) if !o.contains_key("action") && !o.contains_key("update") => {
                    let action_key = o.keys().find(|k| {
                        matches!(
                            k.as_str(),
                            "move"
                                | "click"
                                | "drag"
                                | "scroll"
                                | "key"
                                | "hold"
                                | "release"
                                | "type"
                                | "focus"
                                | "press"
                                | "activate_app"
                                | "open_app"
                                | "wait"
                        )
                    });
                    match action_key {
                        Some(key) => {
                            let mut map = o.clone();
                            let value = map.remove(key).unwrap_or(Value::Null);
                            let mut tagged = serde_json::Map::new();
                            tagged.insert(key.clone(), value);
                            map.insert("action".into(), Value::Object(tagged));
                            Value::Object(map)
                        }
                        None => parsed,
                    }
                }
                _ => parsed,
            };
            let reply = match server::request(TOOL_ACT, act_args) {
                Ok(r) => r,
                Err(e) => return Ok(report_api_error(&e)),
            };
            println!("{}", serde_json::to_string_pretty(&reply.to_value())?);
            Ok(if reply.ok { 0 } else { 1 })
        }
        Commands::Events {
            jsonl,
            json,
            after,
            from_log,
            tail,
        } => {
            if from_log {
                let path = paths::events_log_path();
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
                let start = if tail > 0 && lines.len() > tail {
                    lines.len() - tail
                } else {
                    0
                };
                for line in &lines[start..] {
                    println!("{line}");
                }
                return Ok(0);
            }
            let reply = match server::request(OP_EVENTS, json!({"after": after})) {
                Ok(r) => r,
                Err(e) => return Ok(report_api_error(&e)),
            };
            if !reply.ok {
                println!("{}", reply.to_value());
                return Ok(1);
            }
            let events = reply.get("events").cloned().unwrap_or(json!([]));
            if jsonl {
                if let Some(items) = events.as_array() {
                    for item in items {
                        println!("{}", serde_json::to_string(item)?);
                    }
                }
            } else if json {
                println!("{}", serde_json::to_string_pretty(&reply.to_value())?);
            } else if let Some(items) = events.as_array() {
                for item in items {
                    println!(
                        "{:>5} {} {:<12} {} landed={} error={}",
                        item["seq"],
                        item["ts"].as_str().unwrap_or(""),
                        item["kind"].as_str().unwrap_or(""),
                        item["target"].as_str().unwrap_or(""),
                        item["landed"]
                            .as_bool()
                            .map(|b| b.to_string())
                            .unwrap_or("-".into()),
                        item["error"].as_str().unwrap_or("-"),
                    );
                }
            }
            Ok(0)
        }
        Commands::Record { cmd } => match cmd {
            RecordCmd::Start { json: _ } => {
                let reply = match server::request(TOOL_RECORD_START, json!({})) {
                    Ok(r) => r,
                    Err(e) => return Ok(report_api_error(&e)),
                };
                println!("{}", serde_json::to_string_pretty(&reply.to_value())?);
                Ok(if reply.ok { 0 } else { 1 })
            }
            RecordCmd::Stop { json: _ } => {
                let reply = match server::request(TOOL_RECORD_STOP, json!({})) {
                    Ok(r) => r,
                    Err(e) => return Ok(report_api_error(&e)),
                };
                println!("{}", serde_json::to_string_pretty(&reply.to_value())?);
                Ok(if reply.ok { 0 } else { 1 })
            }
            RecordCmd::Status { json } => {
                let reply = match server::request(OP_RECORD_STATUS, json!({})) {
                    Ok(r) => r,
                    Err(e) => return Ok(report_api_error(&e)),
                };
                if json {
                    println!("{}", serde_json::to_string_pretty(&reply.to_value())?);
                } else {
                    println!(
                        "active={} id={} events={} frames={} dropped={} bytes={}",
                        reply
                            .get("active")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        reply.get("id").and_then(Value::as_str).unwrap_or("-"),
                        reply.get("events").and_then(Value::as_u64).unwrap_or(0),
                        reply.get("frames").and_then(Value::as_u64).unwrap_or(0),
                        reply.get("dropped").and_then(Value::as_u64).unwrap_or(0),
                        reply.get("bytes").and_then(Value::as_u64).unwrap_or(0),
                    );
                }
                Ok(0)
            }
        },
        Commands::Replay {
            recording,
            json,
            speed,
            frames,
            open,
        } => {
            let cfg = Config::load().unwrap_or_default();
            let recordings_dir = cfg.record.recordings_dir();
            let dir = match reader::resolve_recording(&recording, &recordings_dir) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("{}", e.message);
                    return Ok(2);
                }
            };
            let loaded = match reader::load(&dir) {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("{}", e.message);
                    return Ok(1);
                }
            };
            let mode = match frames.as_str() {
                "none" => FrameMode::None,
                "all" => FrameMode::All,
                _ => FrameMode::OnChange,
            };
            let options = ReplayOptions {
                json,
                frames: mode,
                open,
                speed,
            };
            if options.open {
                let path = replay::write_open_report(&loaded, mode)?;
                if options.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "ok": true,
                            "report": path.display().to_string(),
                            "events": loaded.events.len(),
                            "frames": loaded.frames.len(),
                        }))?
                    );
                } else {
                    println!("{}", path.display());
                }
                if !options.json {
                    print!("{}", replay::render_table(&loaded));
                }
                return Ok(0);
            }
            if options.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&replay::render_json(&loaded, mode))?
                );
            } else {
                let stdout = std::io::stdout();
                let mut lock = stdout.lock();
                replay::render_table_paced(&loaded, options.speed, &mut lock)?;
            }
            Ok(0)
        }
        Commands::Doctor { json } => {
            let reply = match server::request(OP_DOCTOR, json!({})) {
                Ok(r) => r,
                Err(e) => return Ok(report_api_error(&e)),
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&reply.to_value())?);
            } else {
                println!("{}", serde_json::to_string_pretty(&reply.to_value())?);
            }
            Ok(if reply.ok { 0 } else { 1 })
        }
        Commands::SelfCheck { json } => {
            let report = self_check();
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&report)?);
            }
            Ok(if report["ok"].as_bool().unwrap_or(false) {
                0
            } else {
                1
            })
        }
        Commands::Status { json } => {
            let status = server::status_value();
            let _ = json;
            println!("{}", serde_json::to_string_pretty(&status)?);
            Ok(0)
        }
        Commands::HudHelper { anchor } => {
            #[cfg(target_os = "macos")]
            {
                return Ok(skydrive::daemon::hud_macos::run_helper(&anchor));
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = anchor;
                println!("error: hud helper is macOS-only");
                Ok(0)
            }
        }
        Commands::Permissions { cmd } => match cmd {
            PermissionsCmd::Request { json: _ } => {
                let reply = match server::request(OP_REQUEST_PERMISSIONS, json!({})) {
                    Ok(r) => r,
                    Err(e) => return Ok(report_api_error(&e)),
                };
                println!("{}", serde_json::to_string_pretty(&reply.to_value())?);
                Ok(if reply.ok { 0 } else { 1 })
            }
            PermissionsCmd::Status { json: _ } => {
                let reply = match server::request(OP_DOCTOR, json!({})) {
                    Ok(r) => r,
                    Err(e) => return Ok(report_api_error(&e)),
                };
                if !reply.ok {
                    println!("{}", reply.to_value());
                    return Ok(1);
                }
                let value = reply.to_value();
                let out = json!({
                    "ok": true,
                    "permissions": value.get("permissions").cloned().unwrap_or(Value::Null),
                    "hints": value.get("hints").cloned().unwrap_or(json!([])),
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
                Ok(0)
            }
        },
    }
}

fn run_daemon(cmd: DaemonCmd) -> anyhow::Result<i32> {
    match cmd {
        DaemonCmd::Start { foreground, log } => {
            if let Some(log) = log {
                // SAFETY: single-threaded CLI argument handling before any threads spawn.
                unsafe {
                    std::env::set_var("SKYDRIVE_LOG", log);
                }
            }
            if foreground {
                server::run_foreground()?;
                return Ok(0);
            }
            match server::start_daemon() {
                Ok(message) => {
                    println!("{message}");
                    Ok(0)
                }
                Err(e) => {
                    eprintln!("{e}");
                    Ok(3)
                }
            }
        }
        DaemonCmd::Stop { r#final: true } => match server::stop_final() {
            Ok(v) => {
                println!("{}", v);
                Ok(0)
            }
            Err(e) => Ok(report_api_error(&e)),
        },
        DaemonCmd::Stop { r#final: false } => {
            eprintln!("refusing to stop: use `skydrive daemon stop --final` (the only stop path)");
            Ok(2)
        }
        DaemonCmd::Status { json: _ } => {
            let status = server::status_value();
            println!("{}", serde_json::to_string_pretty(&status)?);
            Ok(0)
        }
        DaemonCmd::Run => {
            server::run_foreground()?;
            Ok(0)
        }
        DaemonCmd::Install { json } => {
            let (path, content) = install_unit()?;
            let bootstrapped = if cfg!(target_os = "macos") {
                server::bootstrap_launch_agent().ok()
            } else {
                None
            };
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "unit": path.display().to_string(),
                        "installed": path.exists(),
                        "bootstrapped": bootstrapped,
                    }))?
                );
            } else {
                println!("wrote {}", path.display());
                println!("{content}");
                if let Some(message) = &bootstrapped {
                    println!("{message}");
                }
            }
            if cfg!(target_os = "macos") {
                let exe = std::env::current_exe()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|_| "skydrive".into());
                eprintln!(
                    "Grant Screen Recording and Accessibility to {exe} in System Settings > Privacy & Security (macOS 26/27: System & App Protection Override for Accessibility)."
                );
            }
            Ok(0)
        }
    }
}

fn install_unit() -> anyhow::Result<(PathBuf, String)> {
    let exe = std::env::current_exe()?.display().to_string();
    // With SKYDRIVE_HOME set (tests) the unit is written inside that isolated root.
    if let Some(root) = paths::override_root() {
        let (rel, content) = if cfg!(target_os = "macos") {
            (
                "Library/LaunchAgents/com.skydrive.daemon.plist",
                format!(
                    "<!-- skydrive launch agent for {exe} (KeepAlive: SuccessfulExit=false) -->\n"
                ),
            )
        } else {
            (
                ".config/systemd/user/skydrive.service",
                format!("[Service]\nExecStart={exe} daemon run\n"),
            )
        };
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, &content)?;
        return Ok((path, content));
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME")?;
        let path = PathBuf::from(home).join("Library/LaunchAgents/com.skydrive.daemon.plist");
        let content = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>com.skydrive.daemon</string>
  <key>ProgramArguments</key>
  <array>
    <string>{exe}</string>
    <string>daemon</string>
    <string>run</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>ProcessType</key><string>Interactive</string>
  <key>StandardOutPath</key><string>/tmp/skydrive.out.log</string>
  <key>StandardErrorPath</key><string>/tmp/skydrive.err.log</string>
</dict>
</plist>
"#
        );
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, &content)?;
        Ok((path, content))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let home = std::env::var("HOME")?;
        let path = PathBuf::from(home).join(".config/systemd/user/skydrive.service");
        let content = format!(
            "[Unit]\nDescription=SkyDrive desktop eyes & hands\n\n[Service]\nExecStart={exe} daemon run\nRestart=always\n\n[Install]\nWantedBy=default.target\n"
        );
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, &content)?;
        Ok((path, content))
    }
}

fn report_api_error(err: &ApiError) -> i32 {
    let value = json!({"ok": false, "error": err});
    println!("{value}");
    if err.code == ErrorCode::DaemonUnavailable {
        3
    } else {
        1
    }
}

fn print_observe_summary(value: &Value, out: Option<&std::path::Path>) {
    let image = &value["image"];
    println!(
        "monitor={} image={}x{} scale={} elements={} focused={} captured_at={}",
        value["monitor_id"].as_str().unwrap_or("?"),
        image["width"],
        image["height"],
        image["scale"],
        value["elements"].as_array().map(|a| a.len()).unwrap_or(0),
        value["focused"]["ref"].as_str().unwrap_or("-"),
        value["captured_at"].as_str().unwrap_or(""),
    );
    if let Some(out) = out {
        println!("screenshot written to {}", out.display());
    }
    println!(
        "observation_id={}",
        value["observation_id"].as_str().unwrap_or("-")
    );
    for key in ["active_window", "focused_window"] {
        let w = &value[key];
        if !w.is_null() {
            println!(
                "{} app={} name={} pid={} title={:?} source={}{}",
                key,
                w["app"].as_str().unwrap_or("-"),
                w["name"].as_str().unwrap_or("-"),
                w["pid"],
                w["title"].as_str().unwrap_or(""),
                w["source"].as_str().unwrap_or("-"),
                w["mismatch"]
                    .as_str()
                    .map(|m| format!(" mismatch={m}"))
                    .unwrap_or_default(),
            );
        }
    }
    if let Some(elements) = value["elements"].as_array() {
        for el in elements {
            println!(
                "  {} {} \"{}\" frame={}",
                el["ref"].as_str().unwrap_or(""),
                el["role"].as_str().unwrap_or(""),
                el["title"].as_str().unwrap_or(""),
                el["frame"],
            );
        }
    }
    if let Some(degraded) = value["degraded"].as_array() {
        if !degraded.is_empty() {
            println!("degraded: {}", Value::Array(degraded.clone()));
        }
    }
}

fn self_check() -> Value {
    let cfg_path = paths::config_path();
    let cfg = Config::load();
    let sock = paths::socket_path();
    let support = paths::support_dir();
    let writable = std::fs::create_dir_all(&support)
        .and_then(|_| {
            let probe = support.join(".self-check");
            std::fs::write(&probe, b"ok").and_then(|_| std::fs::remove_file(&probe))
        })
        .is_ok();
    let backend = skydrive::platform::default_backend();
    let caps = backend.capabilities();
    let perms = backend.permissions();
    json!({
        "ok": cfg.is_ok() && writable,
        "version": VERSION,
        "platform": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "config_path": cfg_path.display().to_string(),
        "config_valid": cfg.is_ok(),
        "config_error": cfg.err().map(|e| e.message),
        "support_dir": support.display().to_string(),
        "support_writable": writable,
        "socket": sock.display().to_string(),
        "socket_present": sock.exists(),
        "backend": backend.name(),
        "capabilities": caps,
        "permissions": {
            "screen_recording": perms.screen_recording,
            "accessibility": perms.accessibility,
        },
        "capture_performed": false,
    })
}
