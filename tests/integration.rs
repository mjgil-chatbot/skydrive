// 0BSD — see LICENSE.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use common::{Harness, elements_fixture};
use serde_json::{Value, json};

#[test]
fn self_check_is_offline_and_reports_fake_backend() {
    let h = Harness::new();
    let v = h.run_json(&["self-check", "--json"]);
    assert_eq!(v["ok"], json!(true));
    assert_eq!(v["backend"], json!("fake"));
    assert_eq!(v["capture_performed"], json!(false));
    assert_eq!(v["config_valid"], json!(true));
    assert_eq!(v["socket_present"], json!(false));
}

#[test]
fn daemon_start_is_idempotent_and_stop_final_removes_socket() {
    let h = Harness::new();
    let first = h.run(&["daemon", "start"]);
    assert!(String::from_utf8_lossy(&first.stdout).contains("started"));
    let second = h.run(&["daemon", "start"]);
    assert!(
        String::from_utf8_lossy(&second.stdout).contains("already running"),
        "second start: {}",
        String::from_utf8_lossy(&second.stdout)
    );
    assert!(h.path("owner.sock").exists());

    let status = h.run_json(&["daemon", "status"]);
    assert_eq!(status["running"], json!(true));
    assert_eq!(status["phase"], json!("running"));
    assert_eq!(status["daemon"]["backend"], json!("fake"));

    let stopped = h.run_json(&["daemon", "stop", "--final"]);
    assert_eq!(stopped["stopped"], json!(true));
    assert!(!h.path("owner.sock").exists());
    let status = h.run_json(&["daemon", "status"]);
    assert_eq!(status["running"], json!(false));
}

#[test]
fn plain_stop_without_final_is_refused() {
    let h = Harness::new();
    h.start_daemon();
    let out = h.run(&["daemon", "stop"]);
    assert_eq!(out.status.code(), Some(2));
    let status = h.run_json(&["daemon", "status"]);
    assert_eq!(status["running"], json!(true));
}

#[test]
fn observe_returns_image_elements_and_focused_element() {
    let h = Harness::new();
    h.start_daemon();
    let v = h.run_json(&["observe", "--json"]);
    assert_eq!(v["ok"], json!(true));
    assert_eq!(v["monitor_id"], json!("fake-0"));
    assert_eq!(v["image"]["width"], json!(800));
    assert_eq!(v["image"]["height"], json!(600));
    let elements = v["elements"].as_array().unwrap();
    assert_eq!(elements.len(), 3);
    assert_eq!(elements[0]["ref"], json!("e1"));
    assert_eq!(elements[1]["role"], json!("AXButton"));
    assert_eq!(elements[1]["title"], json!("Search"));
    assert_eq!(elements[1]["frame"], json!([10.0, 20.0, 100.0, 30.0]));
    assert_eq!(v["focused"]["ref"], json!("e3"));
    assert_eq!(v["focused"]["role"], json!("AXTextField"));
    assert!(v["observation_id"].as_str().unwrap().starts_with("obs-"));
    assert!(v["captured_at"].as_str().unwrap().contains('T'));
    assert!(v.get("image_b64").is_none(), "CLI strips base64");
}

#[test]
fn observe_with_roi_and_max_size() {
    let h = Harness::new();
    h.start_daemon();
    let out_path = h.path("shot.png");
    let v = h.run_json(&[
        "observe",
        "--json",
        "--roi",
        "10,20,100,50",
        "--max-size",
        "50x25",
        "--out",
        out_path.to_str().unwrap(),
    ]);
    assert_eq!(v["ok"], json!(true));
    assert_eq!(v["image"]["width"], json!(50));
    assert_eq!(v["image"]["height"], json!(25));
    assert_eq!(v["image"]["roi_origin"], json!([10, 20]));
    assert_eq!(v["image"]["source_width"], json!(100));
    assert!(out_path.exists());
    let bytes = std::fs::read(&out_path).unwrap();
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
}

#[test]
fn observe_rejects_out_of_bounds_roi() {
    let h = Harness::new();
    h.start_daemon();
    let v = h.run_json(&["observe", "--json", "--roi", "790,590,100,100"]);
    assert_eq!(v["ok"], json!(false));
    assert_eq!(v["error"]["code"], json!("bad_request"));
}

#[test]
fn act_click_ref_lands_and_events_record_it() {
    let h = Harness::new();
    let log = h.path("actions.log");
    let h = h.with_env("SKYDRIVE_FAKE_LOG", log.to_str().unwrap());
    h.start_daemon();
    let obs = h.run_json(&["observe", "--json"]);
    assert_eq!(obs["ok"], json!(true));

    let reply = h.run_json(&["act", r#"{"click":{"target":{"ref":"e2"}}}"#]);
    assert_eq!(reply["ok"], json!(true));
    assert_eq!(reply["landed"], json!(true));
    assert_eq!(reply["observed_change"], json!(true));
    assert_eq!(reply["results"][0]["landed"], json!(true));

    let log_text = std::fs::read_to_string(&log).unwrap();
    assert!(log_text.contains("\"action\":\"click\""), "log: {log_text}");
    // e2 center in screenshot px is (10+50, 20+15) = (60,35); scale 1 => same global points.
    assert!(log_text.contains("\"x\":60.0"), "log: {log_text}");
    assert!(log_text.contains("\"y\":35.0"), "log: {log_text}");

    let events = h.run_json(&["events", "--json", "--after", "0"]);
    let items = events["events"].as_array().unwrap();
    assert!(items.iter().any(|e| e["kind"] == json!("observe")));
    assert!(
        items
            .iter()
            .any(|e| e["kind"] == json!("act") && e["landed"] == json!(true))
    );
    assert!(items.iter().any(|e| e["kind"] == json!("act_result")));
}

#[test]
fn act_dry_run_plans_steps_without_dispatching_input() {
    let h = Harness::new();
    let log = h.path("actions.log");
    let h = h.with_env("SKYDRIVE_FAKE_LOG", log.to_str().unwrap());
    h.start_daemon();
    let obs = h.run_json(&["observe", "--json"]);
    assert_eq!(obs["ok"], json!(true));
    let before = std::fs::read_to_string(&log).unwrap_or_default();

    let reply = h.run_json(&[
        "act",
        &json!({
            "dry_run": true,
            "update": [
                {"click": {"target": {"ref": "e2"}}},
                {"type": {"text": "hello"}},
                {"key": {"chord": ["cmd", "l"]}},
                {"press": {"ref": "e2"}}
            ]
        })
        .to_string(),
    ]);
    assert_eq!(reply["ok"], json!(true));
    assert_eq!(reply["dry_run"], json!(true));
    assert_eq!(reply["landed"], Value::Null);
    assert_eq!(reply["observed_change"], json!(false));
    let results = reply["results"].as_array().unwrap();
    assert_eq!(results.len(), 4);
    for r in results {
        assert_eq!(r["landed"], Value::Null);
        assert!(r["error"].is_null(), "unexpected error: {r}");
        assert_eq!(r["timings_ms"]["dispatch_ms"], json!(0));
        assert_eq!(r["timings_ms"]["verify_ms"], json!(0));
        assert!(r["timings_ms"]["resolve_ms"].is_u64());
    }
    // e2 center in screenshot px is (60, 35).
    assert_eq!(results[0]["plan"]["action"], json!("click"));
    assert_eq!(results[0]["plan"]["button"], json!("left"));
    assert_eq!(results[0]["plan"]["count"], json!(1));
    assert_eq!(results[0]["plan"]["x"], json!(60.0));
    assert_eq!(results[0]["plan"]["y"], json!(35.0));
    assert_eq!(results[1]["plan"]["action"], json!("type"));
    assert_eq!(results[1]["plan"]["chars"], json!(5));
    assert_eq!(results[2]["plan"]["action"], json!("key"));
    assert_eq!(results[2]["plan"]["chord"], json!(["cmd", "l"]));
    assert_eq!(results[3]["plan"]["action"], json!("press"));
    assert_eq!(results[3]["plan"]["ref"], json!("e2"));

    let after = std::fs::read_to_string(&log).unwrap_or_default();
    assert_eq!(
        after, before,
        "dry_run must not dispatch input; log={after}"
    );
}

#[test]
fn act_dry_run_validates_refs_and_guards_without_activating_apps() {
    let h = Harness::new();
    let log = h.path("actions.log");
    let h = h.with_env("SKYDRIVE_FAKE_LOG", log.to_str().unwrap());
    h.start_daemon();
    h.run_json(&["observe", "--json"]);
    let before = std::fs::read_to_string(&log).unwrap_or_default();

    // Unknown ref is still a step error.
    let bad = h.run_json(&[
        "act",
        r#"{"dry_run":true,"update":[{"click":{"target":{"ref":"e99"}}}]}"#,
    ]);
    assert_eq!(bad["ok"], json!(true));
    assert_eq!(bad["dry_run"], json!(true));
    assert_eq!(bad["results"][0]["error"]["code"], json!("bad_request"));
    assert!(bad["results"][0]["plan"].is_null());

    // app + window selection is planned but not activated in dry-run.
    let app = h.run_json(&[
        "act",
        &json!({
            "dry_run": true,
            "app": "com.brave.Browser",
            "window_title": "Nope",
            "action": {"click": {"target": {"x": 10, "y": 10}}}
        })
        .to_string(),
    ]);
    assert_eq!(app["ok"], json!(true));
    assert_eq!(app["dry_run"], json!(true));
    assert_eq!(app["results"][0]["plan"]["action"], json!("click"));
    assert_eq!(app["active_window"]["app"], json!("fake.app"));
    let after = std::fs::read_to_string(&log).unwrap_or_default();
    assert_eq!(
        after, before,
        "dry_run must not activate or dispatch; log={after}"
    );
}

#[test]
fn act_dry_run_keeps_the_window_guard_check() {
    let h = Harness::new();
    let normal = json!({
        "app": "com.brave.Browser", "name": "Brave Browser", "pid": 912,
        "title": "GitHub - Brave", "bounds": [0.0, 0.0, 1470.0, 919.0],
        "layer": 0, "window_id": 10, "source": "cg"
    });
    let private = json!({
        "app": "com.brave.Browser", "name": "Brave Browser", "pid": 912,
        "title": "GitHub - Brave (Private)", "bounds": [900.0, 400.0, 1400.0, 900.0],
        "layer": 0, "window_id": 11, "source": "cg"
    });
    let h = h.with_env(
        "SKYDRIVE_FAKE_WINDOWS",
        &json!([normal, private]).to_string(),
    );
    h.start_daemon();
    let obs = h.run_json(&[
        "observe",
        "--json",
        "--app",
        "com.brave.Browser",
        "--window-title",
        "Private",
    ]);
    assert_eq!(obs["focused_window"]["window_id"], json!(11));
    let reply = h.run_json(&[
        "act",
        r#"{"dry_run":true,"update":[{"click":{"target":{"x":20,"y":20}}},{"key":{"chord":["cmd","l"]}}]}"#,
    ]);
    assert_eq!(reply["ok"], json!(true));
    assert_eq!(reply["dry_run"], json!(true));
    assert_eq!(
        reply["results"][0]["error"]["code"],
        json!("window_mismatch")
    );
    assert_eq!(
        reply["results"][1]["error"]["code"],
        json!("window_mismatch")
    );
    assert!(reply["results"][0]["plan"].is_null());
}

#[test]
fn observe_reports_phase_timings() {
    let h = Harness::new();
    h.start_daemon();
    let obs = h.run_json(&["observe", "--json"]);
    assert_eq!(obs["ok"], json!(true));
    let timings = &obs["timings_ms"];
    assert!(timings["capture_ms"].is_u64(), "timings: {timings}");
    assert!(timings["semantics_ms"].is_u64(), "timings: {timings}");
    assert!(timings["encode_ms"].is_u64(), "timings: {timings}");
    assert!(
        timings.get("ocr_ms").is_none(),
        "no ocr requested: {timings}"
    );
}

#[test]
fn act_reports_step_timings() {
    let h = Harness::new();
    h.start_daemon();
    h.run_json(&["observe", "--json"]);
    let reply = h.run_json(&["act", r#"{"click":{"target":{"ref":"e2"}}}"#]);
    assert_eq!(reply["ok"], json!(true));
    assert_eq!(reply["landed"], json!(true));
    let t = &reply["results"][0]["timings_ms"];
    assert!(t["resolve_ms"].is_u64(), "timings: {t}");
    assert!(t["dispatch_ms"].is_u64(), "timings: {t}");
    assert!(t["verify_ms"].is_u64(), "timings: {t}");
}

#[test]
fn act_batch_updates_are_ordered_and_capped_at_12() {
    let h = Harness::new();
    h.start_daemon();
    let steps: Vec<Value> = (0..12)
        .map(|i| json!({"move": {"target": {"x": 10 + i, "y": 20, "space": "px"}}}))
        .collect();
    let reply = h.run_json(&["act", &json!({"update": steps}).to_string()]);
    assert_eq!(reply["ok"], json!(true));
    assert_eq!(reply["landed"], json!(true));
    let results = reply["results"].as_array().unwrap();
    assert_eq!(results.len(), 12);
    for (i, r) in results.iter().enumerate() {
        assert_eq!(r["step"], json!(i));
        assert_eq!(r["landed"], json!(true));
    }

    let too_many: Vec<Value> = (0..13)
        .map(|i| json!({"move": {"target": {"x": i, "y": 0, "space": "px"}}}))
        .collect();
    let reply = h.run_json(&["act", &json!({"update": too_many}).to_string()]);
    assert_eq!(reply["ok"], json!(false));
    assert_eq!(reply["error"]["code"], json!("bad_request"));
}

#[test]
fn act_requires_exactly_one_of_action_or_update() {
    let h = Harness::new();
    h.start_daemon();
    let reply = h.run_json(&["act", "{}"]);
    assert_eq!(reply["ok"], json!(false));
    assert_eq!(reply["error"]["code"], json!("bad_request"));
    let reply = h.run_json(&[
        "act",
        r#"{"action":{"move":{"target":{"x":1,"y":1}}},"update":[{"move":{"target":{"x":1,"y":1}}}]}"#,
    ]);
    assert_eq!(reply["ok"], json!(false));
}

#[test]
fn element_changed_ref_is_refused() {
    let h = Harness::new();
    let elements = json!([
        {"role": "AXButton", "title": "Search", "frame": [10.0, 20.0, 100.0, 30.0], "enabled": true}
    ]);
    let elements_path = elements_fixture(&h, elements);
    let h = h.with_env("SKYDRIVE_FAKE_ELEMENTS", elements_path.to_str().unwrap());
    h.start_daemon();
    let obs = h.run_json(&["observe", "--json"]);
    assert_eq!(obs["ok"], json!(true));
    assert_eq!(obs["elements"][0]["ref"], json!("e1"));

    // Move the element between observe and dispatch.
    let moved = json!([
        {"role": "AXButton", "title": "Search", "frame": [300.0, 300.0, 100.0, 30.0], "enabled": true}
    ]);
    std::fs::write(&elements_path, serde_json::to_string(&moved).unwrap()).unwrap();

    let reply = h.run_json(&["act", r#"{"click":{"target":{"ref":"e1"}}}"#]);
    assert_eq!(reply["ok"], json!(true));
    assert_eq!(reply["landed"], json!(false));
    assert_eq!(
        reply["results"][0]["error"]["code"],
        json!("element_changed")
    );
    // The daemon keeps running after a refused step.
    let status = h.run_json(&["daemon", "status"]);
    assert_eq!(status["running"], json!(true));
}

#[test]
fn unknown_ref_is_bad_request() {
    let h = Harness::new();
    h.start_daemon();
    let reply = h.run_json(&["act", r#"{"press":{"ref":"e99"}}"#]);
    assert_eq!(reply["results"][0]["error"]["code"], json!("bad_request"));
}

#[test]
fn press_and_focus_on_refs_use_accessibility_actions() {
    let h = Harness::new();
    let log = h.path("actions.log");
    let h = h.with_env("SKYDRIVE_FAKE_LOG", log.to_str().unwrap());
    h.start_daemon();
    h.run_json(&["observe", "--json"]);
    let press = h.run_json(&["act", r#"{"press":{"ref":"e2"}}"#]);
    assert_eq!(press["landed"], json!(true));
    let focus = h.run_json(&["act", r#"{"focus":{"ref":"e3"}}"#]);
    assert_eq!(focus["landed"], json!(true));
    let log_text = std::fs::read_to_string(&log).unwrap();
    assert!(log_text.contains("\"action\":\"press\""));
    assert!(log_text.contains("\"action\":\"focus\""));
}

#[test]
fn landed_false_when_screen_does_not_change_and_daemon_stays_up() {
    let h = Harness::new().with_env("SKYDRIVE_FAKE_STATIC", "1");
    h.start_daemon();
    let reply = h.run_json(&["act", r#"{"click":{"target":{"x":100,"y":100}}}"#]);
    assert_eq!(reply["ok"], json!(true));
    assert_eq!(reply["landed"], json!(false));
    assert_eq!(reply["observed_change"], json!(false));
    assert_eq!(reply["results"][0]["landed"], json!(false));
    let status = h.run_json(&["daemon", "status"]);
    assert_eq!(status["running"], json!(true));
    assert_eq!(status["phase"], json!("running"));
}

#[test]
fn verify_false_skips_capture_and_reports_null_landed() {
    let h = Harness::new();
    h.start_daemon();
    let reply = h.run_json(&[
        "act",
        r#"{"action":{"click":{"target":{"x":100,"y":100}}},"verify":false}"#,
    ]);
    assert_eq!(reply["ok"], json!(true));
    assert_eq!(reply["landed"], json!(true));
    assert_eq!(reply["results"][0]["landed"], Value::Null);
}

#[test]
fn hold_blocks_until_released_and_session_stop_releases_held_inputs() {
    let h = Harness::new();
    let log = h.path("actions.log");
    let h = h.with_env("SKYDRIVE_FAKE_LOG", log.to_str().unwrap());
    h.start_daemon();
    let reply = h.run_json(&[
        "act",
        r#"{"hold":{"chord":["ctrl"],"duration_ms":0},"verify":false}"#,
    ]);
    assert_eq!(reply["ok"], json!(true));
    let status = h.run_json(&["daemon", "status"]);
    assert_eq!(status["held_inputs"], json!(["ctrl"]));

    let stopped = h.run_json(&["act", r#"{"release":{"chord":["ctrl"]}}"#]);
    assert_eq!(stopped["ok"], json!(true));
    let status = h.run_json(&["daemon", "status"]);
    assert_eq!(status["held_inputs"], json!([]));
    assert_eq!(status["running"], json!(true));

    // Hold something else, then release everything through session_stop.
    h.run_json(&[
        "act",
        r#"{"hold":{"chord":["shift"],"duration_ms":0},"verify":false}"#,
    ]);
    assert_eq!(
        h.run_json(&["daemon", "status"])["held_inputs"],
        json!(["shift"])
    );
    let stop = send_raw(&h, "session_stop", json!({}));
    assert_eq!(stop["ok"], json!(true));
    assert_eq!(stop["released"], json!(1));
    assert_eq!(h.run_json(&["daemon", "status"])["held_inputs"], json!([]));
    assert_eq!(h.run_json(&["daemon", "status"])["running"], json!(true));
}

#[test]
fn hold_with_duration_presses_and_releases() {
    let h = Harness::new();
    let log = h.path("actions.log");
    let h = h.with_env("SKYDRIVE_FAKE_LOG", log.to_str().unwrap());
    h.start_daemon();
    let reply = h.run_json(&[
        "act",
        r#"{"hold":{"chord":["alt","tab"],"duration_ms":40},"verify":false}"#,
    ]);
    assert_eq!(reply["landed"], json!(true));
    let log_text = std::fs::read_to_string(&log).unwrap();
    assert!(log_text.contains("\"action\":\"key_down\""));
    assert!(log_text.contains("\"action\":\"key_up\""));
    assert_eq!(h.run_json(&["daemon", "status"])["held_inputs"], json!([]));
}

#[test]
fn session_resume_and_overlay_annotate() {
    let h = Harness::new();
    h.start_daemon();
    let resume = send_raw(&h, "session_resume", json!({}));
    assert_eq!(resume["ok"], json!(true));
    assert_eq!(resume["can_accept_actions"], json!(true));
    let overlay = send_raw(
        &h,
        "overlay_annotate",
        json!({"shapes": [{"circle": {"x": 0.5, "y": 0.5, "r": 10}}], "auto_clear_ms": 1000}),
    );
    assert_eq!(overlay["ok"], json!(true));
    assert_eq!(overlay["shapes"], json!(1));
}

#[test]
fn no_display_returns_typed_error_and_unconfigured_phase() {
    let h = Harness::new().with_env("SKYDRIVE_FAKE_NO_DISPLAY", "1");
    h.start_daemon();
    let obs = h.run_json(&["observe", "--json"]);
    assert_eq!(obs["ok"], json!(false));
    assert_eq!(obs["error"]["code"], json!("no_display"));
    let status = h.run_json(&["daemon", "status"]);
    assert_eq!(status["phase"], json!("unconfigured"));
    assert!(
        status["degraded"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d == "capture:no-display")
    );
}

#[test]
fn capture_denied_marks_daemon_degraded_but_alive() {
    let h = Harness::new().with_env("SKYDRIVE_FAKE_NO_CAPTURE", "1");
    h.start_daemon();
    let obs = h.run_json(&["observe", "--json"]);
    assert_eq!(obs["error"]["code"], json!("capture_denied"));
    let status = h.run_json(&["daemon", "status"]);
    assert_eq!(status["phase"], json!("degraded"));
    assert_eq!(status["running"], json!(true));
    assert!(
        status["degraded"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d == "capture:screen-recording-not-granted")
    );
}

#[test]
fn kill9_then_next_call_auto_starts_a_fresh_daemon() {
    let h = Harness::new();
    h.start_daemon();
    let pid = send_raw(&h, "__ping", json!({}))["pid"].as_u64().unwrap();
    let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
    std::thread::sleep(std::time::Duration::from_millis(150));
    assert!(
        h.path("owner.sock").exists(),
        "stale socket remains after SIGKILL"
    );

    let obs = h.run_json_autostart(&["observe", "--json"]);
    assert_eq!(obs["ok"], json!(true), "observe: {obs:?}");
    let new_pid = send_raw_autostart(&h, "__ping", json!({}))["pid"]
        .as_u64()
        .unwrap();
    assert_ne!(pid, new_pid);
}

#[test]
fn events_after_seq_and_ring_bounds() {
    let h = Harness::new();
    h.start_daemon();
    for _ in 0..5 {
        h.run_json(&["observe", "--json"]);
    }
    let all = h.run_json(&["events", "--json", "--after", "0"]);
    let seqs: Vec<u64> = all["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["seq"].as_u64().unwrap())
        .collect();
    assert!(seqs.windows(2).all(|w| w[1] == w[0] + 1), "seqs: {seqs:?}");
    let next = all["next"].as_u64().unwrap();
    let tail = h.run_json(&["events", "--json", "--after", &(next - 2).to_string()]);
    assert_eq!(tail["events"].as_array().unwrap().len(), 1);
    let empty = h.run_json(&["events", "--json", "--after", &(next - 1).to_string()]);
    assert_eq!(empty["events"].as_array().unwrap().len(), 0);
}

#[test]
fn recording_writes_events_frames_redacted_text_and_replays() {
    let h = Harness::new();
    h.start_daemon();
    let started = h.run_json(&["record", "start"]);
    assert_eq!(started["ok"], json!(true));
    let id = started["id"].as_str().unwrap().to_string();
    let dir = started["dir"].as_str().unwrap().to_string();

    // record_start is idempotent while active
    let again = h.run_json(&["record", "start"]);
    assert_eq!(again["id"], json!(id));

    let obs = h.run_json(&["observe", "--json"]);
    let obs_id = obs["observation_id"].as_str().unwrap().to_string();
    h.run_json(&["act", r#"{"type":{"text":"hunter2-secret"}}"#]);

    let status = h.run_json(&["record", "status", "--json"]);
    assert_eq!(status["active"], json!(true));
    assert!(status["events"].as_u64().unwrap() >= 2);

    let stopped = h.run_json(&["record", "stop"]);
    assert_eq!(stopped["ok"], json!(true));
    assert_eq!(stopped["id"], json!(id));
    assert_eq!(stopped["dropped"], json!(0));
    assert!(stopped["frames"].as_u64().unwrap() >= 1);

    // Files on disk
    let events_path = std::path::Path::new(&dir).join("events.jsonl");
    let events_text = std::fs::read_to_string(&events_path).unwrap();
    assert!(
        !events_text.contains("hunter2-secret"),
        "typed text must be redacted by default"
    );
    assert!(
        events_text.contains("\"text_len\":14"),
        "events: {events_text}"
    );
    assert!(events_text.contains("\"kind\":\"record_start\""));
    assert!(events_text.contains("\"kind\":\"record_stop\""));
    assert!(
        std::path::Path::new(&dir)
            .join(format!("frames/{obs_id}.png"))
            .exists()
    );
    let meta: Value = serde_json::from_str(
        &std::fs::read_to_string(std::path::Path::new(&dir).join("meta.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(meta["unclean"], json!(false));
    assert_eq!(meta["include_text"], json!(false));
    assert!(meta["ended_at"].is_string());

    // Replay by id prefix
    let prefix = &id[..id.len() - 2];
    let replay = h.run_json(&["replay", prefix, "--json"]);
    assert_eq!(replay["ok"], json!(true));
    assert_eq!(replay["unclean"], json!(false));
    let event_kinds: Vec<&str> = replay["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert!(event_kinds.contains(&"observe"));
    assert!(event_kinds.contains(&"act"));
    assert!(replay["frames"].get(&obs_id).is_some());

    // Text view works too and never re-executes input
    let table = h.run(&["replay", &id]);
    let table_text = String::from_utf8_lossy(&table.stdout);
    assert!(table_text.contains("record_start"));
    assert!(table_text.contains("observe"));
}

#[test]
fn record_stop_without_active_is_bad_request() {
    let h = Harness::new();
    h.start_daemon();
    let reply = h.run_json(&["record", "stop"]);
    assert_eq!(reply["ok"], json!(false));
    assert_eq!(reply["error"]["code"], json!("bad_request"));
}

#[test]
fn record_enabled_starts_on_first_observe() {
    let h = Harness::new();
    h.write_config("[record]\nenabled = true\n");
    h.start_daemon();
    let status = h.run_json(&["record", "status", "--json"]);
    assert_eq!(status["active"], json!(false));
    h.run_json(&["observe", "--json"]);
    let status = h.run_json(&["record", "status", "--json"]);
    assert_eq!(status["active"], json!(true));
    let stopped = h.run_json(&["record", "stop"]);
    assert_eq!(stopped["ok"], json!(true));
    let meta: Value = serde_json::from_str(
        &std::fs::read_to_string(
            std::path::Path::new(stopped["dir"].as_str().unwrap()).join("meta.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(meta["frames"], json!(true));
}

#[test]
fn replay_tolerates_unclean_and_in_progress_recordings() {
    let h = Harness::new();
    let rec_dir = h.path("data/recordings/20260101T000000Z-dead");
    std::fs::create_dir_all(rec_dir.join("frames")).unwrap();
    // Two complete lines and one torn line, no meta.json (SIGKILL mid-recording).
    let events = concat!(
        "{\"seq\":1,\"ts\":\"2026-01-01T00:00:00.000Z\",\"kind\":\"observe\",\"observation_id\":\"obs-000001\"}\n",
        "{\"seq\":2,\"ts\":\"2026-01-01T00:00:01.000Z\",\"kind\":\"act\",\"target\":\"click\",\"landed\":true}\n",
        "{\"seq\":3,\"ts\":\"2026-01-01T00:0"
    );
    std::fs::write(rec_dir.join("events.jsonl"), events).unwrap();
    std::fs::write(rec_dir.join("frames/obs-000001.png"), b"not-a-real-png").unwrap();

    let replay = h.run_json(&["replay", rec_dir.to_str().unwrap(), "--json"]);
    assert_eq!(replay["ok"], json!(true));
    assert_eq!(replay["unclean"], json!(true));
    assert_eq!(replay["events"].as_array().unwrap().len(), 2);
    assert_eq!(replay["skipped_lines"], json!(1));
    assert!(replay["frames"].get("obs-000001").is_some());
}

#[test]
fn replay_open_writes_local_html_report() {
    let h = Harness::new();
    let rec_dir = h.path("data/recordings/20260101T000000Z-open");
    std::fs::create_dir_all(rec_dir.join("frames")).unwrap();
    std::fs::write(
        rec_dir.join("events.jsonl"),
        "{\"seq\":1,\"ts\":\"t\",\"kind\":\"observe\",\"observation_id\":\"obs-1\"}\n",
    )
    .unwrap();
    std::fs::write(rec_dir.join("meta.json"), "{\"unclean\":false}").unwrap();
    let out = h.run(&["replay", rec_dir.to_str().unwrap(), "--open", "--json"]);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let report = v["report"].as_str().unwrap();
    assert!(std::path::Path::new(report).exists());
    let html = std::fs::read_to_string(report).unwrap();
    assert!(html.contains("skydrive replay"));
}

#[test]
fn replay_unknown_recording_is_usage_error() {
    let h = Harness::new();
    let out = h.run(&["replay", "does-not-exist"]);
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn doctor_reports_permissions_and_capabilities() {
    let h = Harness::new();
    h.start_daemon();
    let v = h.run_json(&["doctor", "--json"]);
    assert_eq!(v["ok"], json!(true));
    assert_eq!(v["backend"], json!("fake"));
    assert_eq!(v["permissions"]["screen_recording"], json!(true));
    assert_eq!(v["capabilities"]["input"], json!(true));
    assert_eq!(v["socket_exists"], json!(true));
    assert!(v["config_path"].as_str().unwrap().ends_with("config.toml"));
}

#[test]
fn config_hud_false_is_reported_in_status() {
    let h = Harness::new();
    h.write_config("[ui]\nhud = true\n");
    // The fake backend never creates desktop windows.
    h.start_daemon();
    let status = h.run_json(&["daemon", "status"]);
    assert_eq!(status["hud_visible"], json!(false));
    let degraded = status["degraded"].as_array().unwrap();
    assert!(degraded.iter().all(|d| !d.to_string().starts_with("hud:")));
}

#[test]
fn daemon_status_without_daemon_is_not_running() {
    let h = Harness::new();
    let v = h.run_json(&["daemon", "status"]);
    assert_eq!(v["running"], json!(false));
    assert_eq!(v["ok"], json!(true));
}

/// Send a request over the daemon socket directly (for internal ops like session_stop).
fn send_raw(h: &Harness, tool: &str, args: Value) -> Value {
    send_raw_inner(h, tool, args, false)
}

fn send_raw_autostart(h: &Harness, tool: &str, args: Value) -> Value {
    send_raw_inner(h, tool, args, true)
}

fn send_raw_inner(h: &Harness, tool: &str, args: Value, autostart: bool) -> Value {
    if autostart {
        let _ = h.run_autostart(&["daemon", "start"]);
    }
    use std::os::unix::net::UnixStream;
    let sock = h.path("owner.sock");
    let mut stream = UnixStream::connect(&sock).expect("connect daemon socket");
    let req = json!({"tool": tool, "args": args});
    stream.write_all(format!("{}\n", req).as_bytes()).unwrap();
    stream.flush().unwrap();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    serde_json::from_str(&line).expect("reply JSON")
}

#[test]
fn mcp_bridge_exposes_eight_tools_and_forwards_observe_with_image() {
    let h = Harness::new();
    h.start_daemon();
    let mut child = Command::new(&h.bin)
        .arg("mcp")
        .env("SKYDRIVE_HOME", h.dir.path())
        .env("SKYDRIVE_BACKEND", "fake")
        .env("SKYDRIVE_NO_AUTOSTART", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mcp");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let mut send = |msg: Value| {
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
    };
    let mut recv = || -> Value {
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or(Value::Null)
    };

    send(
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}),
    );
    let init = recv();
    assert_eq!(init["result"]["serverInfo"]["name"], json!("skydrive"));

    send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}));
    let listed = recv();
    let names: Vec<String> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        names,
        vec![
            "desktop_observe",
            "desktop_act",
            "session_status",
            "session_stop",
            "session_resume",
            "overlay_annotate",
            "record_start",
            "record_stop"
        ]
    );

    send(
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{
        "name":"desktop_observe","arguments":{}}}),
    );
    let observed = recv();
    let content = observed["result"]["content"].as_array().unwrap();
    assert_eq!(content[0]["type"], json!("image"));
    assert_eq!(content[0]["mimeType"], json!("image/png"));
    assert!(!content[0]["data"].as_str().unwrap().is_empty());
    assert_eq!(content[1]["type"], json!("text"));
    let text: Value = serde_json::from_str(content[1]["text"].as_str().unwrap()).unwrap();
    assert_eq!(text["ok"], json!(true));
    assert_eq!(text["monitor_id"], json!("fake-0"));
    assert!(text.get("image_b64").is_none());

    send(
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{
        "name":"desktop_act","arguments":{"action":{"click":{"target":{"x":10,"y":10}}}}}}),
    );
    let acted = recv();
    let act_text: Value =
        serde_json::from_str(acted["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(act_text["ok"], json!(true));
    assert_eq!(act_text["landed"], json!(true));

    send(
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{
        "name":"record_start","arguments":{}}}),
    );
    let rec = recv();
    let rec_text: Value =
        serde_json::from_str(rec["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(rec_text["ok"], json!(true));
    assert!(rec_text["id"].is_string());
    let _ = h.run_json(&["record", "stop"]);

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());
}

#[test]
fn mcp_print_config_emits_mcp_servers_entry() {
    let h = Harness::new();
    let v = h.run_json(&["mcp", "--print-config"]);
    assert!(
        v["mcpServers"]["skydrive"]["command"]
            .as_str()
            .unwrap()
            .ends_with("skydrive")
    );
    assert_eq!(v["mcpServers"]["skydrive"]["args"], json!(["mcp"]));
}

#[test]
fn observe_jpeg_format_encodes_jpeg_and_rejects_unknown_format() {
    let h = Harness::new();
    h.start_daemon();
    let out_path = h.path("shot.jpg");
    let v = h.run_json(&[
        "observe",
        "--json",
        "--format",
        "jpeg",
        "--out",
        out_path.to_str().unwrap(),
    ]);
    assert_eq!(v["ok"], json!(true));
    assert_eq!(v["format"], json!("jpeg"));
    let bytes = std::fs::read(&out_path).unwrap();
    assert_eq!(&bytes[..2], &[0xFF, 0xD8], "JPEG SOI marker");
    assert!(
        bytes.len() < 400_000,
        "jpeg should be much smaller than png"
    );

    let bad = h.run_json(&["observe", "--json", "--format", "webp"]);
    assert_eq!(bad["ok"], json!(false));
    assert_eq!(bad["error"]["code"], json!("bad_request"));
}

#[test]
fn overlay_annotate_parses_shapes_and_skips_unknown_ones() {
    let h = Harness::new();
    h.start_daemon();
    let reply = send_raw(
        &h,
        "overlay_annotate",
        json!({
            "shapes": [
                {"circle": {"x": 100, "y": 100, "r": 20}},
                {"box": {"x": 10, "y": 20, "width": 30, "height": 40}},
                {"arrow": {"from": {"x": 1, "y": 2}, "to": {"x": 30, "y": 40}}},
                {"triangle": {"x": 1, "y": 2}},
                {"circle": {"x": 1, "y": 1}}
            ],
            "hover_to_clear": true,
            "auto_clear_ms": 1200
        }),
    );
    assert_eq!(reply["ok"], json!(true));
    assert_eq!(reply["shapes"], json!(3));
    assert_eq!(reply["skipped"], json!(2));
    assert_eq!(reply["hover_to_clear"], json!(true));
    assert_eq!(reply["auto_clear_ms"], json!(1200));
    // Fake backend disables the HUD, so nothing is drawn but the call still succeeds.
    assert_eq!(reply["applied"], json!(false));

    // Clearing with an empty list is always accepted.
    let cleared = send_raw(&h, "overlay_annotate", json!({"shapes": []}));
    assert_eq!(cleared["ok"], json!(true));
    assert_eq!(cleared["shapes"], json!(0));
}

#[test]
fn session_stop_cancels_an_in_flight_batch() {
    let h = Harness::new();
    h.start_daemon();
    let steps = json!([
        {"hold": {"chord": ["ctrl"], "duration_ms": 900}},
        {"hold": {"chord": ["shift"], "duration_ms": 900}},
        {"hold": {"chord": ["alt"], "duration_ms": 900}}
    ]);
    let arg = json!({"update": steps, "verify": false}).to_string();
    let start = std::time::Instant::now();
    let handle = std::thread::spawn({
        let bin = h.bin.clone();
        let home = h.dir.path().to_path_buf();
        move || {
            let out = std::process::Command::new(bin)
                .args(["act", &arg])
                .env("SKYDRIVE_HOME", &home)
                .env("SKYDRIVE_BACKEND", "fake")
                .env("SKYDRIVE_NO_AUTOSTART", "1")
                .output()
                .expect("act");
            serde_json::from_slice::<Value>(&out.stdout).expect("json")
        }
    });
    std::thread::sleep(std::time::Duration::from_millis(200));
    let stop = send_raw(&h, "session_stop", json!({}));
    let reply = handle.join().expect("join act");
    let elapsed = start.elapsed();

    assert_eq!(stop["ok"], json!(true));
    assert!(
        elapsed < std::time::Duration::from_millis(1500),
        "batch should have been cut short, took {elapsed:?}"
    );
    assert_eq!(reply["ok"], json!(true));
    let results = reply["results"].as_array().unwrap();
    assert!(
        results
            .iter()
            .any(|r| r["error"]["message"] == json!("cancelled by session_stop")),
        "results: {results:?}"
    );
    let status = h.run_json(&["daemon", "status"]);
    assert_eq!(status["running"], json!(true));
    assert_eq!(status["held_inputs"], json!([]));
}

#[test]
fn runtime_log_file_receives_daemon_lines() {
    let h = Harness::new();
    let log_path = h.path("skydrive.log");
    h.write_config(&format!(
        "[runtime]\nlog = \"file:{}\"\n",
        log_path.display()
    ));
    h.start_daemon();
    h.run_json(&["observe", "--json"]);
    // Flush a line through the daemon, then stop cleanly.
    let _ = h.run_json(&["record", "start"]);
    let _ = h.run_json(&["record", "stop"]);
    h.stop_final();
    let text = std::fs::read_to_string(&log_path).expect("log file");
    assert!(text.contains("daemon serving socket"), "log: {text}");
    assert!(text.contains("recording started"), "log: {text}");
    assert!(text.contains("recording stopped"), "log: {text}");
    assert!(text.contains("daemon stopping"), "log: {text}");
}

#[test]
fn unwritable_record_dir_is_reported_as_degraded() {
    let h = Harness::new();
    // Point record.dir at a regular file so creating the recording directory fails.
    let blocker = h.path("blocker");
    std::fs::write(&blocker, b"x").unwrap();
    h.write_config(&format!("[record]\ndir = \"{}\"\n", blocker.display()));
    h.start_daemon();
    let reply = h.run_json(&["record", "start"]);
    assert_eq!(reply["ok"], json!(false));
    let status = h.run_json(&["daemon", "status"]);
    assert_eq!(status["running"], json!(true));
    assert!(
        status["degraded"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d.as_str().unwrap().starts_with("record:")),
        "degraded: {}",
        status["degraded"]
    );
}

#[test]
fn doctor_includes_permission_hints_when_capture_is_missing() {
    let h = Harness::new().with_env("SKYDRIVE_FAKE_NO_CAPTURE", "1");
    h.start_daemon();
    let v = h.run_json(&["doctor", "--json"]);
    let hints = v["hints"].as_array().unwrap();
    assert!(
        hints
            .iter()
            .any(|h| h.as_str().unwrap().contains("Screen Recording")),
        "hints: {hints:?}"
    );
    assert_eq!(v["permissions"]["screen_recording"], json!(false));
}

#[test]
fn doctor_has_no_capture_hint_when_permitted() {
    let h = Harness::new();
    h.start_daemon();
    let v = h.run_json(&["doctor", "--json"]);
    assert_eq!(v["permissions"]["screen_recording"], json!(true));
    assert_eq!(v["hints"].as_array().unwrap().len(), 0);
}

#[test]
fn step_exceeding_two_second_bound_reports_timeout_and_keeps_going() {
    let h = Harness::new().with_env("SKYDRIVE_FAKE_SLOW_MS", "2300");
    h.start_daemon();
    let reply = h.run_json(&[
        "act",
        r#"{"action":{"click":{"target":{"x":100,"y":100}}},"verify":false}"#,
    ]);
    assert_eq!(reply["ok"], json!(true));
    assert_eq!(reply["landed"], json!(false));
    assert_eq!(reply["results"][0]["error"]["code"], json!("timeout"));
    let status = h.run_json(&["daemon", "status"]);
    assert_eq!(status["running"], json!(true));
}

#[test]
fn overlay_annotate_accepts_a_target_monitor() {
    let h = Harness::new();
    h.start_daemon();
    let reply = send_raw(
        &h,
        "overlay_annotate",
        json!({"monitor_id": "fake-0", "shapes": [{"circle": {"x": 0.5, "y": 0.5, "r": 0.1, "space": "norm"}}]}),
    );
    assert_eq!(reply["ok"], json!(true));
    assert_eq!(reply["monitor_id"], json!("fake-0"));
    assert_eq!(reply["shapes"], json!(1));
    assert_eq!(reply["skipped"], json!(0));
    // An unknown monitor id falls back to the primary display but is still accepted.
    let fallback = send_raw(
        &h,
        "overlay_annotate",
        json!({"monitor_id": "nope", "shapes": []}),
    );
    assert_eq!(fallback["ok"], json!(true));
    assert_eq!(fallback["monitor_id"], json!("fake-0"));
}

#[test]
fn replay_speed_paces_text_output_without_re_executing() {
    let h = Harness::new();
    let rec_dir = h.path("data/recordings/20260101T000000Z-paced");
    std::fs::create_dir_all(&rec_dir).unwrap();
    std::fs::write(
        rec_dir.join("events.jsonl"),
        concat!(
            "{\"seq\":1,\"ts\":\"2026-01-01T00:00:00.000Z\",\"kind\":\"observe\",\"observation_id\":\"obs-1\"}\n",
            "{\"seq\":2,\"ts\":\"2026-01-01T00:00:00.200Z\",\"kind\":\"act\",\"target\":\"click\",\"landed\":true}\n",
            "{\"seq\":3,\"ts\":\"2026-01-01T00:00:00.400Z\",\"kind\":\"act_result\",\"target\":\"click\",\"landed\":true}\n"
        ),
    )
    .unwrap();
    std::fs::write(rec_dir.join("meta.json"), "{\"unclean\":false}").unwrap();

    let start = std::time::Instant::now();
    let out = h.run(&["replay", rec_dir.to_str().unwrap(), "--speed", "1000"]);
    let elapsed = start.elapsed();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("act_result"), "stdout: {text}");
    assert!(
        elapsed < std::time::Duration::from_millis(1500),
        "paced too slow: {elapsed:?}"
    );

    // A speed of 0/negative disables pacing rather than failing.
    let out = h.run(&["replay", rec_dir.to_str().unwrap(), "--speed", "0"]);
    assert!(out.status.success());
}

#[test]
fn doctor_publishes_measured_cpu_and_memory() {
    let h = Harness::new();
    h.start_daemon();
    let v = h.run_json(&["doctor", "--json"]);
    assert_eq!(v["ok"], json!(true));
    let measured = &v["measured"];
    assert!(
        measured["daemon_rss_peak_mb"].as_f64().unwrap() > 0.0,
        "measured: {measured}"
    );
    assert!(
        measured["daemon_cpu_percent"].as_f64().is_some(),
        "measured: {measured}"
    );
    assert!(
        measured["capture_ms"].as_f64().is_some(),
        "measured: {measured}"
    );
    assert_eq!(measured["cpu_sample_ms"], json!(500));
}

#[test]
fn permissions_request_and_status_report_state() {
    let h = Harness::new();
    h.start_daemon();
    let status = h.run_json(&["permissions", "status", "--json"]);
    assert_eq!(status["ok"], json!(true));
    assert_eq!(status["permissions"]["screen_recording"], json!(true));
    assert_eq!(status["hints"].as_array().unwrap().len(), 0);

    let request = h.run_json(&["permissions", "request", "--json"]);
    assert_eq!(request["ok"], json!(true));
    assert_eq!(request["prompted"], json!(true));
    assert_eq!(request["permissions"]["screen_recording"], json!(true));
    // The daemon records that it prompted for this binary stamp.
    assert!(h.path("permissions_prompted").exists());
    let marker = std::fs::read_to_string(h.path("permissions_prompted")).unwrap();
    assert!(marker.contains(':'), "marker stamp: {marker}");
}

#[test]
fn permissions_status_reports_hints_when_capture_is_missing() {
    let h = Harness::new().with_env("SKYDRIVE_FAKE_NO_CAPTURE", "1");
    h.start_daemon();
    let status = h.run_json(&["permissions", "status", "--json"]);
    assert_eq!(status["ok"], json!(true));
    assert_eq!(status["permissions"]["screen_recording"], json!(false));
    assert!(
        status["hints"]
            .as_array()
            .unwrap()
            .iter()
            .any(|hint| hint.as_str().unwrap().contains("Screen Recording"))
    );
}

#[test]
fn daemon_install_reports_launch_agent_unit() {
    let h = Harness::new();
    let out = h.run(&["daemon", "install", "--json"]);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "install json: {e}\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    assert_eq!(v["ok"], json!(true));
    let unit = v["unit"].as_str().unwrap();
    assert!(
        unit.starts_with(h.dir.path().to_str().unwrap()),
        "unit inside SKYDRIVE_HOME: {unit}"
    );
    let content = std::fs::read_to_string(unit).expect("unit file");
    assert!(content.contains("skydrive"), "unit: {content}");
}

#[test]
fn act_return_observation_includes_a_fresh_observation() {
    let h = Harness::new();
    h.start_daemon();
    h.run_json(&["observe", "--json"]);
    let reply = h.run_json(&[
        "act",
        r#"{"action":{"click":{"target":{"x":50,"y":50}}},"return_observation":true}"#,
    ]);
    assert_eq!(reply["ok"], json!(true));
    let obs = &reply["observation"];
    assert_eq!(obs["ok"], json!(true));
    assert_eq!(obs["monitor_id"], json!("fake-0"));
    assert_eq!(obs["elements"].as_array().unwrap().len(), 3);
    assert!(obs["observation_id"].as_str().unwrap().starts_with("obs-"));
}

#[test]
fn replay_frames_modes_filter_events() {
    let h = Harness::new();
    let rec_dir = h.path("data/recordings/20260101T000000Z-frames");
    std::fs::create_dir_all(rec_dir.join("frames")).unwrap();
    std::fs::write(
        rec_dir.join("events.jsonl"),
        concat!(
            "{\"seq\":1,\"ts\":\"2026-01-01T00:00:00.000Z\",\"kind\":\"observe\",\"observation_id\":\"obs-1\"}\n",
            "{\"seq\":2,\"ts\":\"2026-01-01T00:00:01.000Z\",\"kind\":\"observe\",\"observation_id\":\"obs-2\"}\n",
            "{\"seq\":3,\"ts\":\"2026-01-01T00:00:02.000Z\",\"kind\":\"act\",\"target\":\"click\",\"landed\":true}\n"
        ),
    )
    .unwrap();
    std::fs::write(rec_dir.join("frames/obs-1.png"), b"png").unwrap();
    std::fs::write(rec_dir.join("meta.json"), "{\"unclean\":false}").unwrap();

    let none = h.run_json(&[
        "replay",
        rec_dir.to_str().unwrap(),
        "--json",
        "--frames",
        "none",
    ]);
    let none_kinds: Vec<&str> = none["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(none_kinds, vec!["act"]);

    let on_change = h.run_json(&[
        "replay",
        rec_dir.to_str().unwrap(),
        "--json",
        "--frames",
        "on-change",
    ]);
    let on_change_kinds: Vec<&str> = on_change["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(on_change_kinds, vec!["observe", "act"]);
    assert_eq!(on_change["events"][0]["observation_id"], json!("obs-1"));

    let all = h.run_json(&[
        "replay",
        rec_dir.to_str().unwrap(),
        "--json",
        "--frames",
        "all",
    ]);
    assert_eq!(all["events"].as_array().unwrap().len(), 3);
}

#[test]
fn sigkill_mid_recording_leaves_unclean_recording_that_replay_reads() {
    let h = Harness::new();
    h.start_daemon();
    let started = h.run_json(&["record", "start"]);
    let dir = started["dir"].as_str().unwrap().to_string();
    h.run_json(&["observe", "--json"]);
    let pid = send_raw(&h, "__ping", json!({}))["pid"].as_u64().unwrap();
    let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
    std::thread::sleep(std::time::Duration::from_millis(200));

    // Next call auto-starts a fresh daemon, which marks the orphaned recording unclean.
    let obs = h.run_json_autostart(&["observe", "--json"]);
    assert_eq!(obs["ok"], json!(true));

    let meta: Value = serde_json::from_str(
        &std::fs::read_to_string(std::path::Path::new(&dir).join("meta.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(meta["unclean"], json!(true));
    let replay = h.run_json(&["replay", &dir, "--json"]);
    assert_eq!(replay["ok"], json!(true));
    assert_eq!(replay["unclean"], json!(true));
    assert!(
        replay["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["kind"] == json!("observe"))
    );
    assert!(replay["frames"].as_object().unwrap().len() >= 1);
}

#[test]
fn session_stop_after_cancel_does_not_leak_into_the_next_batch() {
    let h = Harness::new();
    h.start_daemon();
    // A stop request with no active batch must not cancel the next action.
    let stop = send_raw(&h, "session_stop", json!({}));
    assert_eq!(stop["ok"], json!(true));
    let reply = h.run_json(&["act", r#"{"click":{"target":{"x":100,"y":100}}}"#]);
    assert_eq!(reply["ok"], json!(true));
    assert_eq!(reply["landed"], json!(true));
    assert_eq!(reply["results"][0]["landed"], json!(true));
}

#[test]
fn press_and_focus_land_via_accessibility_state_when_pixels_do_not_change() {
    // Static frame: the pixel verifier can never report a change, so `press`/`focus`
    // must land through the AX state fingerprint instead.
    let h = Harness::new().with_env("SKYDRIVE_FAKE_STATIC", "1");
    h.start_daemon();
    let obs = h.run_json(&["observe", "--json"]);
    let elements = obs["elements"].as_array().unwrap();
    let button = elements
        .iter()
        .find(|e| e["role"] == json!("AXButton"))
        .unwrap()["ref"]
        .as_str()
        .unwrap()
        .to_string();
    // The fixture's focused element is the text field, so focusing the button is a change.
    let pressed = h.run_json(&["act", &json!({"press": {"ref": button}}).to_string()]);
    assert_eq!(pressed["ok"], json!(true));
    assert_eq!(
        pressed["results"][0]["landed"],
        json!(true),
        "press: {pressed:?}"
    );

    // A plain click still uses pixel verification and reports landed:false on a static screen.
    let clicked = h.run_json(&["act", r#"{"click":{"target":{"x":100,"y":100}}}"#]);
    assert_eq!(clicked["landed"], json!(false));

    // Re-observe so the stored elements reflect the post-press titles, then focus.
    h.run_json(&["observe", "--json"]);
    let focused = h.run_json(&["act", &json!({"focus": {"ref": button}}).to_string()]);
    assert_eq!(
        focused["results"][0]["landed"],
        json!(true),
        "focus: {focused:?}"
    );
    let obs = h.run_json(&["observe", "--json"]);
    assert_eq!(obs["focused"]["ref"], json!(button));
}

#[test]
fn observe_without_image_skips_capture_and_survives_capture_denied() {
    let h = Harness::new().with_env("SKYDRIVE_FAKE_NO_CAPTURE", "1");
    h.start_daemon();
    let obs = h.run_json(&["observe", "--json", "--no-image"]);
    assert_eq!(obs["ok"], json!(true), "no-image observe: {obs:?}");
    assert_eq!(obs["bytes"], json!(0));
    assert_eq!(obs["image"]["width"], json!(800));
    assert_eq!(obs["elements"].as_array().unwrap().len(), 3);
    assert_eq!(obs["focused"]["ref"], json!("e3"));
    assert!(obs.get("image_b64").is_none());

    let denied = h.run_json(&["observe", "--json"]);
    assert_eq!(denied["ok"], json!(false));
    assert_eq!(denied["error"]["code"], json!("capture_denied"));
}

#[test]
fn multi_display_observe_overlay_and_status_by_monitor_id() {
    let displays = json!([
        {"monitor_id": "m0", "display_id": "d0", "width": 800, "height": 600, "scale": 1.0, "origin_x": 0.0, "origin_y": 0.0, "primary": true},
        {"monitor_id": "m1", "display_id": "d1", "width": 400, "height": 300, "scale": 1.0, "origin_x": 800.0, "origin_y": 0.0, "primary": false}
    ]);
    let h = Harness::new().with_env("SKYDRIVE_FAKE_DISPLAYS", &displays.to_string());
    h.start_daemon();

    let status = h.run_json(&["daemon", "status"]);
    let listed = status["displays"].as_array().unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[1]["monitor_id"], json!("m1"));
    assert_eq!(listed[1]["width"], json!(400));
    assert_eq!(listed[1]["origin_x"], json!(800.0));

    // Default observe selects the monitor under the pointer (primary / origin 0,0).
    let primary = h.run_json(&["observe", "--json"]);
    assert_eq!(primary["monitor_id"], json!("m0"));
    assert_eq!(primary["image"]["width"], json!(800));

    // Explicit monitor_id selects the second monitor and returns its pixels.
    let second = h.run_json(&["observe", "--json", "--monitor", "m1"]);
    assert_eq!(second["ok"], json!(true));
    assert_eq!(second["monitor_id"], json!("m1"));
    assert_eq!(second["image"]["width"], json!(400));
    assert_eq!(second["image"]["height"], json!(300));
    assert_eq!(second["image"]["origin_x"], json!(800.0));

    // ROI coordinates are relative to the selected monitor's screenshot pixels.
    let roi = h.run_json(&[
        "observe",
        "--json",
        "--monitor",
        "m1",
        "--roi",
        "10,20,50,40",
    ]);
    assert_eq!(roi["ok"], json!(true));
    assert_eq!(roi["monitor_id"], json!("m1"));
    assert_eq!(roi["image"]["width"], json!(50));
    assert_eq!(roi["image"]["height"], json!(40));
    assert_eq!(roi["image"]["roi_origin"], json!([10, 20]));
    let too_big = h.run_json(&[
        "observe",
        "--json",
        "--monitor",
        "m1",
        "--roi",
        "380,280,50,40",
    ]);
    assert_eq!(too_big["ok"], json!(false));

    // An action on a ref resolves that ref's element (frames are in monitor px).
    h.run_json(&["observe", "--json", "--monitor", "m0"]);
    let clicked = h.run_json(&["act", r#"{"click":{"target":{"ref":"e2"}}}"#]);
    assert_eq!(clicked["landed"], json!(true));

    // Overlay annotation accepts the second monitor id.
    let overlay = send_raw(
        &h,
        "overlay_annotate",
        json!({"monitor_id": "m1", "shapes": [{"circle": {"x": 200, "y": 150, "r": 20}}], "auto_clear_ms": 1000}),
    );
    assert_eq!(overlay["ok"], json!(true));
    assert_eq!(overlay["monitor_id"], json!("m1"));
    assert_eq!(overlay["shapes"], json!(1));

    // Unknown monitor ids are rejected for observe/act.
    let unknown = h.run_json(&["observe", "--json", "--monitor", "nope"]);
    assert_eq!(unknown["ok"], json!(false));
    assert_eq!(unknown["error"]["code"], json!("bad_request"));
}

/// macOS-only: the `skydrive __hud` helper must release what an overlay cycle allocates.
/// AppKit autoreleases temporaries during each tick/render; without a per-tick
/// autorelease pool `vmmap` showed +5.5 MB of footprint per overlay cycle that never
/// came back. Skips cleanly when the test host has no window server / `vmmap`.
#[cfg(target_os = "macos")]
fn process_footprint_mb(pid: u32) -> Option<f64> {
    let out = Command::new("vmmap")
        .args(["--summary", &pid.to_string()])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text
        .lines()
        .find(|l| l.trim_start().starts_with("Physical footprint:"))?;
    let rest = line.split(':').nth(1)?.trim();
    let number: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let value: f64 = number.parse().ok()?;
    Some(match rest.chars().last()? {
        'K' | 'k' => value / 1024.0,
        'G' | 'g' => value * 1024.0,
        'B' | 'b' => value / (1024.0 * 1024.0),
        _ => value,
    })
}

#[cfg(target_os = "macos")]
#[test]
fn hud_helper_footprint_returns_to_idle_after_overlay_cycles() {
    use std::sync::mpsc;
    use std::time::Duration;

    let mut child = Command::new(env!("CARGO_BIN_EXE_skydrive"))
        .args(["__hud", "--anchor", "top-right"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn __hud");
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let _ = reader.read_line(&mut line);
        let _ = tx.send(line.trim().to_string());
        let mut sink = String::new();
        while reader.read_line(&mut sink).map(|n| n > 0).unwrap_or(false) {
            sink.clear();
        }
    });
    let first = match rx.recv_timeout(Duration::from_secs(8)) {
        Ok(line) => line,
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            return; // no window server: nothing to measure here
        }
    };
    if first != "ready" {
        let _ = child.kill();
        let _ = child.wait();
        return; // HUD cannot be created in this environment
    }
    let Some(idle) = process_footprint_mb(child.id()) else {
        let _ = child.kill();
        let _ = child.wait();
        return; // vmmap unavailable
    };
    let mut stdin = child.stdin.take().unwrap();
    let show = r#"{"cmd":"overlay","shapes":[{"shape":"box","x":100,"y":100,"w":300,"h":200}],"hover_to_clear":false,"auto_clear_ms":400}"#;
    let clear = r#"{"cmd":"overlay","shapes":[],"hover_to_clear":false,"auto_clear_ms":null}"#;
    let mut after = idle;
    for _ in 0..4 {
        writeln!(stdin, "{show}").unwrap();
        let _ = stdin.flush();
        std::thread::sleep(Duration::from_millis(600));
        writeln!(stdin, "{clear}").unwrap();
        let _ = stdin.flush();
        std::thread::sleep(Duration::from_millis(900));
        after = process_footprint_mb(child.id()).unwrap_or(after);
    }
    let _ = writeln!(stdin, "{}", r#"{"cmd":"quit"}"#);
    let _ = child.wait();
    assert!(
        after <= idle + 3.0,
        "HUD helper footprint grew across overlay cycles: idle {idle:.1} MB -> {after:.1} MB after 4 cycles"
    );
}

#[test]
fn observe_reports_active_window_and_focused_window() {
    let h = Harness::new();
    h.start_daemon();
    let v = h.run_json(&["observe", "--json"]);
    assert_eq!(v["ok"], json!(true));
    assert_eq!(v["active_window"]["app"], json!("fake.app"));
    assert_eq!(v["active_window"]["name"], json!("Fake App"));
    assert_eq!(v["active_window"]["pid"], json!(4242));
    assert_eq!(v["active_window"]["title"], json!("Fake Window"));
    assert_eq!(v["active_window"]["source"], json!("fake"));
    assert_eq!(v["focused_window"]["pid"], json!(4242));
    let degraded = v["degraded"].as_array().unwrap();
    assert!(
        degraded.iter().all(|d| d != "semantics:no-focused-element"),
        "degraded: {degraded:?}"
    );
}

#[test]
fn observe_active_window_fixture_is_reported_verbatim() {
    let h = Harness::new();
    let aw = json!({
        "app": "com.brave.Browser",
        "name": "Brave Browser",
        "pid": 912,
        "title": "Home / X",
        "bounds": [0.0, 0.0, 1470.0, 919.0],
        "layer": 0,
        "source": "cg"
    });
    let h = h.with_env("SKYDRIVE_FAKE_ACTIVE_WINDOW", &aw.to_string());
    h.start_daemon();
    let v = h.run_json(&["observe", "--json"]);
    assert_eq!(v["active_window"]["app"], json!("com.brave.Browser"));
    assert_eq!(v["active_window"]["pid"], json!(912));
    assert_eq!(v["active_window"]["title"], json!("Home / X"));
    assert_eq!(
        v["active_window"]["bounds"],
        json!([0.0, 0.0, 1470.0, 919.0])
    );
    assert_eq!(v["active_window"]["source"], json!("cg"));
}

#[test]
fn observe_change_gate_omits_unchanged_image() {
    let h = Harness::new();
    h.start_daemon();
    let first = h.run_json(&["observe", "--json", "--image", "changed"]);
    assert_eq!(first["ok"], json!(true));
    assert!(first["bytes"].as_u64().unwrap() > 0, "first: {first}");
    assert_eq!(first["image_unchanged"], json!(false));
    let hash1 = first["frame_hash"].as_str().unwrap().to_string();
    assert_eq!(hash1.len(), 16, "frame_hash: {hash1}");
    assert_eq!(first["image"]["width"], json!(800));

    // Same screen again: image bytes are omitted, elements are still returned.
    let second = h.run_json(&["observe", "--json", "--image", "changed"]);
    assert_eq!(second["ok"], json!(true));
    assert_eq!(second["bytes"], json!(0));
    assert_eq!(second["image_unchanged"], json!(true));
    assert_eq!(second["frame_hash"], json!(hash1));
    assert_eq!(second["image"]["width"], json!(800));
    assert!(!second["elements"].as_array().unwrap().is_empty());

    // A dispatched action changes the fake frame, so the next observation sends it.
    let click = h.run_json(&["act", r#"{"click":{"target":{"ref":"e2"}},"verify":false}"#]);
    assert_eq!(click["results"][0]["error"], Value::Null);
    let third = h.run_json(&["observe", "--json", "--image", "changed"]);
    assert_eq!(third["ok"], json!(true));
    assert!(third["bytes"].as_u64().unwrap() > 0);
    assert_eq!(third["image_unchanged"], json!(false));
    assert_ne!(third["frame_hash"], json!(hash1));
}

#[test]
fn observe_change_gate_ignores_blinking_cursor_but_sees_text_change() {
    let h = Harness::new().with_env("SKYDRIVE_FAKE_BLINK_CURSOR", "1");
    h.start_daemon();
    let first = h.run_json(&["observe", "--json", "--image", "changed"]);
    assert_eq!(first["ok"], json!(true));
    assert!(first["bytes"].as_u64().unwrap() > 0);
    assert_eq!(first["image_unchanged"], json!(false));
    let hash1 = first["frame_hash"].as_str().unwrap().to_string();

    // The cursor blinks off: a tiny change must not resend the image.
    let second = h.run_json(&["observe", "--json", "--image", "changed"]);
    assert_eq!(
        second["bytes"],
        json!(0),
        "cursor blink must not resend: {second}"
    );
    assert_eq!(second["image_unchanged"], json!(true));
    assert_eq!(second["frame_hash"], json!(hash1));

    // It blinks back on: still the same view.
    let third = h.run_json(&["observe", "--json", "--image", "changed"]);
    assert_eq!(
        third["bytes"],
        json!(0),
        "cursor blink must not resend: {third}"
    );
    assert_eq!(third["image_unchanged"], json!(true));

    // New content (a real screen change) does resend the image.
    let click = h.run_json(&["act", r#"{"click":{"target":{"ref":"e2"}},"verify":false}"#]);
    assert_eq!(click["results"][0]["error"], Value::Null);
    let fourth = h.run_json(&["observe", "--json", "--image", "changed"]);
    assert!(
        fourth["bytes"].as_u64().unwrap() > 0,
        "real change must resend: {fourth}"
    );
    assert_eq!(fourth["image_unchanged"], json!(false));
    assert_ne!(fourth["frame_hash"], json!(hash1));
}

#[test]
fn observe_image_modes_keep_default_compatible() {
    let h = Harness::new();
    h.start_daemon();
    // Default and "always" send the image every time.
    for args in [
        vec!["observe", "--json"],
        vec!["observe", "--json", "--image", "always"],
    ] {
        let a = h.run_json(&args);
        let b = h.run_json(&args);
        assert!(a["bytes"].as_u64().unwrap() > 0, "first: {a}");
        assert!(b["bytes"].as_u64().unwrap() > 0, "second: {b}");
        assert!(a.get("image_unchanged").is_none(), "not gated: {a}");
    }
    // include_image=false wins and skips capture/hash.
    let no = h.run_json(&["observe", "--json", "--no-image", "--image", "changed"]);
    assert_eq!(no["ok"], json!(true));
    assert_eq!(no["bytes"], json!(0));
    assert!(no.get("frame_hash").is_none());
    let bogus = h.run_json(&["observe", "--json", "--image", "bogus"]);
    assert_eq!(bogus["ok"], json!(false));
    assert_eq!(bogus["error"]["code"], json!("bad_request"));
}

#[test]
fn observe_crop_to_window_returns_window_crop() {
    let h = Harness::new();
    let private = json!({
        "app": "com.brave.Browser", "name": "Brave Browser", "pid": 912,
        "title": "GitHub - Brave (Private)", "bounds": [100.0, 50.0, 400.0, 300.0],
        "layer": 0, "window_id": 11, "source": "cg"
    });
    let h = h.with_env("SKYDRIVE_FAKE_WINDOWS", &json!([private]).to_string());
    h.start_daemon();

    let cropped = h.run_json(&[
        "observe",
        "--json",
        "--app",
        "com.brave.Browser",
        "--window-title",
        "Private",
        "--crop-to-window",
    ]);
    assert_eq!(cropped["ok"], json!(true), "reply: {cropped}");
    assert_eq!(cropped["image"]["width"], json!(400));
    assert_eq!(cropped["image"]["height"], json!(300));
    assert_eq!(cropped["image"]["roi_origin"], json!([100, 50]));
    assert!(cropped["bytes"].as_u64().unwrap() > 0);
    assert!(!cropped["elements"].as_array().unwrap().is_empty());

    let full = h.run_json(&[
        "observe",
        "--json",
        "--app",
        "com.brave.Browser",
        "--window-title",
        "Private",
    ]);
    assert_eq!(full["image"]["width"], json!(800));
    assert_eq!(full["image"]["height"], json!(600));

    let no_app = h.run_json(&["observe", "--json", "--crop-to-window"]);
    assert_eq!(no_app["ok"], json!(false));
    assert_eq!(no_app["error"]["code"], json!("bad_request"));

    let both = h.run_json(&[
        "observe",
        "--json",
        "--app",
        "com.brave.Browser",
        "--window-title",
        "Private",
        "--crop-to-window",
        "--roi",
        "0,0,100,100",
    ]);
    assert_eq!(both["ok"], json!(false));
    assert_eq!(both["error"]["code"], json!("bad_request"));
}

#[test]
fn observe_app_filter_targets_named_app_after_open() {
    let h = Harness::new();
    h.start_daemon();
    // The default fake window is fake.app: asking for Brave fails loudly.
    let miss = h.run_json(&["observe", "--json", "--app", "com.brave.Browser"]);
    assert_eq!(miss["ok"], json!(false));
    assert_eq!(miss["error"]["code"], json!("bad_request"));

    let opened = h.run_json(&[
        "act",
        &json!({"open_app": {"bundle_id": "com.brave.Browser", "name": "Brave Browser"}})
            .to_string(),
    ]);
    assert_eq!(opened["ok"], json!(true));
    assert_eq!(opened["landed"], json!(true));
    assert_eq!(opened["active_window"]["app"], json!("com.brave.Browser"));
    assert_eq!(opened["results"][0]["landed"], json!(true));
    assert!(opened["results"][0]["elapsed_ms"].is_u64());
    assert!(opened["elapsed_ms"].is_u64());

    let obs = h.run_json(&["observe", "--json", "--app", "com.brave.Browser"]);
    assert_eq!(obs["ok"], json!(true));
    assert_eq!(obs["active_window"]["app"], json!("com.brave.Browser"));
    assert_eq!(obs["focused_window"]["app"], json!("com.brave.Browser"));
    assert_eq!(obs["focused_window"]["pid"], json!(4242));
}

#[test]
fn observe_window_selector_and_guard_refuse_input_to_another_window() {
    let h = Harness::new();
    let normal = json!({
        "app": "com.brave.Browser",
        "name": "Brave Browser",
        "path": "/Applications/Brave Browser.app",
        "pid": 912,
        "title": "GitHub - Brave",
        "bounds": [0.0, 0.0, 1470.0, 919.0],
        "layer": 0,
        "window_id": 10,
        "source": "cg"
    });
    let private = json!({
        "app": "com.brave.Browser",
        "name": "Brave Browser",
        "path": "/Applications/Brave Browser.app",
        "pid": 912,
        "title": "GitHub - Brave (Private)",
        "bounds": [900.0, 400.0, 1400.0, 900.0],
        "layer": 0,
        "window_id": 11,
        "source": "cg"
    });
    let h = h.with_env(
        "SKYDRIVE_FAKE_WINDOWS",
        &json!([normal, private]).to_string(),
    );
    h.start_daemon();

    // App-only observe lists both windows and flags the ambiguity.
    let obs = h.run_json(&["observe", "--json", "--app", "com.brave.Browser"]);
    assert_eq!(obs["ok"], json!(true));
    assert_eq!(obs["windows"].as_array().unwrap().len(), 2);
    assert_eq!(obs["focused_window"]["window_id"], json!(10));
    let degraded = obs["degraded"].as_array().unwrap();
    assert!(
        degraded.iter().any(|d| d == "semantics:multiple-windows"),
        "degraded: {degraded:?}"
    );

    // A window-selected observe returns that window even when another window
    // of the same app is frontmost, and flags that it is not frontmost.
    let obs = h.run_json(&[
        "observe",
        "--json",
        "--app",
        "com.brave.Browser",
        "--window-title",
        "Private",
    ]);
    assert_eq!(obs["ok"], json!(true));
    assert_eq!(obs["focused_window"]["window_id"], json!(11));
    assert_eq!(
        obs["focused_window"]["title"],
        json!("GitHub - Brave (Private)")
    );
    assert_eq!(obs["active_window"]["window_id"], json!(10));
    let degraded = obs["degraded"].as_array().unwrap();
    assert!(
        degraded
            .iter()
            .any(|d| d == "semantics:selected-window-not-frontmost"),
        "degraded: {degraded:?}"
    );

    // Keyboard input is refused: the frontmost window is the other window.
    let key = h.run_json(&["act", r#"{"action":{"type":{"text":"x"}},"verify":false}"#]);
    assert_eq!(key["ok"], json!(true));
    assert_eq!(key["results"][0]["error"]["code"], json!("window_mismatch"));

    // Pointer input in the non-selected window's area is refused too.
    let click = h.run_json(&[
        "act",
        r#"{"action":{"click":{"target":{"x":20,"y":20}}},"verify":false}"#,
    ]);
    assert_eq!(
        click["results"][0]["error"]["code"],
        json!("window_mismatch")
    );

    // Activating app + window_title raises the selected window; input succeeds.
    let act = h.run_json(&[
        "act",
        &json!({
            "app": "com.brave.Browser",
            "window_title": "Private",
            "action": {"type": {"text": "x"}},
            "verify": false
        })
        .to_string(),
    ]);
    assert_eq!(act["ok"], json!(true));
    assert!(act["results"][0]["error"].is_null(), "reply: {act}");
    assert_eq!(act["active_window"]["window_id"], json!(11));

    // An ambiguous window selector is a loud error with candidates.
    let ambiguous = h.run_json(&[
        "observe",
        "--json",
        "--app",
        "com.brave.Browser",
        "--window-title",
        "GitHub",
    ]);
    assert_eq!(ambiguous["ok"], json!(false));
    assert_eq!(ambiguous["error"]["code"], json!("bad_request"));
}

#[test]
fn window_selector_fields_require_app() {
    let h = Harness::new();
    h.start_daemon();
    let obs = h.run_json(&["observe", "--json", "--window-title", "Private"]);
    assert_eq!(obs["ok"], json!(false));
    assert_eq!(obs["error"]["code"], json!("bad_request"));
    let act = h.run_json(&[
        "act",
        r#"{"window_title":"Private","action":{"key":{"chord":["cmd","l"]}},"verify":false}"#,
    ]);
    assert_eq!(act["ok"], json!(false));
    assert_eq!(act["error"]["code"], json!("bad_request"));
}

#[test]
fn act_activate_app_reports_landed_elapsed_and_updates_active_window() {
    let h = Harness::new();
    let log = h.path("actions.log");
    let h = h.with_env("SKYDRIVE_FAKE_LOG", log.to_str().unwrap());
    h.start_daemon();
    let out = h.run_json(&[
        "act",
        &json!({"activate_app": {"bundle_id": "com.brave.Browser"}}).to_string(),
    ]);
    assert_eq!(out["ok"], json!(true));
    assert_eq!(out["landed"], json!(true));
    assert_eq!(out["active_window"]["app"], json!("com.brave.Browser"));
    let step = &out["results"][0];
    assert_eq!(step["landed"], json!(true));
    assert!(step["elapsed_ms"].is_u64());
    assert!(out["elapsed_ms"].is_u64());
    let logged = std::fs::read_to_string(&log).unwrap();
    assert!(
        logged.contains("\"action\":\"activate_app\""),
        "actions log: {logged}"
    );
}

#[test]
fn open_app_by_path_selects_and_reports_bundle_path() {
    let h = Harness::new();
    h.start_daemon();
    let opened = h.run_json(&[
        "act",
        &json!({"open_app": {"path": "/Applications/Terminal.app"}}).to_string(),
    ]);
    assert_eq!(opened["ok"], json!(true));
    assert_eq!(opened["landed"], json!(true));
    assert_eq!(
        opened["active_window"]["path"],
        json!("/Applications/Terminal.app")
    );
    assert_eq!(opened["results"][0]["landed"], json!(true));

    // observe --app recognizes a path-shaped value as a bundle path
    let obs = h.run_json(&["observe", "--json", "--app", "/Applications/Terminal.app"]);
    assert_eq!(obs["ok"], json!(true));
    assert_eq!(
        obs["active_window"]["path"],
        json!("/Applications/Terminal.app")
    );
    assert_eq!(
        obs["focused_window"]["path"],
        json!("/Applications/Terminal.app")
    );

    // a different path is not a match
    let miss = h.run_json(&[
        "observe",
        "--json",
        "--app",
        "/System/Applications/Utilities/Terminal.app",
    ]);
    assert_eq!(miss["ok"], json!(false));
    assert_eq!(miss["error"]["code"], json!("bad_request"));
}

#[test]
fn act_activate_app_by_path_lands() {
    let h = Harness::new();
    h.start_daemon();
    let out = h.run_json(&[
        "act",
        &json!({"activate_app": {"path": "/System/Applications/Utilities/Terminal.app"}})
            .to_string(),
    ]);
    assert_eq!(out["ok"], json!(true));
    assert_eq!(out["landed"], json!(true));
    assert_eq!(
        out["active_window"]["path"],
        json!("/System/Applications/Utilities/Terminal.app")
    );
}

#[test]
fn act_activate_app_failure_is_reported_per_step() {
    let h = Harness::new();
    let h = h.with_env("SKYDRIVE_FAKE_ACTIVATE_FAILS", "1");
    h.start_daemon();
    let out = h.run_json(&[
        "act",
        &json!({"action": {"activate_app": {"name": "Brave Browser"}}}).to_string(),
    ]);
    assert_eq!(out["ok"], json!(true));
    assert_eq!(out["landed"], json!(false));
    assert_eq!(out["results"][0]["error"]["code"], json!("timeout"));
    assert!(out["results"][0]["elapsed_ms"].is_u64());
}

#[test]
fn act_wait_action_sleeps_and_reports_elapsed() {
    let h = Harness::new();
    h.start_daemon();
    let out = h.run_json(&[
        "act",
        &json!({"wait": {"ms": 60}, "verify": false}).to_string(),
    ]);
    assert_eq!(out["ok"], json!(true));
    assert_eq!(out["landed"], json!(true));
    let elapsed = out["results"][0]["elapsed_ms"].as_u64().unwrap();
    assert!(elapsed >= 45, "elapsed_ms {elapsed}");
}

#[test]
fn act_app_field_activates_before_steps() {
    let h = Harness::new();
    let log = h.path("actions.log");
    let h = h.with_env("SKYDRIVE_FAKE_LOG", log.to_str().unwrap());
    h.start_daemon();
    let out = h.run_json(&[
        "act",
        &json!({"app": "Brave Browser", "key": {"chord": ["cmd", "2"]}, "verify": false})
            .to_string(),
    ]);
    assert_eq!(out["ok"], json!(true));
    assert_eq!(out["active_window"]["name"], json!("Brave Browser"));
    let logged = std::fs::read_to_string(&log).unwrap();
    let activate_at = logged
        .find("\"action\":\"activate_app\"")
        .expect("activate logged");
    let key_at = logged.find("\"action\":\"key\"").expect("key logged");
    assert!(
        activate_at < key_at,
        "activate must precede the key: {logged}"
    );
}

#[test]
fn act_return_observation_waits_settle_before_capture() {
    let h = Harness::new();
    h.start_daemon();
    let out = h.run_json(&[
        "act",
        &json!({
            "key": {"chord": ["cmd", "1"]},
            "return_observation": true,
            "settle_ms": 80,
            "verify": false
        })
        .to_string(),
    ]);
    assert_eq!(out["ok"], json!(true));
    assert_eq!(out["settle_ms"], json!(80));
    assert!(out["elapsed_ms"].as_u64().unwrap() >= 70);
    let obs = &out["observation"];
    assert_eq!(obs["ok"], json!(true));
    assert_eq!(obs["active_window"]["app"], json!("fake.app"));
    assert!(obs["observation_id"].as_str().unwrap().starts_with("obs-"));
}

#[test]
fn observe_flags_focused_window_mismatch_and_missing_focused_element() {
    let h = Harness::new();
    let other = json!({
        "app": "other.app",
        "name": "Other",
        "pid": 9999,
        "title": "Other Window",
        "source": "fake"
    });
    let h = h
        .with_env("SKYDRIVE_FAKE_FOCUSED_WINDOW", &other.to_string())
        .with_env("SKYDRIVE_FAKE_NO_FOCUSED", "1");
    h.start_daemon();
    let v = h.run_json(&["observe", "--json"]);
    let degraded = v["degraded"].as_array().unwrap();
    assert!(
        degraded.iter().any(|d| d == "semantics:focus-mismatch"),
        "degraded: {degraded:?}"
    );
    assert!(
        degraded.iter().any(|d| d == "semantics:no-focused-element"),
        "degraded: {degraded:?}"
    );
    assert_eq!(v["focused"], Value::Null);
    assert_eq!(v["focused_window"]["pid"], json!(9999));
}

#[test]
fn observe_flags_frontmost_resolution_mismatch() {
    let h = Harness::new();
    let aw = json!({
        "app": "com.brave.Browser",
        "name": "Brave Browser",
        "pid": 912,
        "title": "Brave",
        "bounds": [0.0, 0.0, 1000.0, 800.0],
        "layer": 0,
        "source": "cg",
        "mismatch": "ax=912,workspace=85635,cg=912"
    });
    let h = h.with_env("SKYDRIVE_FAKE_ACTIVE_WINDOW", &aw.to_string());
    h.start_daemon();
    let v = h.run_json(&["observe", "--json"]);
    assert_eq!(
        v["active_window"]["mismatch"],
        json!("ax=912,workspace=85635,cg=912")
    );
    let degraded = v["degraded"].as_array().unwrap();
    assert!(
        degraded.iter().any(|d| d == "semantics:frontmost-mismatch"),
        "degraded: {degraded:?}"
    );
}

#[test]
fn observe_config_defaults_apply_and_args_override() {
    let h = Harness::new();
    h.write_config("[observe]\nmax_size = [400, 300]\nformat = \"jpeg\"\n");
    h.start_daemon();
    let v = h.run_json(&["observe", "--json"]);
    assert_eq!(v["format"], json!("jpeg"));
    assert_eq!(v["image"]["width"], json!(400));
    assert_eq!(v["image"]["height"], json!(300));
    let clipped = h.run_json(&[
        "observe",
        "--json",
        "--format",
        "png",
        "--max-size",
        "200x150",
    ]);
    assert_eq!(clipped["format"], json!("png"));
    assert_eq!(clipped["image"]["width"], json!(200));
    assert_eq!(clipped["image"]["height"], json!(150));
}

#[test]
fn persisted_event_log_records_observations_and_actions() {
    let h = Harness::new();
    h.start_daemon();
    let _ = h.run_json(&["observe", "--json", "--no-image"]);
    let _ = h.run_json(&[
        "act",
        &json!({"wait": {"ms": 5}, "verify": false}).to_string(),
    ]);
    let log = h.path("data/events.jsonl");
    let text = std::fs::read_to_string(&log).expect("events.jsonl under SKYDRIVE_HOME/data");
    let lines: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        lines
            .iter()
            .any(|f| f["kind"] == json!("observe")
                && f["detail"]["active_window"]["pid"] == json!(4242)),
        "lines: {lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|f| f["kind"] == json!("act") && f["detail"]["elapsed_ms"].is_u64()),
        "lines: {lines:?}"
    );

    let h2 = Harness::new();
    h2.write_config("[runtime]\nevents_log = false\n");
    h2.start_daemon();
    let _ = h2.run_json(&["observe", "--json", "--no-image"]);
    assert!(!h2.path("data/events.jsonl").exists());
}

#[test]
fn cli_events_from_log_prints_persisted_lines() {
    let h = Harness::new();
    h.start_daemon();
    let _ = h.run_json(&["observe", "--json", "--no-image"]);
    let out = h.run(&["events", "--from-log"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("\"kind\":\"observe\""), "stdout: {text}");
}

#[test]
fn act_invalidates_the_warm_capture_cache() {
    let h = Harness::new();
    let log = h.path("actions.log");
    let h = h.with_env("SKYDRIVE_FAKE_LOG", log.to_str().unwrap());
    h.start_daemon();
    let out = h.run_json(&[
        "act",
        &json!({"wait": {"ms": 5}, "verify": false}).to_string(),
    ]);
    assert_eq!(out["ok"], json!(true));
    let logged = std::fs::read_to_string(&log).unwrap();
    assert!(
        logged.contains("\"action\":\"invalidate_frame_cache\""),
        "actions log: {logged}"
    );
}
