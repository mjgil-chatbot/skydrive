// 0BSD — see LICENSE.
//! Shared harness: an isolated SKYDRIVE_HOME per test with the fake backend.

use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

pub struct Harness {
    pub dir: TempDir,
    pub bin: PathBuf,
    pub extra_env: Vec<(String, String)>,
}

impl Harness {
    pub fn new() -> Self {
        let bin = PathBuf::from(env!("CARGO_BIN_EXE_skydrive"));
        Self {
            dir: tempfile::tempdir().expect("tempdir"),
            bin,
            extra_env: Vec::new(),
        }
    }

    pub fn with_env(mut self, key: &str, value: &str) -> Self {
        self.extra_env.push((key.to_string(), value.to_string()));
        self
    }

    pub fn write_config(&self, toml: &str) {
        std::fs::write(self.dir.path().join("config.toml"), toml).unwrap();
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn base_command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(&self.bin);
        cmd.args(args);
        cmd.env("SKYDRIVE_HOME", self.dir.path());
        cmd.env("SKYDRIVE_BACKEND", "fake");
        cmd.env("SKYDRIVE_NO_AUTOSTART", "1");
        cmd.env_remove("SKYDRIVE_HUD");
        cmd.env_remove("SKYDRIVE_FAKE_STATIC");
        cmd.env_remove("SKYDRIVE_FAKE_NO_DISPLAY");
        cmd.env_remove("SKYDRIVE_FAKE_NO_CAPTURE");
        for (k, v) in &self.extra_env {
            cmd.env(k, v);
        }
        cmd
    }

    pub fn run(&self, args: &[&str]) -> Output {
        self.base_command(args).output().expect("run skydrive")
    }

    pub fn run_json(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
            panic!(
                "expected JSON from {:?}: {e}\nstdout={stdout}\nstderr={}",
                args,
                String::from_utf8_lossy(&out.stderr)
            )
        })
    }

    /// Run a command with auto-start enabled (the default daemon behaviour).
    pub fn run_autostart(&self, args: &[&str]) -> Output {
        let mut cmd = self.base_command(args);
        cmd.env_remove("SKYDRIVE_NO_AUTOSTART");
        cmd.output().expect("run skydrive")
    }

    pub fn run_json_autostart(&self, args: &[&str]) -> Value {
        let out = self.run_autostart(args);
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
            panic!(
                "expected JSON from {:?}: {e}\nstdout={stdout}\nstderr={}",
                args,
                String::from_utf8_lossy(&out.stderr)
            )
        })
    }

    pub fn start_daemon(&self) {
        let out = self.run(&["daemon", "start"]);
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("started"),
            "daemon start failed: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    pub fn stop_final(&self) {
        let out = self.run(&["daemon", "stop", "--final"]);
        let _ = out;
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = self.run(&["daemon", "stop", "--final"]);
    }
}

pub fn elements_fixture(harness: &Harness, elements: Value) -> PathBuf {
    let path = harness.path("elements.json");
    std::fs::write(&path, serde_json::to_string_pretty(&elements).unwrap()).unwrap();
    path
}
