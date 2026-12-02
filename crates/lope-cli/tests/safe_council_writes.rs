//! CW-6.2 regression tests: safe council writes across all 6 upstream requirements.
//!
//! 1. Typed config state + fail-closed mutators on invalid/unreadable files.
//! 2. Lossless import of the exact legacy SleepBanana starter (both cw61 byte fixtures).
//! 3. Cross-process lock held from load through rename (20x concurrent race + lock timeout).
//! 4. Versioned `lope team list --json` with separate PATH availability, never invoking providers.
//! 5. No-discovery run mode (`--no-discovery` and `LOPE_NO_DISCOVERY=1`) with distinct exit code.
//! 6. Disabled built-in tombstones persisted, listed, and cleared on re-enable.

use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Barrier};
use std::thread;
use tempfile::TempDir;

const LOPE_BIN: &str = env!("CARGO_BIN_EXE_lope");

/// Exact cw61 `logs/legacy-empty.before.config` (84 bytes).
const LEGACY_EMPTY_BYTES: &[u8] =
    b"{\n  \"primary\": \"claude\",\n  \"validators\": [],\n  \"parallel\": true,\n  \"timeout\": 900\n}\n";
const LEGACY_EMPTY_SHA256: &str = "dc0ad4e5ebf6778c11e8aad7036cd262321003cd84a60939ab3e8b56052496c6";

/// Exact cw61 `logs/legacy-populated.before.config` (112 bytes).
const LEGACY_POPULATED_BYTES: &[u8] = b"{\n  \"primary\": \"codex\",\n  \"validators\": [\n    \"codex\",\n    \"gemini\"\n  ],\n  \"parallel\": true,\n  \"timeout\": 900\n}\n";
const LEGACY_POPULATED_SHA256: &str = "e301187ce845e7ec27352f250fcaa3a8d47888dac283f6caefbfcebd22f26ea1";

const EXIT_NO_VALIDATORS: i32 = 78;

fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98,
        0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786,
        0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8,
        0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
        0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819,
        0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a,
        0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] =
        [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64) * 8;
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(chunk[4 * i..4 * i + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    }
    h.iter().map(|x| format!("{x:08x}")).collect()
}

struct Sandbox {
    _dir: TempDir,
    lope_home: PathBuf,
    home: PathBuf,
    work: PathBuf,
    bin: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let lope_home = root.join("lope-home");
        let home = root.join("home");
        let work = root.join("work");
        let bin = root.join("bin");
        fs::create_dir_all(&lope_home).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&bin).unwrap();
        Self { _dir: dir, lope_home, home, work, bin }
    }

    fn config_path(&self) -> PathBuf {
        self.lope_home.join("config.json")
    }

    fn write_config_bytes(&self, bytes: &[u8]) {
        fs::write(self.config_path(), bytes).unwrap();
    }

    fn read_config_bytes(&self) -> Vec<u8> {
        fs::read(self.config_path()).unwrap()
    }

    /// Put a stub binary on PATH that records any accidental execution to `log_path`.
    fn install_stub(&self, name: &str, log_path: &Path) -> PathBuf {
        let p = self.bin.join(name);
        let script = format!("#!/bin/sh\necho invoked >> \"{}\"\nexit 99\n", log_path.display());
        fs::write(&p, script).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    fn cmd(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        let mut c = Command::new(LOPE_BIN);
        c.args(args)
            .current_dir(&self.work)
            .env_clear()
            .env("LOPE_HOME", &self.lope_home)
            .env("HOME", &self.home)
            .env("LOPE_WORKDIR", &self.work)
            .env("PATH", &self.bin)
            .env("LOPE_PYTHON", "/nonexistent/cw62-python");
        for (k, v) in extra_env {
            c.env(k, v);
        }
        c.output().expect("spawn lope")
    }
}

#[test]
fn cw62_1_mutators_refuse_invalid_and_nested_invalid_configs_without_writing() {
    let cases: &[(&str, &[u8])] = &[
        ("invalid_json", b"{"),
        ("invalid_validators_type", br#"{"version":1,"validators":"claude","primary":"","note":"keep"}"#),
        (
            "nested_providers_object",
            br#"{"version":1,"validators":["codex"],"primary":"codex","providers":{"bad":true}}"#,
        ),
        (
            "nested_providers_non_object_entry",
            br#"{"version":1,"validators":["codex"],"primary":"codex","providers":["oops"]}"#,
        ),
        (
            "nested_disabled_object",
            br#"{"version":1,"validators":["codex"],"primary":"codex","disabled":{"codex":true}}"#,
        ),
        (
            "nested_learned_adapters_list",
            br#"{"version":1,"validators":["codex"],"primary":"codex","learned_adapters":[]}"#,
        ),
        ("legacy_empty_rejected_by_mutators", LEGACY_EMPTY_BYTES),
        ("legacy_populated_rejected_by_mutators", LEGACY_POPULATED_BYTES),
    ];

    let mutations: &[&[&str]] = &[
        &["team", "enable", "opencode"],
        &["team", "disable", "codex"],
        &["team", "add", "custom-one", "--cmd", "echo {prompt}"],
        &["team", "remove", "codex"],
    ];

    for (label, raw) in cases {
        for argv in mutations {
            let sb = Sandbox::new();
            sb.write_config_bytes(raw);
            let out = sb.cmd(argv, &[]);
            assert!(
                !out.status.success(),
                "case={label} argv={argv:?}: expected non-zero exit, got 0; stdout={}",
                String::from_utf8_lossy(&out.stdout)
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.to_lowercase().contains("invalid") || stderr.to_lowercase().contains("refus"),
                "case={label} argv={argv:?}: expected clear refusal on stderr, got: {stderr}"
            );
            assert_eq!(sb.read_config_bytes(), *raw, "case={label} argv={argv:?}: config bytes must remain untouched");
        }
    }
}

#[test]
fn cw62_1_mutators_refuse_unreadable_config_without_writing() {
    if unsafe { libc::geteuid() } == 0 {
        // Root bypasses mode 0000 permissions.
        return;
    }
    let sb = Sandbox::new();
    let raw = br#"{"version":1,"validators":["codex"],"primary":"codex","timeout":480,"parallel":true,"providers":[]}"#;
    sb.write_config_bytes(raw);
    fs::set_permissions(sb.config_path(), fs::Permissions::from_mode(0o000)).unwrap();

    for argv in [
        &["team", "enable", "opencode"][..],
        &["team", "disable", "codex"][..],
        &["team", "add", "custom-one", "--cmd", "echo {prompt}"][..],
        &["team", "remove", "codex"][..],
    ] {
        let out = sb.cmd(argv, &[]);
        assert!(!out.status.success(), "unreadable config argv={argv:?}: expected non-zero exit");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.to_lowercase().contains("unreadable") || stderr.to_lowercase().contains("permission"),
            "unreadable config argv={argv:?}: expected clear stderr message, got: {stderr}"
        );
    }

    fs::set_permissions(sb.config_path(), fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(sb.read_config_bytes(), raw);
}

#[test]
fn cw62_2_import_legacy_starter_exact_fixtures_and_rejects_other_versionless() {
    assert_eq!(LEGACY_EMPTY_BYTES.len(), 84);
    assert_eq!(sha256_hex(LEGACY_EMPTY_BYTES), LEGACY_EMPTY_SHA256);
    assert_eq!(LEGACY_POPULATED_BYTES.len(), 112);
    assert_eq!(sha256_hex(LEGACY_POPULATED_BYTES), LEGACY_POPULATED_SHA256);

    // 1. Empty starter converts losslessly to v1.
    {
        let sb = Sandbox::new();
        sb.write_config_bytes(LEGACY_EMPTY_BYTES);
        let out = sb.cmd(&["team", "import-legacy-starter"], &[]);
        assert!(
            out.status.success(),
            "import empty starter failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let v: Value = serde_json::from_slice(&sb.read_config_bytes()).unwrap();
        assert_eq!(v["version"], 1);
        assert_eq!(v["validators"], serde_json::json!([]));
        assert_eq!(v["primary"], "claude");
        assert_eq!(v["parallel"], true);
        assert_eq!(v["timeout"], 900);
    }

    // 2. Populated starter converts losslessly to v1 keeping members, primary, parallel, timeout.
    {
        let sb = Sandbox::new();
        sb.write_config_bytes(LEGACY_POPULATED_BYTES);
        let out = sb.cmd(&["team", "import-legacy-starter"], &[]);
        assert!(
            out.status.success(),
            "import populated starter failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let v: Value = serde_json::from_slice(&sb.read_config_bytes()).unwrap();
        assert_eq!(v["version"], 1);
        assert_eq!(v["validators"], serde_json::json!(["codex", "gemini"]));
        assert_eq!(v["primary"], "codex");
        assert_eq!(v["parallel"], true);
        assert_eq!(v["timeout"], 900);

        // Subsequent `team enable opencode` preserves imported roster, primary and timeout 900.
        let en = sb.cmd(&["team", "enable", "opencode"], &[]);
        assert!(en.status.success(), "enable after import failed: {}", String::from_utf8_lossy(&en.stderr));
        let v2: Value = serde_json::from_slice(&sb.read_config_bytes()).unwrap();
        assert_eq!(v2["validators"], serde_json::json!(["codex", "gemini", "opencode"]));
        assert_eq!(v2["primary"], "codex");
        assert_eq!(v2["timeout"], 900);
        assert_eq!(v2["parallel"], true);
    }

    // 3. Other versionless shapes stay invalid and untouched.
    let bad_shapes: &[(&str, &[u8])] = &[
        ("missing_timeout", br#"{"primary":"codex","validators":["codex"],"parallel":true}"#),
        ("extra_key", br#"{"primary":"codex","validators":["codex"],"parallel":true,"timeout":900,"extra":1}"#),
        ("primary_mismatch", br#"{"primary":"claude","validators":["codex"],"parallel":true,"timeout":900}"#),
        ("unknown_id", br#"{"primary":"mystery","validators":["mystery"],"parallel":true,"timeout":900}"#),
        (
            "too_many_members",
            br#"{"primary":"codex","validators":["codex","claude","gemini","opencode"],"parallel":true,"timeout":900}"#,
        ),
        ("bool_timeout", br#"{"primary":"codex","validators":["codex"],"parallel":true,"timeout":true}"#),
        (
            "already_v1",
            br#"{"version":1,"validators":["codex"],"primary":"codex","parallel":true,"timeout":900,"providers":[]}"#,
        ),
    ];
    for (label, raw) in bad_shapes {
        let sb = Sandbox::new();
        sb.write_config_bytes(raw);
        let out = sb.cmd(&["team", "import-legacy-starter"], &[]);
        assert!(!out.status.success(), "expected rejection for {label}");
        assert_eq!(sb.read_config_bytes(), *raw, "{label}: bytes must be untouched");
    }
}

#[test]
fn cw62_3_concurrent_team_enable_race_20_trials_loses_zero_updates() {
    let sb = Sandbox::new();
    let blank_v1 = br#"{"version":1,"validators":[],"primary":"","timeout":480,"parallel":true,"providers":[]}"#;

    for trial in 1..=20 {
        sb.write_config_bytes(blank_v1);
        let barrier = Arc::new(Barrier::new(3));
        let lope_home = sb.lope_home.clone();
        let home = sb.home.clone();
        let work = sb.work.clone();
        let bin = sb.bin.clone();

        let spawn_enabler = |id: &'static str| {
            let b = Arc::clone(&barrier);
            let lh = lope_home.clone();
            let hm = home.clone();
            let wk = work.clone();
            let bn = bin.clone();
            thread::spawn(move || {
                b.wait();
                Command::new(LOPE_BIN)
                    .args(["team", "enable", id])
                    .current_dir(&wk)
                    .env_clear()
                    .env("LOPE_HOME", &lh)
                    .env("HOME", &hm)
                    .env("LOPE_WORKDIR", &wk)
                    .env("PATH", &bn)
                    .env("LOPE_PYTHON", "/nonexistent/cw62-python")
                    .output()
                    .expect("spawn concurrent enable")
            })
        };

        let h1 = spawn_enabler("codex");
        let h2 = spawn_enabler("claude");
        barrier.wait();

        let o1 = h1.join().unwrap();
        let o2 = h2.join().unwrap();
        assert!(o1.status.success(), "trial {trial}: codex failed: {}", String::from_utf8_lossy(&o1.stderr));
        assert!(o2.status.success(), "trial {trial}: claude failed: {}", String::from_utf8_lossy(&o2.stderr));

        let v: Value = serde_json::from_slice(&sb.read_config_bytes()).unwrap();
        let got: BTreeSet<String> =
            v["validators"].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect();
        let want: BTreeSet<String> = ["codex".to_string(), "claude".to_string()].into_iter().collect();
        assert_eq!(got, want, "trial {trial}: lost update! config={v}");
    }

    // Forced-contention race (mirrors cw61 `race-lock`): hold config.json.lock across launch,
    // then release; both writers must queue cleanly and preserve both additions.
    {
        use std::os::unix::io::AsRawFd;
        sb.write_config_bytes(blank_v1);
        let lock_path = sb.lope_home.join("config.json.lock");
        let lock_file = fs::OpenOptions::new().create(true).append(true).read(true).open(&lock_path).unwrap();
        assert_eq!(unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);

        let barrier = Arc::new(Barrier::new(3));
        let spawn_enabler = |id: &'static str| {
            let b = Arc::clone(&barrier);
            let lh = sb.lope_home.clone();
            let hm = sb.home.clone();
            let wk = sb.work.clone();
            let bn = sb.bin.clone();
            thread::spawn(move || {
                b.wait();
                Command::new(LOPE_BIN)
                    .args(["team", "enable", id])
                    .current_dir(&wk)
                    .env_clear()
                    .env("LOPE_HOME", &lh)
                    .env("HOME", &hm)
                    .env("LOPE_WORKDIR", &wk)
                    .env("PATH", &bn)
                    .env("LOPE_PYTHON", "/nonexistent/cw62-python")
                    .output()
                    .expect("spawn contended enable")
            })
        };
        let h1 = spawn_enabler("codex");
        let h2 = spawn_enabler("claude");
        barrier.wait();
        thread::sleep(std::time::Duration::from_millis(120));
        unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_UN) };
        drop(lock_file);

        let o1 = h1.join().unwrap();
        let o2 = h2.join().unwrap();
        assert!(o1.status.success(), "contended codex failed: {}", String::from_utf8_lossy(&o1.stderr));
        assert!(o2.status.success(), "contended claude failed: {}", String::from_utf8_lossy(&o2.stderr));
        let v: Value = serde_json::from_slice(&sb.read_config_bytes()).unwrap();
        let got: BTreeSet<String> =
            v["validators"].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect();
        let want: BTreeSet<String> = ["codex".to_string(), "claude".to_string()].into_iter().collect();
        assert_eq!(got, want, "forced-contention race lost update! config={v}");
    }
}

#[test]
fn cw62_3_lock_timeout_fails_cleanly_without_modifying_config() {
    use std::os::unix::io::AsRawFd;

    let sb = Sandbox::new();
    let initial =
        br#"{"version":1,"validators":["codex"],"primary":"codex","timeout":480,"parallel":true,"providers":[]}"#;
    sb.write_config_bytes(initial);

    let lock_path = sb.lope_home.join("config.json.lock");
    let lock_file = fs::OpenOptions::new().create(true).append(true).read(true).open(&lock_path).unwrap();
    assert_eq!(unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);

    let mut child = Command::new(LOPE_BIN)
        .args(["team", "enable", "claude"])
        .current_dir(&sb.work)
        .env_clear()
        .env("LOPE_HOME", &sb.lope_home)
        .env("HOME", &sb.home)
        .env("LOPE_WORKDIR", &sb.work)
        .env("PATH", &sb.bin)
        .env("LOPE_PYTHON", "/nonexistent/cw62-python")
        .env("LOPE_CONFIG_LOCK_TIMEOUT", "0.2")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let start = std::time::Instant::now();
    let timed_out = loop {
        if child.try_wait().unwrap().is_some() {
            break false;
        }
        if start.elapsed() > std::time::Duration::from_secs(3) {
            let _ = child.kill();
            break true;
        }
        thread::sleep(std::time::Duration::from_millis(20));
    };
    let out = child.wait_with_output().unwrap();
    unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_UN) };
    drop(lock_file);

    assert!(!timed_out, "lope hung on held lock instead of timing out");
    assert!(!out.status.success(), "expected lock timeout failure, got exit 0");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.to_lowercase().contains("lock") && stderr.to_lowercase().contains("timed out"),
        "expected lock timeout error on stderr, got: {stderr}"
    );
    assert_eq!(sb.read_config_bytes(), initial);
}

#[test]
fn cw62_4_team_list_json_versioned_with_path_availability_and_no_provider_invocation() {
    let sb = Sandbox::new();
    let invoke_log = sb.lope_home.join("invoked.log");
    sb.install_stub("codex", &invoke_log);
    sb.install_stub("claude", &invoke_log);
    let custom_bin = sb.install_stub("my-custom-bin", &invoke_log);

    // 1. Missing config (and read-only: must not create config.json or lock file)
    let out = sb.cmd(&["team", "list", "--json"], &[]);
    assert!(out.status.success(), "list --json missing failed: {}", String::from_utf8_lossy(&out.stderr));
    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["schema"], 1);
    assert_eq!(j["configState"], "missing");
    assert_eq!(j["legacyStarter"], false);
    assert_eq!(j["active"].as_array().unwrap().len(), 0);
    assert_eq!(j["disabled"].as_array().unwrap().len(), 0);
    assert!(!sb.config_path().exists(), "list --json must not create config.json");
    assert!(!sb.lope_home.join("config.json.lock").exists(), "list --json must not create config.json.lock");

    // 2. Valid team with active built-ins (one on PATH, one off PATH), custom subprocess, custom HTTP, disabled custom
    assert!(sb.cmd(&["team", "enable", "codex", "gemini"], &[]).status.success());
    let custom_cmd = format!("{} {{prompt}}", custom_bin.display());
    assert!(sb.cmd(&["team", "add", "my-sub", "--cmd", &custom_cmd], &[]).status.success());
    assert!(sb
        .cmd(
            &[
                "team",
                "add",
                "my-http",
                "--url",
                "http://127.0.0.1:1/v1/chat/completions",
                "--model",
                "m",
                "--disabled",
            ],
            &[],
        )
        .status
        .success());
    assert!(sb.cmd(&["team", "disable", "gemini"], &[]).status.success());

    let out = sb.cmd(&["team", "list", "--json"], &[]);
    assert!(out.status.success(), "list --json valid failed: {}", String::from_utf8_lossy(&out.stderr));
    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["schema"], 1);
    assert_eq!(j["configState"], "valid");
    assert_eq!(j["primary"], "codex");

    let active = j["active"].as_array().unwrap();
    let active_ids: Vec<&str> = active.iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert_eq!(active_ids, vec!["codex", "my-sub"]);
    assert_eq!(active[0]["pathAvailable"], true);
    assert_eq!(active[1]["pathAvailable"], true);

    let disabled = j["disabled"].as_array().unwrap();
    let disabled_ids: Vec<&str> = disabled.iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert!(disabled_ids.contains(&"gemini"), "disabled={disabled:?}");
    assert!(disabled_ids.contains(&"my-http"), "disabled={disabled:?}");
    let gem = disabled.iter().find(|m| m["id"] == "gemini").unwrap();
    assert_eq!(gem["pathAvailable"], false);

    // 3. Invalid config reports configState="invalid" cleanly in JSON
    sb.write_config_bytes(b"{");
    let out = sb.cmd(&["team", "list", "--json"], &[]);
    assert!(out.status.success(), "list --json invalid should emit structured JSON");
    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["schema"], 1);
    assert_eq!(j["configState"], "invalid");
    assert_eq!(j["legacyStarter"], false);
    assert!(j["configReason"].as_str().is_some_and(|s| !s.is_empty()));

    // 4. Exact legacy starter reports configState="invalid" with legacyStarter=true
    sb.write_config_bytes(LEGACY_POPULATED_BYTES);
    let out = sb.cmd(&["team", "list", "--json"], &[]);
    assert!(out.status.success());
    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(j["schema"], 1);
    assert_eq!(j["configState"], "invalid");
    assert_eq!(j["legacyStarter"], true);

    // 5. Unreadable config reports configState="unreadable"
    if unsafe { libc::geteuid() } != 0 {
        fs::set_permissions(sb.config_path(), fs::Permissions::from_mode(0o000)).unwrap();
        let out = sb.cmd(&["team", "list", "--json"], &[]);
        fs::set_permissions(sb.config_path(), fs::Permissions::from_mode(0o600)).unwrap();
        assert!(out.status.success());
        let j: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(j["schema"], 1);
        assert_eq!(j["configState"], "unreadable");
        assert!(j["configReason"].as_str().is_some_and(|s| !s.is_empty()));
    }

    // Stub binary was NEVER invoked across all list --json calls.
    assert!(!invoke_log.exists(), "provider binary must never be invoked by team list --json");
}

#[test]
fn cw62_5_no_discovery_mode_exits_distinctly_without_discovery_or_writes() {
    let sb = Sandbox::new();
    let invoke_log = sb.lope_home.join("invoked.log");
    sb.install_stub("claude", &invoke_log);

    // Flag form with missing config
    let out_flag = sb.cmd(&["ask", "--no-discovery", "hello"], &[]);
    assert_eq!(
        out_flag.status.code(),
        Some(EXIT_NO_VALIDATORS),
        "expected distinct exit {EXIT_NO_VALIDATORS}, got {:?}; stderr={}",
        out_flag.status.code(),
        String::from_utf8_lossy(&out_flag.stderr)
    );
    let err = String::from_utf8_lossy(&out_flag.stderr).to_lowercase();
    assert!(err.contains("no validators") && err.contains("discovery"), "stderr={err}");
    assert!(!sb.config_path().exists(), "no-discovery must not write config");
    assert!(!invoke_log.exists(), "no-discovery must not invoke stub CLI");

    // Env form with valid empty v1 config
    sb.write_config_bytes(
        br#"{"version":1,"validators":[],"primary":"","timeout":480,"parallel":true,"providers":[]}"#,
    );
    let out_env = sb.cmd(&["ask", "hello"], &[("LOPE_NO_DISCOVERY", "1")]);
    assert_eq!(
        out_env.status.code(),
        Some(EXIT_NO_VALIDATORS),
        "expected distinct exit {EXIT_NO_VALIDATORS}, got {:?}; stderr={}",
        out_env.status.code(),
        String::from_utf8_lossy(&out_env.stderr)
    );
    assert!(!invoke_log.exists(), "no-discovery env must not invoke stub CLI");
}

#[test]
fn cw62_6_disabled_builtin_tombstone_persists_lists_and_clears_on_enable() {
    let sb = Sandbox::new();
    let invoke_log = sb.lope_home.join("invoked.log");
    sb.install_stub("codex", &invoke_log);
    sb.install_stub("gemini", &invoke_log);

    assert!(sb.cmd(&["team", "enable", "codex", "gemini"], &[]).status.success());
    assert!(sb.cmd(&["team", "disable", "gemini"], &[]).status.success());

    // Persisted in config.json under `disabled`.
    let v: Value = serde_json::from_slice(&sb.read_config_bytes()).unwrap();
    assert_eq!(v["validators"], serde_json::json!(["codex"]));
    assert_eq!(v["disabled"], serde_json::json!(["gemini"]));

    // Human `team list` shows gemini as disabled, NOT as an available built-in.
    let list_txt = sb.cmd(&["team", "list"], &[]);
    assert!(list_txt.status.success());
    let stdout = String::from_utf8_lossy(&list_txt.stdout);
    assert!(stdout.contains("Disabled") && stdout.contains("gemini"), "stdout={stdout}");
    assert!(!stdout.contains("Available built-ins"), "disabled builtin must not appear in Available:\n{stdout}");

    // JSON `team list --json` shows gemini in disabled (with pathAvailable=true), not active/available.
    let list_json = sb.cmd(&["team", "list", "--json"], &[]);
    assert!(list_json.status.success());
    let j: Value = serde_json::from_slice(&list_json.stdout).unwrap();
    assert!(j["disabled"].as_array().unwrap().iter().any(|m| m["id"] == "gemini" && m["pathAvailable"] == true));
    assert!(!j["available"].as_array().unwrap().iter().any(|m| m["id"] == "gemini"));

    // Re-enabling a different built-in preserves existing tombstones.
    assert!(sb.cmd(&["team", "enable", "opencode"], &[]).status.success());
    let v_mid: Value = serde_json::from_slice(&sb.read_config_bytes()).unwrap();
    assert_eq!(v_mid["validators"], serde_json::json!(["codex", "opencode"]));
    assert_eq!(v_mid["disabled"], serde_json::json!(["gemini"]));

    // Re-enabling gemini removes its tombstone cleanly.
    assert!(sb.cmd(&["team", "enable", "gemini"], &[]).status.success());
    let v_after: Value = serde_json::from_slice(&sb.read_config_bytes()).unwrap();
    assert_eq!(v_after["validators"], serde_json::json!(["codex", "opencode", "gemini"]));
    assert!(v_after.get("disabled").is_none(), "empty disabled list should be omitted: {v_after}");
    assert!(!invoke_log.exists());
}
