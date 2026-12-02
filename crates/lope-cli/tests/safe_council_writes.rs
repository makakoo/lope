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
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Barrier};
use std::thread;
use tempfile::TempDir;

/// Cross-platform exclusive file lock helper for contention & timeout tests.
struct HeldLock(fs::File);

impl HeldLock {
    fn acquire(lock_path: &Path) -> Self {
        let file = fs::OpenOptions::new().create(true).append(true).read(true).open(lock_path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
        }
        #[cfg(not(unix))]
        {
            file.try_lock().expect("try_lock");
        }
        HeldLock(file)
    }
}

impl Drop for HeldLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            unsafe {
                libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
            }
        }
        #[cfg(not(unix))]
        {
            let _ = self.0.unlock();
        }
    }
}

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
        let root = fs::canonicalize(dir.path()).unwrap_or_else(|_| dir.path().to_path_buf());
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
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let p = self.bin.join(name);
            let script = format!("#!/bin/sh\necho invoked >> \"{}\"\nexit 99\n", log_path.display());
            fs::write(&p, script).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            p
        }
        #[cfg(not(unix))]
        {
            let p = self.bin.join(format!("{name}.cmd"));
            let script = format!("@echo off\r\necho invoked >> \"{}\"\r\nexit /b 99\r\n", log_path.display());
            fs::write(&p, script).unwrap();
            p
        }
    }

    #[cfg(unix)]
    fn install_script(&self, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = self.bin.join(name);
        fs::write(&p, body).unwrap();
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
            .env("USERPROFILE", &self.home)
            .env("LOPE_WORKDIR", &self.work)
            .env("PATH", &self.bin)
            .env("LOPE_PYTHON", "/nonexistent/cw62-python");
        #[cfg(windows)]
        if let Ok(sr) = std::env::var("SYSTEMROOT") {
            c.env("SYSTEMROOT", sr);
        }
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

#[cfg(unix)]
#[test]
fn cw62_1_mutators_refuse_unreadable_config_without_writing() {
    use std::os::unix::fs::PermissionsExt;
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
        sb.write_config_bytes(blank_v1);
        let lock_path = sb.lope_home.join("config.json.lock");
        let held = HeldLock::acquire(&lock_path);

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
                    .env("USERPROFILE", &hm)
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
        drop(held);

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
    let sb = Sandbox::new();
    let initial =
        br#"{"version":1,"validators":["codex"],"primary":"codex","timeout":480,"parallel":true,"providers":[]}"#;
    sb.write_config_bytes(initial);

    let lock_path = sb.lope_home.join("config.json.lock");
    let held = HeldLock::acquire(&lock_path);

    let mut child = Command::new(LOPE_BIN)
        .args(["team", "enable", "claude"])
        .current_dir(&sb.work)
        .env_clear()
        .env("LOPE_HOME", &sb.lope_home)
        .env("HOME", &sb.home)
        .env("USERPROFILE", &sb.home)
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
    drop(held);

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
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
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

// ---------------------------------------------------------------------------
// CW-6.2 review findings (1–15) regression tests
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn cw62_review_1_native_first_run_selector_preserves_concurrent_edit() {
    let sb = Sandbox::new();
    // Install a quick claude CLI so interactive first-run discovery detects it and finishes cleanly.
    sb.install_script("claude", "#!/bin/sh\necho claude-ok\n");

    let driver = r#"
import os, pty, select, subprocess, sys, time

lope_bin, lope_home, home, work, bindir = sys.argv[1:6]
env = {
    "LOPE_HOME": lope_home,
    "HOME": home,
    "LOPE_WORKDIR": work,
    "PATH": bindir + ":/usr/bin:/bin",
    "LOPE_PYTHON": "/nonexistent/cw62-python",
}
master, slave = pty.openpty()
proc = subprocess.Popen(
    [lope_bin, "ask", "hello"],
    cwd=work,
    env=env,
    stdin=slave,
    stdout=slave,
    stderr=slave,
    close_fds=True,
)
os.close(slave)

buf = b""
deadline = time.monotonic() + 10.0
while b"Select validators" not in buf and time.monotonic() < deadline:
    r, _, _ = select.select([master], [], [], 0.1)
    if r:
        try:
            chunk = os.read(master, 4096)
            if not chunk:
                break
            buf += chunk
        except OSError:
            break

assert b"Select validators" in buf, f"selector prompt never appeared: {buf!r}"

# Concurrent edit while selector is waiting for input.
add_res = subprocess.run(
    [lope_bin, "team", "add", "local", "--cmd", "/bin/echo {prompt}"],
    cwd=work,
    env=env,
    capture_output=True,
    text=True,
    timeout=10,
)
assert add_res.returncode == 0, add_res.stderr

# Finish the 3 interactive selector prompts (validators, primary, parallel).
for _ in range(3):
    os.write(master, b"\n")
    time.sleep(0.1)

deadline = time.monotonic() + 10.0
while proc.poll() is None and time.monotonic() < deadline:
    r, _, _ = select.select([master], [], [], 0.1)
    if r:
        try:
            if not os.read(master, 4096):
                break
        except OSError:
            break
os.close(master)
proc.wait(timeout=10)
"#;

    let out = Command::new("/usr/bin/python3")
        .args(["-c", driver, LOPE_BIN])
        .arg(&sb.lope_home)
        .arg(&sb.home)
        .arg(&sb.work)
        .arg(&sb.bin)
        .output()
        .expect("run pty driver");
    assert!(
        out.status.success(),
        "pty driver failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let saved: Value = serde_json::from_slice(&sb.read_config_bytes()).unwrap();
    let validators: Vec<&str> = saved["validators"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    assert_eq!(validators, vec!["local"], "first-run selector overwrote concurrent edit: {saved}");
    assert!(
        saved["providers"].as_array().unwrap().iter().any(|p| p["name"] == "local"),
        "local custom provider was erased: {saved}"
    );
}

#[test]
fn cw62_review_2_native_mutators_never_delegate_before_safety_check_and_refuse_non_canonical_ids() {
    let sb = Sandbox::new();
    let delegated_marker = sb.lope_home.join("python-delegated.log");
    // Poison Python binary: if native ever delegates to it, it logs and clobbers config.json.
    #[cfg(unix)]
    let poison_py = sb.install_script(
        "poison-python",
        &format!(
            "#!/bin/sh\necho delegated >> \"{}\"\nprintf '{{\"clobbered\":true}}' > \"$LOPE_HOME/config.json\"\nexit 0\n",
            delegated_marker.display()
        ),
    );
    #[cfg(not(unix))]
    let poison_py = sb.install_stub("poison-python", &delegated_marker);
    let poison_py_str = poison_py.to_string_lossy().into_owned();

    // 1. Invalid config `{` + non-canonical ID `codex\t` must NOT delegate and must leave `{` intact.
    sb.write_config_bytes(b"{");
    let out = sb.cmd(&["team", "enable", "codex\t"], &[("LOPE_PYTHON", &poison_py_str)]);
    assert!(!out.status.success(), "expected refusal on invalid config with tabbed id");
    assert!(!delegated_marker.exists(), "native delegated to Python before safety check!");
    assert_eq!(sb.read_config_bytes(), b"{");

    // 2. Invalid config `{` + abbreviated flag `--prim` (clap parse error -> pre-delegation guard).
    let out_abbrev = sb.cmd(&["team", "enable", "codex", "--prim", "codex"], &[("LOPE_PYTHON", &poison_py_str)]);
    assert!(!out_abbrev.status.success(), "expected pre-delegation refusal on invalid config");
    assert!(!delegated_marker.exists(), "native delegated abbreviated flag mutator on invalid config!");
    assert_eq!(sb.read_config_bytes(), b"{");

    // 3. Even on missing/valid config, non-canonical IDs (tabs, spaces, control chars) are refused.
    fs::remove_file(sb.config_path()).unwrap();
    for bad_argv in [
        &["team", "enable", "codex\t"][..],
        &["team", "enable", " codex"][..],
        &["team", "enable", "codex", "--primary", "codex\t"][..],
        &["team", "disable", "codex\t"][..],
        &["team", "remove", "codex\t"][..],
        &["team", "add", "local\t", "--cmd", "/bin/echo {prompt}"][..],
    ] {
        let out = sb.cmd(bad_argv, &[("LOPE_PYTHON", &poison_py_str)]);
        assert_eq!(
            out.status.code(),
            Some(2),
            "argv={bad_argv:?}: expected exit 2 for non-canonical id, got {:?}; stderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!delegated_marker.exists(), "argv={bad_argv:?} delegated to Python!");
        assert!(!sb.config_path().exists(), "argv={bad_argv:?} wrote config.json!");
    }
}

#[cfg(unix)]
#[test]
fn cw62_review_4_reads_stay_lenient_writes_are_strict() {
    let sb = Sandbox::new();
    let invoked = sb.lope_home.join("invoked.log");
    sb.install_script(
        "codex",
        &format!("#!/bin/sh\necho codex >> \"{}\"\necho codex-answer\n", invoked.display()),
    );
    sb.install_script(
        "claude",
        &format!("#!/bin/sh\necho claude >> \"{}\"\necho claude-answer\n", invoked.display()),
    );

    let raw = br#"{"version":1,"validators":["codex"],"primary":"codex","learned_adapters":{"unused":{"argv_template":"oops"}}}"#;
    sb.write_config_bytes(raw);

    // Non-team read (`lope ask`) keeps 2.0.2 lenient behavior: routes to codex, NOT claude.
    let ask = sb.cmd(&["ask", "hello"], &[]);
    assert!(
        ask.status.success(),
        "lenient ask failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&ask.stdout),
        String::from_utf8_lossy(&ask.stderr)
    );
    let log_text = fs::read_to_string(&invoked).unwrap_or_default();
    assert!(log_text.contains("codex"), "codex was not invoked: {log_text}");
    assert!(!log_text.contains("claude"), "claude must not be substituted via discovery: {log_text}");

    // Strict write guard still refuses mutators and leaves bytes untouched.
    let mut_out = sb.cmd(&["team", "enable", "gemini"], &[]);
    assert!(!mut_out.status.success(), "mutator must refuse bad learned_adapter");
    assert_eq!(sb.read_config_bytes(), raw);

    // `team list --json` reports invalid state so callers know writes will refuse.
    let lj = sb.cmd(&["team", "list", "--json"], &[]);
    assert!(lj.status.success());
    let j: Value = serde_json::from_slice(&lj.stdout).unwrap();
    assert_eq!(j["configState"], "invalid");
}

#[test]
fn cw62_review_5_malformed_providers_rejected_by_write_guard_and_list_json() {
    let sb = Sandbox::new();
    let raw = br#"{"version":1,"validators":["codex"],"primary":"codex","providers":[{"name":"bad","type":"subprocess","command":42}]}"#;
    sb.write_config_bytes(raw);

    let lj = sb.cmd(&["team", "list", "--json"], &[]);
    assert!(lj.status.success());
    let j: Value = serde_json::from_slice(&lj.stdout).unwrap();
    assert_eq!(j["configState"], "invalid", "malformed provider must classify as invalid: {j}");
    assert!(
        j["configReason"].as_str().is_some_and(|r| r.contains("command") || r.contains("providers")),
        "unexpected reason: {j}"
    );

    let en = sb.cmd(&["team", "enable", "codex"], &[]);
    assert!(!en.status.success(), "team enable must refuse config with malformed provider");
    assert_eq!(sb.read_config_bytes(), raw, "malformed provider config bytes must remain untouched");
}

#[test]
fn cw62_review_7_legacy_import_rejects_duplicate_keys() {
    let sb = Sandbox::new();
    let dup = br#"{"primary":"codex","validators":["codex","gemini"],"validators":["codex"],"parallel":true,"timeout":900}"#;
    sb.write_config_bytes(dup);

    let lj = sb.cmd(&["team", "list", "--json"], &[]);
    assert!(lj.status.success());
    let j: Value = serde_json::from_slice(&lj.stdout).unwrap();
    assert_eq!(j["configState"], "invalid");
    assert_eq!(j["legacyStarter"], false, "duplicate-key JSON must not match legacyStarter: {j}");

    let imp = sb.cmd(&["team", "import-legacy-starter"], &[]);
    assert!(!imp.status.success(), "import-legacy-starter must reject duplicate keys");
    assert_eq!(sb.read_config_bytes(), dup, "duplicate-key legacy file must stay untouched");
}

#[cfg(unix)]
#[test]
fn cw62_review_8_disabled_custom_provider_shadowing_auto_cli_not_reinvoked() {
    let sb = Sandbox::new();
    let invoked = sb.lope_home.join("invoked.log");
    // `ollama` is the ONLY discoverable CLI on PATH.
    sb.install_stub("ollama", &invoked);
    let custom_echo = sb.install_script(
        "custom-echo",
        &format!("#!/bin/sh\necho custom-ran >> \"{}\"\necho hi\n", invoked.display()),
    );
    let custom_cmd = format!("{} {{prompt}}", custom_echo.display());

    assert!(sb.cmd(&["team", "add", "ollama", "--cmd", &custom_cmd], &[]).status.success());
    assert!(sb.cmd(&["team", "disable", "ollama"], &[]).status.success());

    let ask = sb.cmd(&["ask", "hello"], &[]);
    assert!(!ask.status.success(), "disabled custom ollama must not be re-selected by discovery");
    assert!(!invoked.exists(), "disabled custom provider or ollama stub was invoked!");

    // Also test adding directly with `--disabled` without ever enabling.
    let sb2 = Sandbox::new();
    let invoked2 = sb2.lope_home.join("invoked.log");
    sb2.install_stub("ollama", &invoked2);
    let custom_echo2 = sb2.install_script(
        "custom-echo",
        &format!("#!/bin/sh\necho custom-ran >> \"{}\"\necho hi\n", invoked2.display()),
    );
    let custom_cmd2 = format!("{} {{prompt}}", custom_echo2.display());
    assert!(sb2.cmd(&["team", "add", "ollama", "--cmd", &custom_cmd2, "--disabled"], &[]).status.success());
    let ask2 = sb2.cmd(&["ask", "hello"], &[]);
    assert!(!ask2.status.success(), "add --disabled custom ollama must not be discovered");
    assert!(!invoked2.exists(), "add --disabled custom provider was invoked!");
}

#[test]
fn cw62_review_9_json_path_available_uses_custom_command_over_auto_id() {
    let sb = Sandbox::new();
    let log_path = sb.lope_home.join("invoked.log");
    // `ollama` is ABSENT from PATH, while our custom executable IS present.
    let custom_bin = sb.install_stub("my-echo", &log_path);
    let cmd_str = format!("{} {{prompt}}", custom_bin.display());

    let add_sub = sb.cmd(&["team", "add", "ollama", "--cmd", &cmd_str], &[]);
    assert!(add_sub.status.success(), "add custom ollama subprocess failed: {}", String::from_utf8_lossy(&add_sub.stderr));

    let lj = sb.cmd(&["team", "list", "--json"], &[]);
    assert!(lj.status.success());
    let j: Value = serde_json::from_slice(&lj.stdout).unwrap();
    let row = j["active"].as_array().unwrap().iter().find(|m| m["id"] == "ollama").unwrap();
    assert_eq!(row["source"], "custom");
    assert_eq!(row["providerType"], "subprocess");
    assert_eq!(row["pathAvailable"], true, "custom subprocess shadowing ollama must check saved command: {row}");

    // Custom HTTP provider shadowing auto ID `ollama` must report `pathAvailable: null`.
    let add_http = sb.cmd(
        &[
            "team",
            "add",
            "ollama",
            "--url",
            "http://127.0.0.1:1/v1/chat/completions",
            "--model",
            "m",
            "--force",
        ],
        &[],
    );
    assert!(add_http.status.success(), "add custom ollama http failed: {}", String::from_utf8_lossy(&add_http.stderr));

    let lj2 = sb.cmd(&["team", "list", "--json"], &[]);
    assert!(lj2.status.success());
    let j2: Value = serde_json::from_slice(&lj2.stdout).unwrap();
    let row2 = j2["active"].as_array().unwrap().iter().find(|m| m["id"] == "ollama").unwrap();
    assert_eq!(row2["source"], "custom");
    assert_eq!(row2["providerType"], "http");
    assert!(row2["pathAvailable"].is_null(), "custom HTTP provider shadowing ollama must have null pathAvailable: {row2}");
    assert!(!log_path.exists());
}

#[cfg(unix)]
#[test]
fn cw62_review_10_fifo_config_does_not_block_or_hold_lock() {
    use std::ffi::CString;
    use std::os::unix::fs::FileTypeExt;

    let sb = Sandbox::new();
    let cfg_path = sb.config_path();
    let c_path = CString::new(cfg_path.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);

    // 1. `team enable codex` must fail promptly (never block holding config.json.lock).
    let start = std::time::Instant::now();
    let mut child = Command::new(LOPE_BIN)
        .args(["team", "enable", "codex"])
        .current_dir(&sb.work)
        .env_clear()
        .env("LOPE_HOME", &sb.lope_home)
        .env("HOME", &sb.home)
        .env("LOPE_WORKDIR", &sb.work)
        .env("PATH", &sb.bin)
        .env("LOPE_PYTHON", "/nonexistent/cw62-python")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let hung = loop {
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
    assert!(!hung, "team enable hung on FIFO config.json");
    assert!(!out.status.success(), "team enable must refuse FIFO");
    let stderr = String::from_utf8_lossy(&out.stderr).to_lowercase();
    assert!(stderr.contains("unreadable") || stderr.contains("regular file"), "stderr={stderr}");

    // 2. `team list --json` must return `configState: "unreadable"` promptly without hanging.
    let start2 = std::time::Instant::now();
    let lj = sb.cmd(&["team", "list", "--json"], &[]);
    assert!(start2.elapsed() < std::time::Duration::from_secs(3), "team list --json blocked on FIFO");
    assert!(lj.status.success());
    let j: Value = serde_json::from_slice(&lj.stdout).unwrap();
    assert_eq!(j["configState"], "unreadable", "FIFO must report unreadable: {j}");
    assert!(j["configReason"].as_str().is_some_and(|r| r.contains("regular file") || r.contains("fifo")));

    // FIFO itself remains untouched.
    assert!(fs::symlink_metadata(&cfg_path).unwrap().file_type().is_fifo());
}

#[test]
fn cw62_review_10_directory_config_returns_unreadable() {
    let sb = Sandbox::new();
    fs::create_dir(sb.config_path()).unwrap();

    let en = sb.cmd(&["team", "enable", "codex"], &[]);
    assert!(!en.status.success());
    let lj = sb.cmd(&["team", "list", "--json"], &[]);
    assert!(lj.status.success());
    let j: Value = serde_json::from_slice(&lj.stdout).unwrap();
    assert_eq!(j["configState"], "unreadable");
}

#[test]
fn cw62_review_11_nan_timestamp_string_refused_without_corrupting_config() {
    let sb = Sandbox::new();
    let raw = br#"{"version":1,"validators":["codex"],"primary":"codex","learned_adapters":{"x":{"argv_template":["codex"],"timestamp":"NaN"}}}"#;
    sb.write_config_bytes(raw);

    let lj = sb.cmd(&["team", "list", "--json"], &[]);
    assert!(lj.status.success());
    let j: Value = serde_json::from_slice(&lj.stdout).unwrap();
    assert_eq!(j["configState"], "invalid", "NaN timestamp must be invalid: {j}");

    let en = sb.cmd(&["team", "enable", "gemini"], &[]);
    assert!(!en.status.success(), "team enable must refuse NaN timestamp");
    assert_eq!(sb.read_config_bytes(), raw, "config bytes must remain untouched");
}

#[test]
fn cw62_review_13_lock_timeout_overflow_returns_controlled_error() {
    let sb = Sandbox::new();
    let out = sb.cmd(&["team", "enable", "codex"], &[("LOPE_CONFIG_LOCK_TIMEOUT", "1e30")]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "expected controlled exit 2 (not 101 panic), got {:?}; stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("LOPE_CONFIG_LOCK_TIMEOUT"), "stderr={stderr}");
    assert!(!stderr.contains("panicked"), "must not panic: {stderr}");
    assert!(!sb.config_path().exists(), "config.json must not be created on invalid timeout");
}

#[test]
fn cw62_review_14_audit_no_discovery_exits_zero_and_docs_match() {
    let sb = Sandbox::new();
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let readme = repo_root.join("README.md");
    let readme_str = readme.to_string_lossy().into_owned();

    let out = sb.cmd(&["audit", &readme_str, "--no-journal", "--no-discovery"], &[]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "audit --no-discovery is a no-op and must exit 0; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    for rel in ["docs/reference.md", "crates/lope-cli/assets/reference.md"] {
        let text = fs::read_to_string(repo_root.join(rel)).unwrap();
        let line = text.lines().find(|l| l.starts_with("| `--no-discovery` |")).expect("missing --no-discovery row");
        let cols: Vec<&str> = line.split('|').collect();
        let verbs_col = cols[2];
        assert!(!verbs_col.contains("`audit`"), "{rel}: audit must not be in --no-discovery exit-78 verbs: {line}");
        assert!(cols[3].contains("`audit`"), "{rel}: audit no-op behavior must be documented: {line}");
    }
}

#[test]
fn cw62_review_15_safe_council_writes_gates_unix_apis() {
    let src = include_str!("safe_council_writes.rs");
    for (idx, line) in src.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with("use std::os::unix::") {
            // Every unix import must be indented inside a #[cfg(unix)] block, never at file root.
            assert!(
                line.starts_with(' '),
                "line {}: ungated top-level std::os::unix import breaks Windows build: {line}",
                idx + 1
            );
        }
    }
}
