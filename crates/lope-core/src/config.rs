//! `config.json` with Python Lope's exact semantics (`config.py`, FR6).
//!
//! Validation follows Python's `isinstance` rules (a JSON bool counts as an
//! int; a float never does), values keep their original JSON form so a
//! load + save round trip is byte-identical to Python's `save()`, and only
//! Python's recognised keys are ever written (DEC-3).

use crate::pyjson::{self, Opts};
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const VERSION: i64 = 1;
pub const DEFAULT_LOCK_TIMEOUT_SECS: f64 = 10.0;
pub const DEFAULT_MODEL_CALL_TIMEOUT_SECONDS: i64 = 960;
pub const DEFAULT_MAX_EXTERNAL_CALLS: i64 = 96;
pub const DEFAULT_MAX_INPUT_BYTES: i64 = 16 * 1024 * 1024;
pub const DEFAULT_MAX_OUTPUT_BYTES: i64 = 32 * 1024 * 1024;
pub const DEFAULT_MAX_CHUNKS: i64 = 32;

/// Built-in and auto-known Lope CLI IDs eligible for the exact legacy SleepBanana starter.
pub const LEGACY_STARTER_KNOWN_IDS: [&str; 15] = [
    "aider",
    "claude",
    "codex",
    "gemini",
    "opencode",
    "vibe",
    "ollama",
    "goose",
    "interpreter",
    "llama-cpp",
    "gh-copilot",
    "amazon-q",
    "pi",
    "qwen",
    "agy",
];

/// Typed result of loading a config file from disk.
#[derive(Debug, Clone, PartialEq)]
pub enum ConfigLoadState {
    Missing,
    Valid(Box<LopeCfg>),
    Invalid(String),
    Unreadable(String),
}

impl ConfigLoadState {
    pub fn kind(&self) -> &'static str {
        match self {
            ConfigLoadState::Missing => "missing",
            ConfigLoadState::Valid(_) => "valid",
            ConfigLoadState::Invalid(_) => "invalid",
            ConfigLoadState::Unreadable(_) => "unreadable",
        }
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            ConfigLoadState::Invalid(r) | ConfigLoadState::Unreadable(r) => Some(r.as_str()),
            ConfigLoadState::Missing | ConfigLoadState::Valid(_) => None,
        }
    }

    pub fn into_valid(self) -> Option<LopeCfg> {
        match self {
            ConfigLoadState::Valid(cfg) => Some(*cfg),
            _ => None,
        }
    }
}

/// Failure acquiring the cross-process config lock.
#[derive(Debug)]
pub enum ConfigLockError {
    Timeout { path: PathBuf, timeout: Duration },
    Io { path: PathBuf, source: std::io::Error },
}

impl fmt::Display for ConfigLockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigLockError::Timeout { path, timeout } => {
                write!(f, "timed out after {:.3}s waiting for config lock {}", timeout.as_secs_f64(), path.display())
            }
            ConfigLockError::Io { path, source } => {
                write!(f, "failed to acquire config lock {}: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for ConfigLockError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ConfigLockError::Io { source, .. } => Some(source),
            ConfigLockError::Timeout { .. } => None,
        }
    }
}

/// Exclusive cross-process lock guard for `<config>.lock`, held from load through rename.
pub struct ConfigLock {
    file: std::fs::File,
}

impl ConfigLock {
    pub fn acquire(config_path: &Path, timeout: Duration) -> Result<Self, ConfigLockError> {
        let parent = config_path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let mut lock_name = config_path.as_os_str().to_owned();
        lock_name.push(".lock");
        let lock_path = PathBuf::from(lock_name);

        if let Err(source) = std::fs::create_dir_all(parent) {
            return Err(ConfigLockError::Io { path: lock_path, source });
        }

        #[cfg(unix)]
        use std::os::unix::fs::OpenOptionsExt;

        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).append(true).read(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let file = opts.open(&lock_path).map_err(|source| ConfigLockError::Io { path: lock_path.clone(), source })?;

        let deadline = Instant::now() + timeout;
        let mut backoff = Duration::from_millis(5);

        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let fd = file.as_raw_fd();
            loop {
                let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
                if rc == 0 {
                    return Ok(ConfigLock { file });
                }
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == std::io::ErrorKind::WouldBlock {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(ConfigLockError::Timeout { path: lock_path, timeout });
                    }
                    let remaining = deadline.saturating_duration_since(now);
                    std::thread::sleep(backoff.min(remaining));
                    backoff = (backoff * 2).min(Duration::from_millis(25));
                    continue;
                }
                return Err(ConfigLockError::Io { path: lock_path, source: err });
            }
        }

        #[cfg(not(unix))]
        {
            loop {
                match file.try_lock() {
                    Ok(()) => return Ok(ConfigLock { file }),
                    Err(std::fs::TryLockError::WouldBlock) => {
                        let now = Instant::now();
                        if now >= deadline {
                            return Err(ConfigLockError::Timeout { path: lock_path, timeout });
                        }
                        let remaining = deadline.saturating_duration_since(now);
                        std::thread::sleep(backoff.min(remaining));
                        backoff = (backoff * 2).min(Duration::from_millis(25));
                    }
                    Err(std::fs::TryLockError::Error(source)) => {
                        return Err(ConfigLockError::Io { path: lock_path, source });
                    }
                }
            }
        }
    }
}

impl Drop for ConfigLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            unsafe {
                libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
            }
        }
        #[cfg(not(unix))]
        {
            let _ = self.file.unlock();
        }
    }
}

/// Lock timeout configured via `LOPE_CONFIG_LOCK_TIMEOUT` (seconds), defaulting to 10s.
pub fn configured_lock_timeout() -> Duration {
    if let Ok(raw) = std::env::var("LOPE_CONFIG_LOCK_TIMEOUT") {
        if let Ok(secs) = raw.trim().parse::<f64>() {
            if secs.is_finite() && secs >= 0.0 {
                return Duration::from_secs_f64(secs);
            }
        }
    }
    Duration::from_secs_f64(DEFAULT_LOCK_TIMEOUT_SECS)
}

/// Python `isinstance(v, int)` for a JSON value (bools are ints).
pub fn py_int(v: &Value) -> Option<i64> {
    match v {
        Value::Bool(b) => Some(*b as i64),
        Value::Number(n) if n.is_i64() => n.as_i64(),
        Value::Number(n) if n.is_u64() => n.as_u64().map(|u| u as i64),
        _ => None,
    }
}

/// Python `float(v)` for the JSON values Lope stores (numbers, bools,
/// numeric strings). `None` where Python would raise.
pub fn py_float(v: &Value) -> Option<f64> {
    match v {
        Value::Bool(b) => Some(*b as i64 as f64),
        Value::Number(n) => n.as_f64(),
        Value::String(s) => {
            let t = s.trim();
            match t.to_ascii_lowercase().as_str() {
                "inf" | "+inf" | "infinity" | "+infinity" => Some(f64::INFINITY),
                "-inf" | "-infinity" => Some(f64::NEG_INFINITY),
                "nan" | "+nan" | "-nan" => Some(f64::NAN),
                _ => t
                    .replace('_', "")
                    .parse::<f64>()
                    .ok()
                    .filter(|_| !t.starts_with('_') && !t.ends_with('_') && !t.contains("__")),
            }
        }
        _ => None,
    }
}

fn int_value(i: i64) -> Value {
    Value::from(i)
}

/// A self-healed validator invocation (`LearnedAdapter`).
#[derive(Debug, Clone, PartialEq)]
pub struct LearnedAdapter {
    pub argv_template: Vec<String>,
    /// Kept as raw JSON: Python does not validate these fields' types.
    pub stdin_mode: Value,
    pub stdout_parser: Value,
    pub timestamp: f64,
    pub source_cli: Value,
    pub confidence: f64,
}

impl LearnedAdapter {
    pub fn source_cli_str(&self) -> String {
        match &self.source_cli {
            Value::String(s) => s.clone(),
            other => py_str(other),
        }
    }

    fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("argv_template".into(), Value::from(self.argv_template.clone()));
        m.insert("stdin_mode".into(), self.stdin_mode.clone());
        m.insert("stdout_parser".into(), self.stdout_parser.clone());
        m.insert("timestamp".into(), float_value(self.timestamp));
        m.insert("source_cli".into(), self.source_cli.clone());
        m.insert("confidence".into(), float_value(self.confidence));
        Value::Object(m)
    }
}

fn float_value(f: f64) -> Value {
    serde_json::Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null)
}

/// Python `str(v)` for simple JSON values (used where Python formats raw
/// config values).
pub fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::String(s) => s.clone(),
        Value::Number(n) => match n.as_i64() {
            Some(i) => i.to_string(),
            None => pyjson::float_repr(n.as_f64().unwrap_or(f64::NAN)),
        },
        other => pyjson::dumps(other, &Opts::default()),
    }
}

/// `LopeCfg`. Integer-ish fields keep their JSON value so that `true` stays
/// `true` on save, exactly as in Python.
#[derive(Debug, Clone, PartialEq)]
pub struct LopeCfg {
    pub validators: Vec<Value>,
    pub primary: String,
    pub timeout: Value,
    pub parallel: bool,
    pub providers: Vec<Value>,
    /// Persisted tombstones for manually disabled built-in / auto validator IDs.
    pub disabled: Vec<String>,
    /// Insertion-ordered (Python dict).
    pub learned_adapters: Vec<(String, LearnedAdapter)>,
    pub run_timeout: Option<Value>,
    pub allow_unbounded_run: bool,
    pub max_calls: Value,
    pub max_input_bytes: Value,
    pub max_output_bytes: Value,
    pub request_policy: String,
    pub max_chunks: Value,
}

impl LopeCfg {
    pub fn defaults() -> Self {
        LopeCfg {
            validators: vec![],
            primary: String::new(),
            timeout: int_value(DEFAULT_MODEL_CALL_TIMEOUT_SECONDS),
            parallel: true,
            providers: vec![],
            disabled: vec![],
            learned_adapters: vec![],
            run_timeout: None,
            allow_unbounded_run: false,
            max_calls: int_value(DEFAULT_MAX_EXTERNAL_CALLS),
            max_input_bytes: int_value(DEFAULT_MAX_INPUT_BYTES),
            max_output_bytes: int_value(DEFAULT_MAX_OUTPUT_BYTES),
            request_policy: "auto".into(),
            max_chunks: int_value(DEFAULT_MAX_CHUNKS),
        }
    }

    /// Validator names as strings (Python keeps whatever the list holds).
    pub fn validator_names(&self) -> Vec<String> {
        self.validators.iter().map(py_str).collect()
    }

    pub fn timeout_secs(&self) -> i64 {
        py_int(&self.timeout).unwrap_or(DEFAULT_MODEL_CALL_TIMEOUT_SECONDS)
    }

    pub fn run_timeout_secs(&self) -> Option<i64> {
        self.run_timeout.as_ref().and_then(py_int)
    }

    pub fn int_field(v: &Value) -> i64 {
        py_int(v).unwrap_or(0)
    }

    pub fn learned(&self, name: &str) -> Option<&LearnedAdapter> {
        self.learned_adapters.iter().find(|(n, _)| n == name).map(|(_, a)| a)
    }
}

/// `os.environ.get("LOPE_HOME", os.path.expanduser("~/.lope"))` (no `or`:
/// an empty LOPE_HOME stays empty) joined with `config.json`.
pub fn default_path() -> PathBuf {
    crate::paths::lope_home_get_default().join("config.json")
}

pub fn project_path(cwd: &Path) -> PathBuf {
    cwd.join(".lope").join("config.json")
}

/// `_safe_read`: missing → None; unreadable/invalid JSON → one retry after
/// 50 ms, then None.
pub fn safe_read(path: &Path) -> Option<Value> {
    for attempt in 0..2 {
        if !path.exists() {
            return None;
        }
        match std::fs::read(path) {
            Ok(bytes) => match std::str::from_utf8(&bytes).ok().and_then(|t| pyjson::loads(t).ok()) {
                Some(v) => return Some(v),
                None if attempt == 0 => std::thread::sleep(std::time::Duration::from_millis(50)),
                None => return None,
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && attempt == 0 => {
                std::thread::sleep(std::time::Duration::from_millis(50))
            }
            Err(_) => return None,
        }
    }
    None
}

/// Strict validation of a v1 config JSON object. Never silently normalizes
/// nested invalid fields.
pub fn hydrate_result(data: &Value) -> Result<LopeCfg, String> {
    let Some(obj) = data.as_object() else {
        return Err("config root must be a JSON object".into());
    };
    // data.get("version", 0) != VERSION → invalid (1 == True in Python, 1.0 too)
    let version_ok = match obj.get("version") {
        None => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => n.as_f64() == Some(1.0),
        _ => false,
    };
    if !version_ok {
        return Err(match obj.get("version") {
            None => "missing required 'version' field (expected 1)".into(),
            Some(v) => format!("unsupported config version {} (expected 1)", py_str(v)),
        });
    }
    let validators = match obj.get("validators") {
        Some(Value::Array(arr)) => {
            if !arr.iter().all(Value::is_string) {
                return Err("'validators' entries must be strings".into());
            }
            arr.clone()
        }
        None => return Err("missing required 'validators' array".into()),
        Some(_) => return Err("'validators' must be a JSON array".into()),
    };
    let primary = match obj.get("primary") {
        Some(Value::String(s)) => s.clone(),
        None => return Err("missing required 'primary' string".into()),
        Some(_) => return Err("'primary' must be a string".into()),
    };
    let timeout = obj.get("timeout").cloned().unwrap_or(int_value(DEFAULT_MODEL_CALL_TIMEOUT_SECONDS));
    if py_int(&timeout).is_none() {
        return Err("'timeout' must be an integer".into());
    }
    let parallel = match obj.get("parallel") {
        None => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err("'parallel' must be a boolean".into()),
    };
    let providers = match obj.get("providers") {
        None => vec![],
        Some(Value::Array(a)) => {
            for (idx, item) in a.iter().enumerate() {
                let Some(entry) = item.as_object() else {
                    return Err(format!("'providers[{idx}]' must be a JSON object"));
                };
                if let Some(n) = entry.get("name") {
                    if !n.is_string() {
                        return Err(format!("'providers[{idx}].name' must be a string"));
                    }
                }
                if let Some(t) = entry.get("type") {
                    if !t.is_string() {
                        return Err(format!("'providers[{idx}].type' must be a string"));
                    }
                }
            }
            a.clone()
        }
        Some(_) => return Err("'providers' must be a JSON array".into()),
    };
    let disabled = match obj.get("disabled") {
        None => vec![],
        Some(Value::Array(a)) => {
            let mut out = Vec::with_capacity(a.len());
            for (idx, item) in a.iter().enumerate() {
                let Some(s) = item.as_str() else {
                    return Err(format!("'disabled[{idx}]' must be a string"));
                };
                out.push(s.to_string());
            }
            out
        }
        Some(_) => return Err("'disabled' must be a JSON array of strings".into()),
    };
    let run_timeout = match obj.get("run_timeout") {
        None | Some(Value::Null) => None,
        Some(v) => match py_int(v) {
            Some(i) if i > 0 => Some(v.clone()),
            _ => return Err("'run_timeout' must be a positive integer or null".into()),
        },
    };
    let allow_unbounded_run = match obj.get("allow_unbounded_run") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err("'allow_unbounded_run' must be a boolean".into()),
    };
    let get_pos = |k: &str, d: i64| -> Result<Value, String> {
        let v = obj.get(k).cloned().unwrap_or(int_value(d));
        match py_int(&v) {
            Some(i) if i > 0 => Ok(v),
            _ => Err(format!("'{k}' must be a positive integer")),
        }
    };
    let max_calls = get_pos("max_calls", DEFAULT_MAX_EXTERNAL_CALLS)?;
    let max_input_bytes = get_pos("max_input_bytes", DEFAULT_MAX_INPUT_BYTES)?;
    let max_output_bytes = get_pos("max_output_bytes", DEFAULT_MAX_OUTPUT_BYTES)?;
    let max_chunks = get_pos("max_chunks", DEFAULT_MAX_CHUNKS)?;
    let request_policy = match obj.get("request_policy") {
        None => "auto".to_string(),
        Some(Value::String(s)) if matches!(s.as_str(), "auto" | "direct" | "chunk") => s.clone(),
        Some(_) => return Err("'request_policy' must be one of 'auto', 'direct', 'chunk'".into()),
    };
    let mut learned = Vec::new();
    if let Some(raw_val) = obj.get("learned_adapters") {
        let Some(raw) = raw_val.as_object() else {
            return Err("'learned_adapters' must be a JSON object".into());
        };
        for (name, entry) in raw {
            let Some(e) = entry.as_object() else {
                return Err(format!("'learned_adapters.{name}' must be a JSON object"));
            };
            let argv = e.get("argv_template").cloned().unwrap_or(Value::Array(vec![]));
            let Some(items) = argv.as_array() else {
                return Err(format!("'learned_adapters.{name}.argv_template' must be a JSON array of strings"));
            };
            if !items.iter().all(Value::is_string) {
                return Err(format!("'learned_adapters.{name}.argv_template' entries must be strings"));
            }
            let argv_template: Vec<String> = items.iter().map(|x| x.as_str().unwrap().to_string()).collect();
            let timestamp = py_float(e.get("timestamp").unwrap_or(&Value::from(0.0)))
                .ok_or_else(|| format!("'learned_adapters.{name}.timestamp' must be numeric"))?;
            let confidence = py_float(e.get("confidence").unwrap_or(&Value::from(0.0)))
                .ok_or_else(|| format!("'learned_adapters.{name}.confidence' must be numeric"))?;
            learned.retain(|(n, _): &(String, LearnedAdapter)| n != name);
            learned.push((
                name.clone(),
                LearnedAdapter {
                    argv_template,
                    stdin_mode: e.get("stdin_mode").cloned().unwrap_or(Value::from("none")),
                    stdout_parser: e.get("stdout_parser").cloned().unwrap_or(Value::from("plaintext")),
                    timestamp,
                    source_cli: e.get("source_cli").cloned().unwrap_or(Value::from("")),
                    confidence,
                },
            ));
        }
    }
    Ok(LopeCfg {
        validators,
        primary,
        timeout,
        parallel,
        providers,
        disabled,
        learned_adapters: learned,
        run_timeout,
        allow_unbounded_run,
        max_calls,
        max_input_bytes,
        max_output_bytes,
        request_policy,
        max_chunks,
    })
}

/// `_parse_dict` + `_hydrate_cfg`.
pub fn hydrate(data: &Value) -> Option<LopeCfg> {
    hydrate_result(data).ok()
}

/// Parse the exact versionless legacy SleepBanana Desktop starter shape into a v1 `LopeCfg`.
///
/// Only the exact 4-key starter object (`primary`, `validators`, `parallel`, `timeout`,
/// no `version`, no extra keys, up to 3 distinct known Lope CLI IDs, `primary` equal to
/// `validators[0]` when populated or `"claude"` when empty, boolean `parallel`, positive
/// integer `timeout`) is accepted. All other versionless JSON is rejected.
pub fn parse_legacy_starter(data: &Value) -> Result<LopeCfg, String> {
    let Some(obj) = data.as_object() else {
        return Err("root must be a JSON object".into());
    };
    if obj.contains_key("version") {
        return Err("config has a 'version' key (not a versionless legacy starter)".into());
    }
    const EXPECTED_KEYS: [&str; 4] = ["primary", "validators", "parallel", "timeout"];
    if obj.len() != EXPECTED_KEYS.len() || !EXPECTED_KEYS.iter().all(|k| obj.contains_key(*k)) {
        return Err("expected exact keys: primary, validators, parallel, timeout".into());
    }
    let Some(raw_validators) = obj.get("validators").and_then(Value::as_array) else {
        return Err("'validators' must be a JSON array".into());
    };
    if raw_validators.len() > 3 {
        return Err("legacy starter 'validators' cannot have more than 3 entries".into());
    }
    let mut seen = HashSet::new();
    let mut validators = Vec::with_capacity(raw_validators.len());
    for item in raw_validators {
        let Some(id) = item.as_str() else {
            return Err("'validators' entries must be strings".into());
        };
        if !LEGACY_STARTER_KNOWN_IDS.contains(&id) {
            return Err(format!("unrecognized legacy starter validator ID '{id}'"));
        }
        if !seen.insert(id) {
            return Err(format!("duplicate validator ID '{id}' in legacy starter"));
        }
        validators.push(Value::String(id.to_string()));
    }
    let Some(primary) = obj.get("primary").and_then(Value::as_str) else {
        return Err("'primary' must be a string".into());
    };
    if validators.is_empty() {
        if primary != "claude" {
            return Err("empty legacy starter must have primary 'claude'".into());
        }
    } else if validators[0].as_str() != Some(primary) {
        return Err("populated legacy starter 'primary' must match validators[0]".into());
    }
    let Some(parallel) = obj.get("parallel").and_then(Value::as_bool) else {
        return Err("'parallel' must be a boolean".into());
    };
    let timeout_val = obj.get("timeout").unwrap();
    let timeout_i64 = match timeout_val {
        Value::Number(n) => n.as_i64().or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok())),
        _ => None,
    };
    let Some(timeout_secs) = timeout_i64.filter(|&i| i > 0) else {
        return Err("'timeout' must be a positive integer".into());
    };

    let mut cfg = LopeCfg::defaults();
    cfg.validators = validators;
    cfg.primary = primary.to_string();
    cfg.parallel = parallel;
    cfg.timeout = int_value(timeout_secs);
    Ok(cfg)
}

/// Check whether `path` currently contains the exact legacy SleepBanana starter.
pub fn is_legacy_starter_file(path: &Path) -> bool {
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return false;
    };
    let Ok(val) = pyjson::loads(text) else {
        return false;
    };
    parse_legacy_starter(&val).is_ok()
}

/// Read raw JSON from `path` with explicit missing/unreadable/invalid error reporting.
pub fn read_raw_json(path: &Path, retries: usize) -> Result<Option<Value>, ConfigLoadState> {
    for attempt in 0..=retries {
        let meta = match std::fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(ConfigLoadState::Unreadable(e.to_string())),
        };
        let is_symlink = meta.file_type().is_symlink();
        match std::fs::read(path) {
            Ok(bytes) => {
                let text = match std::str::from_utf8(&bytes) {
                    Ok(t) => t,
                    Err(e) => {
                        if attempt < retries {
                            std::thread::sleep(Duration::from_millis(50));
                            continue;
                        }
                        return Err(ConfigLoadState::Invalid(format!("config is not valid UTF-8: {e}")));
                    }
                };
                match pyjson::loads(text) {
                    Ok(val) => return Ok(Some(val)),
                    Err(e) => {
                        if attempt < retries {
                            std::thread::sleep(Duration::from_millis(50));
                            continue;
                        }
                        return Err(ConfigLoadState::Invalid(format!("invalid JSON: {e}")));
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if is_symlink {
                    return Err(ConfigLoadState::Unreadable(format!("dangling symlink: {e}")));
                }
                if attempt < retries {
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
                return Ok(None);
            }
            Err(e) => return Err(ConfigLoadState::Unreadable(e.to_string())),
        }
    }
    Ok(None)
}

/// Load `path` with typed state (`Missing | Valid | Invalid(reason) | Unreadable(reason)`).
pub fn load_state_with_retries(path: &Path, retries: usize) -> ConfigLoadState {
    match read_raw_json(path, retries) {
        Ok(None) => ConfigLoadState::Missing,
        Ok(Some(val)) => match hydrate_result(&val) {
            Ok(cfg) => ConfigLoadState::Valid(Box::new(cfg)),
            Err(reason) => ConfigLoadState::Invalid(reason),
        },
        Err(state) => state,
    }
}

/// Unlocked typed load (tolerates one rename race via 50 ms retry).
pub fn load_state(path: &Path) -> ConfigLoadState {
    load_state_with_retries(path, 1)
}

/// Typed load when the caller already holds `ConfigLock` (no retry sleep).
pub fn load_state_locked(path: &Path) -> ConfigLoadState {
    load_state_with_retries(path, 0)
}

/// `load(path)`.
pub fn load(path: &Path) -> Option<LopeCfg> {
    load_state(path).into_valid()
}

/// CLI overrides for `load_layered` (layer 5); `None` = not given.
#[derive(Debug, Default, Clone)]
pub struct CliOverrides {
    pub validators: Option<Vec<String>>,
    pub primary: Option<String>,
    pub timeout: Option<i64>,
    pub parallel: Option<bool>,
    pub run_timeout: Option<i64>,
    pub allow_unbounded_run: Option<bool>,
    pub max_calls: Option<i64>,
    pub max_input_bytes: Option<i64>,
    pub max_output_bytes: Option<i64>,
    pub request_policy: Option<String>,
    pub max_chunks: Option<i64>,
}

fn truthy(s: &str) -> bool {
    matches!(s.to_lowercase().as_str(), "1" | "true" | "yes" | "on")
}

/// Python `int(s)` for env values (whitespace, sign, underscores).
pub fn py_int_str(s: &str) -> Option<i64> {
    let t = s.trim();
    let (neg, body) = match t.as_bytes().first()? {
        b'+' => (false, &t[1..]),
        b'-' => (true, &t[1..]),
        _ => (false, t),
    };
    if body.is_empty() || body.starts_with('_') || body.ends_with('_') || body.contains("__") {
        return None;
    }
    if !body.chars().all(|c| c.is_ascii_digit() || c == '_') {
        return None;
    }
    let v: i64 = body.replace('_', "").parse().ok()?;
    Some(if neg { -v } else { v })
}

/// `load_layered(cwd, env, cli_overrides)`: built-in < user global <
/// project < env < CLI, field by field.
pub fn load_layered(cwd: &Path, env: &dyn Fn(&str) -> Option<String>, cli: &CliOverrides) -> LopeCfg {
    let mut m = LopeCfg::defaults();
    if let Some(g) = load(&default_path()) {
        m = g;
    }
    if let Some(Value::Object(p)) = safe_read(&project_path(cwd)) {
        if !p.is_empty() {
            let version_ok = match p.get("version") {
                None => true,
                Some(Value::Bool(true)) => true,
                Some(Value::Number(n)) => n.as_f64() == Some(1.0),
                _ => false,
            };
            if version_ok {
                if let Some(Value::Array(v)) = p.get("validators") {
                    m.validators = v.iter().filter(|x| x.is_string()).cloned().collect();
                }
                if let Some(Value::String(s)) = p.get("primary") {
                    m.primary = s.clone();
                }
                if let Some(v) = p.get("timeout") {
                    if py_int(v).is_some() {
                        m.timeout = v.clone();
                    }
                }
                if let Some(Value::Bool(b)) = p.get("parallel") {
                    m.parallel = *b;
                }
                if let Some(Value::Array(a)) = p.get("providers") {
                    if !a.is_empty() {
                        m.providers = a.clone();
                    }
                }
                if let Some(v) = p.get("run_timeout") {
                    if py_int(v).is_some_and(|i| i > 0) {
                        m.run_timeout = Some(v.clone());
                    }
                }
                if let Some(Value::Bool(b)) = p.get("allow_unbounded_run") {
                    m.allow_unbounded_run = *b;
                }
                for (key, slot) in [
                    ("max_calls", &mut m.max_calls),
                    ("max_input_bytes", &mut m.max_input_bytes),
                    ("max_output_bytes", &mut m.max_output_bytes),
                    ("max_chunks", &mut m.max_chunks),
                ] {
                    if let Some(v) = p.get(key) {
                        if py_int(v).is_some_and(|i| i > 0) {
                            *slot = v.clone();
                        }
                    }
                }
                if let Some(Value::String(s)) = p.get("request_policy") {
                    if matches!(s.as_str(), "auto" | "direct" | "chunk") {
                        m.request_policy = s.clone();
                    }
                }
            }
        }
    }
    if let Some(v) = env("LOPE_VALIDATORS").filter(|v| !v.is_empty()) {
        m.validators = v.split(',').map(str::trim).filter(|s| !s.is_empty()).map(Value::from).collect();
    }
    if let Some(v) = env("LOPE_PRIMARY").filter(|v| !v.is_empty()) {
        m.primary = v;
    }
    if let Some(v) = env("LOPE_TIMEOUT").filter(|v| !v.is_empty()) {
        if let Some(i) = py_int_str(&v) {
            m.timeout = int_value(i);
        }
    }
    if let Some(v) = env("LOPE_PARALLEL") {
        m.parallel = truthy(&v);
    }
    if truthy(&env("LOPE_SEQUENTIAL").unwrap_or_default()) {
        m.parallel = false;
    }
    for (name, key) in [
        ("LOPE_RUN_TIMEOUT", "run_timeout"),
        ("LOPE_MAX_CALLS", "max_calls"),
        ("LOPE_MAX_INPUT_BYTES", "max_input_bytes"),
        ("LOPE_MAX_OUTPUT_BYTES", "max_output_bytes"),
        ("LOPE_MAX_CHUNKS", "max_chunks"),
    ] {
        if let Some(raw) = env(name).filter(|v| !v.is_empty()) {
            if let Some(i) = py_int_str(&raw).filter(|i| *i > 0) {
                match key {
                    "run_timeout" => m.run_timeout = Some(int_value(i)),
                    "max_calls" => m.max_calls = int_value(i),
                    "max_input_bytes" => m.max_input_bytes = int_value(i),
                    "max_output_bytes" => m.max_output_bytes = int_value(i),
                    _ => m.max_chunks = int_value(i),
                }
            }
        }
    }
    if truthy(&env("LOPE_ALLOW_UNBOUNDED_RUN").unwrap_or_default()) {
        m.allow_unbounded_run = true;
        m.run_timeout = None;
    }
    if let Some(p) = env("LOPE_REQUEST_POLICY") {
        if matches!(p.as_str(), "auto" | "direct" | "chunk") {
            m.request_policy = p;
        }
    }
    if let Some(v) = &cli.validators {
        m.validators = v.iter().cloned().map(Value::from).collect();
    }
    if let Some(v) = &cli.primary {
        m.primary = v.clone();
    }
    if let Some(v) = cli.timeout {
        m.timeout = int_value(v);
    }
    if let Some(v) = cli.parallel {
        m.parallel = v;
    }
    if let Some(v) = cli.run_timeout {
        m.run_timeout = Some(int_value(v));
    }
    if let Some(v) = cli.allow_unbounded_run {
        m.allow_unbounded_run = v;
    }
    if let Some(v) = cli.max_calls {
        m.max_calls = int_value(v);
    }
    if let Some(v) = cli.max_input_bytes {
        m.max_input_bytes = int_value(v);
    }
    if let Some(v) = cli.max_output_bytes {
        m.max_output_bytes = int_value(v);
    }
    if let Some(v) = &cli.request_policy {
        m.request_policy = v.clone();
    }
    if let Some(v) = cli.max_chunks {
        m.max_chunks = int_value(v);
    }
    if cli.allow_unbounded_run == Some(true) {
        m.run_timeout = None;
    } else if cli.run_timeout.is_some() {
        m.allow_unbounded_run = false;
    }
    m
}

/// The exact JSON object Python's `save()` writes.
pub fn to_saved_json(cfg: &LopeCfg) -> Value {
    let mut d = Map::new();
    d.insert("version".into(), int_value(VERSION));
    d.insert("validators".into(), Value::Array(cfg.validators.clone()));
    d.insert("primary".into(), Value::from(cfg.primary.clone()));
    d.insert("timeout".into(), cfg.timeout.clone());
    d.insert("parallel".into(), Value::Bool(cfg.parallel));
    d.insert("providers".into(), Value::Array(cfg.providers.clone()));
    if !cfg.disabled.is_empty() {
        d.insert("disabled".into(), Value::Array(cfg.disabled.iter().cloned().map(Value::String).collect()));
    }
    if !cfg.learned_adapters.is_empty() {
        let mut la = Map::new();
        for (name, a) in &cfg.learned_adapters {
            la.insert(name.clone(), a.to_json());
        }
        d.insert("learned_adapters".into(), Value::Object(la));
    }
    if let Some(rt) = &cfg.run_timeout {
        d.insert("run_timeout".into(), rt.clone());
    }
    if cfg.allow_unbounded_run {
        d.insert("allow_unbounded_run".into(), Value::Bool(true));
    }
    for (key, v, default) in [
        ("max_calls", &cfg.max_calls, DEFAULT_MAX_EXTERNAL_CALLS),
        ("max_input_bytes", &cfg.max_input_bytes, DEFAULT_MAX_INPUT_BYTES),
        ("max_output_bytes", &cfg.max_output_bytes, DEFAULT_MAX_OUTPUT_BYTES),
    ] {
        if py_int(v) != Some(default) {
            d.insert(key.into(), v.clone());
        }
    }
    if cfg.request_policy != "auto" {
        d.insert("request_policy".into(), Value::from(cfg.request_policy.clone()));
    }
    if py_int(&cfg.max_chunks) != Some(DEFAULT_MAX_CHUNKS) {
        d.insert("max_chunks".into(), cfg.max_chunks.clone());
    }
    Value::Object(d)
}

/// Write `cfg` atomically to `path` while the caller ALREADY holds `ConfigLock`.
pub fn save_unlocked(cfg: &LopeCfg, path: &Path) -> std::io::Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let text = pyjson::dumps(&to_saved_json(cfg), &Opts::default());
    let mut tmp = tempfile_in(parent)?;
    tmp.1.write_all(text.as_bytes())?;
    tmp.1.flush()?;
    tmp.1.sync_all()?;
    drop(tmp.1);
    #[cfg(windows)]
    let rename_res = std::fs::rename(&tmp.0, path).or_else(|_| {
        let _ = std::fs::remove_file(path);
        std::fs::rename(&tmp.0, path)
    });
    #[cfg(not(windows))]
    let rename_res = std::fs::rename(&tmp.0, path);
    if let Err(e) = rename_res {
        let _ = std::fs::remove_file(&tmp.0);
        return Err(e);
    }
    Ok(())
}

/// `save(cfg, path)`: acquire exclusive cross-process lock with timeout, write
/// `json.dump(data)` to a 0600 `tmpXXXXXXXX.tmp` in the same directory,
/// fsync, rename over the target, then release lock.
pub fn save(cfg: &LopeCfg, path: &Path) -> std::io::Result<()> {
    let _lock = ConfigLock::acquire(path, configured_lock_timeout()).map_err(|e| match e {
        ConfigLockError::Timeout { .. } => std::io::Error::new(std::io::ErrorKind::TimedOut, e.to_string()),
        ConfigLockError::Io { source, .. } => source,
    })?;
    save_unlocked(cfg, path)
}

/// `tempfile.mkstemp(dir=..., suffix=".tmp")`: `tmp` + 8 random chars, 0600 on Unix.
pub fn tempfile_in(dir: &Path) -> std::io::Result<(PathBuf, std::fs::File)> {
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789_";
    for _ in 0..100 {
        let bytes = uuid::Uuid::new_v4().into_bytes();
        let name: String = bytes[..8].iter().map(|b| ALPHABET[*b as usize % ALPHABET.len()] as char).collect();
        let p = dir.join(format!("tmp{name}.tmp"));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        match opts.open(&p) {
            Ok(f) => return Ok((p, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("could not create temporary file"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bools_are_ints_floats_are_not() {
        let v = pyjson::loads(r#"{"version": 1, "validators": [], "primary": "", "timeout": true}"#).unwrap();
        assert_eq!(hydrate(&v).unwrap().timeout, Value::Bool(true));
        let v = pyjson::loads(r#"{"version": 1, "validators": [], "primary": "", "timeout": 9.0}"#).unwrap();
        assert!(hydrate(&v).is_none());
        let v = pyjson::loads(r#"{"version": 2, "validators": [], "primary": ""}"#).unwrap();
        assert!(hydrate(&v).is_none());
        let v = pyjson::loads(r#"{"version": 1.0, "validators": [], "primary": ""}"#).unwrap();
        assert!(hydrate(&v).is_some());
    }

    #[test]
    fn saved_shape_omits_defaults() {
        let mut c = LopeCfg::defaults();
        c.validators = vec![Value::from("a")];
        c.primary = "a".into();
        assert_eq!(
            pyjson::dumps(&to_saved_json(&c), &Opts::default()),
            r#"{"version": 1, "validators": ["a"], "primary": "a", "timeout": 960, "parallel": true, "providers": []}"#
        );
    }

    #[test]
    fn typed_load_state_and_nested_invalids() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.json");
        assert_eq!(load_state(&p), ConfigLoadState::Missing);

        // Nested invalid providers (object instead of array) must not be silently normalized.
        std::fs::write(&p, r#"{"version":1,"validators":["codex"],"primary":"codex","providers":{"x":1}}"#).unwrap();
        assert!(matches!(load_state(&p), ConfigLoadState::Invalid(r) if r.contains("providers")));

        // Nested invalid disabled (object instead of array of strings).
        std::fs::write(&p, r#"{"version":1,"validators":["codex"],"primary":"codex","disabled":{"codex":true}}"#)
            .unwrap();
        assert!(matches!(load_state(&p), ConfigLoadState::Invalid(r) if r.contains("disabled")));

        // Nested invalid learned_adapters (list instead of object).
        std::fs::write(&p, r#"{"version":1,"validators":["codex"],"primary":"codex","learned_adapters":[]}"#).unwrap();
        assert!(matches!(load_state(&p), ConfigLoadState::Invalid(r) if r.contains("learned_adapters")));

        // Valid v1 with disabled tombstone roundtrips cleanly.
        std::fs::write(
            &p,
            r#"{"version":1,"validators":["codex"],"primary":"codex","timeout":900,"parallel":true,"providers":[],"disabled":["gemini"]}"#,
        )
        .unwrap();
        match load_state(&p) {
            ConfigLoadState::Valid(cfg) => {
                assert_eq!(cfg.disabled, vec!["gemini".to_string()]);
                assert_eq!(cfg.timeout_secs(), 900);
            }
            other => panic!("expected Valid, got {other:?}"),
        }
    }

    #[test]
    fn legacy_starter_strict_matching() {
        let empty = pyjson::loads(
            "{\n  \"primary\": \"claude\",\n  \"validators\": [],\n  \"parallel\": true,\n  \"timeout\": 900\n}\n",
        )
        .unwrap();
        let cfg = parse_legacy_starter(&empty).unwrap();
        assert!(cfg.validators.is_empty());
        assert_eq!(cfg.primary, "claude");
        assert!(cfg.parallel);
        assert_eq!(cfg.timeout_secs(), 900);

        let pop = pyjson::loads(
            "{\n  \"primary\": \"codex\",\n  \"validators\": [\n    \"codex\",\n    \"gemini\"\n  ],\n  \"parallel\": true,\n  \"timeout\": 900\n}\n",
        )
        .unwrap();
        let cfg = parse_legacy_starter(&pop).unwrap();
        assert_eq!(cfg.validator_names(), vec!["codex", "gemini"]);
        assert_eq!(cfg.primary, "codex");
        assert_eq!(cfg.timeout_secs(), 900);

        // Other versionless shapes stay rejected.
        for bad in [
            r#"{"primary":"codex","validators":["codex"]}"#,
            r#"{"primary":"codex","validators":["codex"],"parallel":true,"timeout":900,"extra":1}"#,
            r#"{"primary":"claude","validators":["codex"],"parallel":true,"timeout":900}"#,
            r#"{"primary":"codex","validators":["codex"],"parallel":true,"timeout":true}"#,
            r#"{"primary":"nope","validators":["nope"],"parallel":true,"timeout":900}"#,
        ] {
            let v = pyjson::loads(bad).unwrap();
            assert!(parse_legacy_starter(&v).is_err(), "should reject {bad}");
        }
    }
}
