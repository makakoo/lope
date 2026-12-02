"""Persistent config for Lope — read/write ~/.lope/config.json.

v0.4.0 adds:
  - Layered precedence (CLI flags > env vars > per-project > user global > built-in)
  - Advisory file locking on writes (serializes concurrent savers)
  - Atomic read that tolerates rename races
  - learned_adapters schema extension for self-heal persistence
"""

from __future__ import annotations

from contextlib import contextmanager
import errno
import fcntl
import json
import math
import os
import tempfile
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Dict, Iterator, List, Optional, Tuple

from .runtime import (
    DEFAULT_MAX_CHUNKS,
    DEFAULT_MAX_EXTERNAL_CALLS,
    DEFAULT_MAX_INPUT_BYTES,
    DEFAULT_MAX_OUTPUT_BYTES,
    DEFAULT_MODEL_CALL_TIMEOUT_SECONDS,
)

VERSION = 1
DEFAULT_LOCK_TIMEOUT_SECONDS = 10.0

LEGACY_STARTER_KNOWN_IDS = frozenset({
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
})


class ConfigLockError(OSError):
    """Raised when the cross-process config lock cannot be acquired."""


class ConfigLockTimeoutError(ConfigLockError):
    """Raised when waiting for the cross-process config lock times out."""


@dataclass(frozen=True)
class ConfigLoadResult:
    """Typed config load state: missing | valid | invalid | unreadable."""
    state: str
    cfg: Optional[LopeCfg] = None
    reason: Optional[str] = None


@dataclass
class LearnedAdapter:
    """A self-healed validator invocation, persisted across sessions.

    Populated by SelfHealer when a CLI vendor changes its flags and lope
    auto-discovers the new invocation via --help + reviewer consensus.
    """
    argv_template: List[str]            # e.g. ["claude", "--print", "{prompt}"]
    stdin_mode: str = "none"            # "none" or "pipe"
    stdout_parser: str = "plaintext"    # "plaintext" or "json:path.to.field"
    timestamp: float = 0.0              # unix seconds when learned
    source_cli: str = ""                # which reviewer proposed it
    confidence: float = 0.0             # 0.0-1.0, reviewer-reported


@dataclass
class LopeCfg:
    validators: List[str]
    primary: str
    timeout: int
    parallel: bool
    providers: List[Dict[str, Any]] = field(default_factory=list)
    disabled: List[str] = field(default_factory=list)
    learned_adapters: Dict[str, LearnedAdapter] = field(default_factory=dict)
    run_timeout: Optional[int] = None
    allow_unbounded_run: bool = False
    max_calls: int = DEFAULT_MAX_EXTERNAL_CALLS
    max_input_bytes: int = DEFAULT_MAX_INPUT_BYTES
    max_output_bytes: int = DEFAULT_MAX_OUTPUT_BYTES
    request_policy: str = "auto"
    max_chunks: int = DEFAULT_MAX_CHUNKS


def default_path() -> str:
    """Return path to ~/.lope/config.json, expanding LOPE_HOME env var."""
    home = os.environ.get("LOPE_HOME", os.path.expanduser("~/.lope"))
    return os.path.join(home, "config.json")


def project_path(cwd: Optional[str] = None) -> str:
    """Return path to ./.lope/config.json in the given cwd (default: os.getcwd())."""
    base = cwd if cwd is not None else os.getcwd()
    return os.path.join(base, ".lope", "config.json")


def _parse_dict(data: Any) -> Optional[Dict[str, Any]]:
    """Validate raw JSON is a config-shaped dict. Returns None if unusable."""
    if not isinstance(data, dict):
        return None
    if data.get("version", 0) != VERSION:
        return None
    return data


def _hydrate_cfg_result(data: Any) -> Tuple[Optional[LopeCfg], Optional[str]]:
    """Strictly validate raw JSON into LopeCfg. Returns (cfg, None) or (None, reason)."""
    if not isinstance(data, dict):
        return None, "config root must be a JSON object"
    if "version" not in data:
        return None, "missing required 'version' field (expected 1)"
    if data.get("version") != VERSION:
        return None, f"unsupported config version {data.get('version')!r} (expected 1)"

    validators = data.get("validators")
    if "validators" not in data:
        return None, "missing required 'validators' array"
    if not isinstance(validators, list):
        return None, "'validators' must be a JSON array"
    if not all(isinstance(v, str) for v in validators):
        return None, "'validators' entries must be strings"

    if "primary" not in data:
        return None, "missing required 'primary' string"
    primary = data.get("primary")
    if not isinstance(primary, str):
        return None, "'primary' must be a string"

    timeout = data.get("timeout", DEFAULT_MODEL_CALL_TIMEOUT_SECONDS)
    if not isinstance(timeout, int):
        return None, "'timeout' must be an integer"
    parallel = data.get("parallel", True)
    if not isinstance(parallel, bool):
        return None, "'parallel' must be a boolean"

    if "providers" not in data:
        providers: List[Dict[str, Any]] = []
    else:
        raw_providers = data["providers"]
        if not isinstance(raw_providers, list):
            return None, "'providers' must be a JSON array"
        for idx, entry in enumerate(raw_providers):
            if not isinstance(entry, dict):
                return None, f"'providers[{idx}]' must be a JSON object"
            if "name" in entry and not isinstance(entry["name"], str):
                return None, f"'providers[{idx}].name' must be a string"
            if "type" in entry and not isinstance(entry["type"], str):
                return None, f"'providers[{idx}].type' must be a string"
        providers = list(raw_providers)

    if "disabled" not in data:
        disabled: List[str] = []
    else:
        raw_disabled = data["disabled"]
        if not isinstance(raw_disabled, list):
            return None, "'disabled' must be a JSON array of strings"
        for idx, item in enumerate(raw_disabled):
            if not isinstance(item, str):
                return None, f"'disabled[{idx}]' must be a string"
        disabled = list(raw_disabled)

    run_timeout = data.get("run_timeout")
    if run_timeout is not None and (not isinstance(run_timeout, int) or run_timeout <= 0):
        return None, "'run_timeout' must be a positive integer or null"
    allow_unbounded_run = data.get("allow_unbounded_run", False)
    if not isinstance(allow_unbounded_run, bool):
        return None, "'allow_unbounded_run' must be a boolean"
    max_calls = data.get("max_calls", DEFAULT_MAX_EXTERNAL_CALLS)
    max_input_bytes = data.get("max_input_bytes", DEFAULT_MAX_INPUT_BYTES)
    max_output_bytes = data.get("max_output_bytes", DEFAULT_MAX_OUTPUT_BYTES)
    max_chunks = data.get("max_chunks", DEFAULT_MAX_CHUNKS)
    for k, v in (
        ("max_calls", max_calls),
        ("max_input_bytes", max_input_bytes),
        ("max_output_bytes", max_output_bytes),
        ("max_chunks", max_chunks),
    ):
        if not isinstance(v, int) or v <= 0:
            return None, f"'{k}' must be a positive integer"
    request_policy = data.get("request_policy", "auto")
    if request_policy not in ("auto", "direct", "chunk"):
        return None, "'request_policy' must be one of 'auto', 'direct', 'chunk'"

    learned: Dict[str, LearnedAdapter] = {}
    if "learned_adapters" in data:
        learned_raw = data["learned_adapters"]
        if not isinstance(learned_raw, dict):
            return None, "'learned_adapters' must be a JSON object"
        for cli_name, entry in learned_raw.items():
            if not isinstance(entry, dict):
                return None, f"'learned_adapters.{cli_name}' must be a JSON object"
            argv = entry.get("argv_template", [])
            if not isinstance(argv, list):
                return None, (
                    f"'learned_adapters.{cli_name}.argv_template' must be a JSON array of strings"
                )
            if not all(isinstance(x, str) for x in argv):
                return None, f"'learned_adapters.{cli_name}.argv_template' entries must be strings"
            try:
                ts = float(entry.get("timestamp", 0.0))
            except (TypeError, ValueError):
                return None, f"'learned_adapters.{cli_name}.timestamp' must be numeric"
            try:
                conf = float(entry.get("confidence", 0.0))
            except (TypeError, ValueError):
                return None, f"'learned_adapters.{cli_name}.confidence' must be numeric"
            learned[cli_name] = LearnedAdapter(
                argv_template=argv,
                stdin_mode=entry.get("stdin_mode", "none"),
                stdout_parser=entry.get("stdout_parser", "plaintext"),
                timestamp=ts,
                source_cli=entry.get("source_cli", ""),
                confidence=conf,
            )

    return (
        LopeCfg(
            validators=list(validators),
            primary=primary,
            timeout=timeout,
            parallel=parallel,
            providers=providers,
            disabled=disabled,
            learned_adapters=learned,
            run_timeout=run_timeout,
            allow_unbounded_run=allow_unbounded_run,
            max_calls=max_calls,
            max_input_bytes=max_input_bytes,
            max_output_bytes=max_output_bytes,
            request_policy=request_policy,
            max_chunks=max_chunks,
        ),
        None,
    )


def _hydrate_cfg(data: Dict[str, Any]) -> Optional[LopeCfg]:
    """Build a LopeCfg from a validated raw dict. Returns None on bad shape."""
    cfg, _ = _hydrate_cfg_result(data)
    return cfg


def parse_legacy_starter(data: Any) -> Tuple[Optional[LopeCfg], Optional[str]]:
    """Parse the exact versionless legacy SleepBanana Desktop starter into a v1 LopeCfg.

    Only the exact 4-key starter (`primary`, `validators`, `parallel`, `timeout`) is accepted.
    """
    if not isinstance(data, dict):
        return None, "root must be a JSON object"
    if "version" in data:
        return None, "config has a 'version' key (not a versionless legacy starter)"
    expected_keys = {"primary", "validators", "parallel", "timeout"}
    if set(data.keys()) != expected_keys:
        return None, "expected exact keys: primary, validators, parallel, timeout"

    raw_validators = data["validators"]
    if not isinstance(raw_validators, list):
        return None, "'validators' must be a JSON array"
    if len(raw_validators) > 3:
        return None, "legacy starter 'validators' cannot have more than 3 entries"
    seen = set()
    validators: List[str] = []
    for item in raw_validators:
        if not isinstance(item, str):
            return None, "'validators' entries must be strings"
        if item not in LEGACY_STARTER_KNOWN_IDS:
            return None, f"unrecognized legacy starter validator ID {item!r}"
        if item in seen:
            return None, f"duplicate validator ID {item!r} in legacy starter"
        seen.add(item)
        validators.append(item)

    primary = data["primary"]
    if not isinstance(primary, str):
        return None, "'primary' must be a string"
    if not validators:
        if primary != "claude":
            return None, "empty legacy starter must have primary 'claude'"
    elif validators[0] != primary:
        return None, "populated legacy starter 'primary' must match validators[0]"

    parallel = data["parallel"]
    if not isinstance(parallel, bool):
        return None, "'parallel' must be a boolean"

    timeout = data["timeout"]
    if isinstance(timeout, bool) or not isinstance(timeout, int) or timeout <= 0:
        return None, "'timeout' must be a positive integer"

    return (
        LopeCfg(
            validators=validators,
            primary=primary,
            timeout=timeout,
            parallel=parallel,
            providers=[],
            disabled=[],
        ),
        None,
    )


def is_legacy_starter_file(path: str) -> bool:
    """True when `path` exists, parses as JSON, and matches the exact legacy starter."""
    try:
        with open(path, encoding="utf-8") as f:
            raw = json.load(f)
    except Exception:
        return False
    cfg, _ = parse_legacy_starter(raw)
    return cfg is not None


def read_raw_json(path: str, retries: int = 1) -> Tuple[str, Any, Optional[str]]:
    """Read raw JSON with explicit state: ('missing'|'ok'|'invalid'|'unreadable', data, reason)."""
    attempt = 0
    while True:
        try:
            st = os.lstat(path)
        except FileNotFoundError:
            return "missing", None, None
        except OSError as exc:
            return "unreadable", None, str(exc)

        is_symlink = os.path.islink(path)
        try:
            with open(path, "rb") as f:
                raw_bytes = f.read()
        except FileNotFoundError as exc:
            if is_symlink:
                return "unreadable", None, f"dangling symlink: {exc}"
            if attempt < retries:
                attempt += 1
                time.sleep(0.05)
                continue
            return "missing", None, None
        except OSError as exc:
            return "unreadable", None, str(exc)

        try:
            text = raw_bytes.decode("utf-8")
        except UnicodeDecodeError as exc:
            if attempt < retries:
                attempt += 1
                time.sleep(0.05)
                continue
            return "invalid", None, f"config is not valid UTF-8: {exc}"

        try:
            parsed = json.loads(text)
        except json.JSONDecodeError as exc:
            if attempt < retries:
                attempt += 1
                time.sleep(0.05)
                continue
            return "invalid", None, f"invalid JSON: {exc}"

        _ = st
        return "ok", parsed, None


def load_state(path: str, retries: int = 1) -> ConfigLoadResult:
    """Load config with typed state: missing | valid | invalid | unreadable."""
    status, data, reason = read_raw_json(path, retries=retries)
    if status == "missing":
        return ConfigLoadResult(state="missing")
    if status in ("invalid", "unreadable"):
        return ConfigLoadResult(state=status, reason=reason)
    cfg, err = _hydrate_cfg_result(data)
    if err is not None or cfg is None:
        return ConfigLoadResult(state="invalid", reason=err or "invalid config")
    return ConfigLoadResult(state="valid", cfg=cfg)


def _safe_read(path: str, retries: int = 1) -> Optional[Dict[str, Any]]:
    """Read config JSON, tolerating the atomic-rename race on concurrent writers."""
    status, data, _ = read_raw_json(path, retries=retries)
    if status != "ok":
        return None
    return data


def load(path: str) -> Optional[LopeCfg]:
    """Load config from JSON file. Returns None if missing, invalid, or unreadable."""
    res = load_state(path)
    return res.cfg if res.state == "valid" else None


def _env_list(name: str) -> Optional[List[str]]:
    """Parse a comma-separated env var into a list, or None if unset/empty."""
    val = os.environ.get(name)
    if not val:
        return None
    return [s.strip() for s in val.split(",") if s.strip()]


def _env_int(name: str) -> Optional[int]:
    val = os.environ.get(name)
    if not val:
        return None
    try:
        return int(val)
    except ValueError:
        return None


def _env_bool(name: str) -> Optional[bool]:
    val = os.environ.get(name)
    if val is None:
        return None
    return val.lower() in ("1", "true", "yes", "on")


def load_layered(
    cwd: Optional[str] = None,
    env: Optional[Dict[str, str]] = None,
    cli_overrides: Optional[Dict[str, Any]] = None,
) -> LopeCfg:
    """Load config with 5-layer precedence, highest-wins per field.

    Args:
      cwd: Working directory for per-project config lookup. Defaults to os.getcwd().
      env: Environment mapping for the env-var layer. Defaults to os.environ.
           Pass a custom dict in tests without monkeypatching os.environ.
      cli_overrides: Argparse-derived dict with keys validators/primary/timeout/parallel.

    Layers, from lowest to highest precedence:
      1. Built-in defaults (empty validators, 960s timeout, parallel=True)
      2. User global config  (~/.lope/config.json)
      3. Per-project config  (./.lope/config.json in cwd, if present)
      4. Environment variables (LOPE_VALIDATORS, LOPE_PRIMARY, etc.)
      5. CLI overrides (passed in by the caller from argparse)

    Each layer overrides the previous one field-by-field — a user can set
    LOPE_VALIDATORS in their shell while still inheriting timeout and
    parallel from the global file.

    Returns a LopeCfg with the merged result. Never writes anything; callers
    that want to persist must call save() explicitly.
    """
    # Use os.environ by default. Tests may pass a custom dict.
    if env is None:
        env = os.environ
    # Layer 1: built-in defaults
    merged: Dict[str, Any] = {
        "validators": [],
        "primary": "",
        "timeout": DEFAULT_MODEL_CALL_TIMEOUT_SECONDS,
        "parallel": True,
        "providers": [],
        "disabled": [],
        "learned_adapters": {},
        "run_timeout": None,
        "allow_unbounded_run": False,
        "max_calls": DEFAULT_MAX_EXTERNAL_CALLS,
        "max_input_bytes": DEFAULT_MAX_INPUT_BYTES,
        "max_output_bytes": DEFAULT_MAX_OUTPUT_BYTES,
        "request_policy": "auto",
        "max_chunks": DEFAULT_MAX_CHUNKS,
    }

    # Layer 2: user global
    global_cfg = load(default_path())
    if global_cfg is not None:
        merged["validators"] = list(global_cfg.validators)
        merged["primary"] = global_cfg.primary
        merged["timeout"] = global_cfg.timeout
        merged["parallel"] = global_cfg.parallel
        merged["providers"] = list(global_cfg.providers)
        merged["disabled"] = list(global_cfg.disabled)
        merged["learned_adapters"] = dict(global_cfg.learned_adapters)
        merged["run_timeout"] = global_cfg.run_timeout
        merged["allow_unbounded_run"] = global_cfg.allow_unbounded_run
        merged["max_calls"] = global_cfg.max_calls
        merged["max_input_bytes"] = global_cfg.max_input_bytes
        merged["max_output_bytes"] = global_cfg.max_output_bytes
        merged["request_policy"] = global_cfg.request_policy
        merged["max_chunks"] = global_cfg.max_chunks

    # Layer 3: per-project (./.lope/config.json in cwd)
    # Read raw JSON once — avoids a double _safe_read and lets us apply a
    # relaxed version policy: absent `version` key = partial override (accept);
    # only reject on explicit version mismatch with the current schema.
    proj_raw = _safe_read(project_path(cwd)) or {}
    if proj_raw:
        proj_version = proj_raw.get("version")
        if proj_version is None or proj_version == VERSION:
            if isinstance(proj_raw.get("validators"), list):
                merged["validators"] = [
                    s for s in proj_raw["validators"] if isinstance(s, str)
                ]
            if isinstance(proj_raw.get("primary"), str):
                merged["primary"] = proj_raw["primary"]
            if isinstance(proj_raw.get("timeout"), int):
                merged["timeout"] = proj_raw["timeout"]
            if isinstance(proj_raw.get("parallel"), bool):
                merged["parallel"] = proj_raw["parallel"]
            if isinstance(proj_raw.get("providers"), list) and proj_raw["providers"]:
                merged["providers"] = list(proj_raw["providers"])
            if isinstance(proj_raw.get("run_timeout"), int) and proj_raw["run_timeout"] > 0:
                merged["run_timeout"] = proj_raw["run_timeout"]
            if isinstance(proj_raw.get("allow_unbounded_run"), bool):
                merged["allow_unbounded_run"] = proj_raw["allow_unbounded_run"]
            for key in ("max_calls", "max_input_bytes", "max_output_bytes", "max_chunks"):
                if isinstance(proj_raw.get(key), int) and proj_raw[key] > 0:
                    merged[key] = proj_raw[key]
            if proj_raw.get("request_policy") in ("auto", "direct", "chunk"):
                merged["request_policy"] = proj_raw["request_policy"]
            # learned_adapters intentionally NOT inherited from project config —
            # those are always user-global.

    # Layer 4: environment variables (read from the `env` mapping arg)
    raw_validators = env.get("LOPE_VALIDATORS")
    if raw_validators:
        merged["validators"] = [s.strip() for s in raw_validators.split(",") if s.strip()]
    raw_primary = env.get("LOPE_PRIMARY")
    if raw_primary:
        merged["primary"] = raw_primary
    raw_timeout = env.get("LOPE_TIMEOUT")
    if raw_timeout:
        try:
            merged["timeout"] = int(raw_timeout)
        except ValueError:
            pass
    raw_parallel = env.get("LOPE_PARALLEL")
    if raw_parallel is not None:
        merged["parallel"] = raw_parallel.lower() in ("1", "true", "yes", "on")
    raw_sequential = env.get("LOPE_SEQUENTIAL", "")
    if raw_sequential.lower() in ("1", "true", "yes", "on"):
        merged["parallel"] = False
    env_ints = {
        "LOPE_RUN_TIMEOUT": "run_timeout",
        "LOPE_MAX_CALLS": "max_calls",
        "LOPE_MAX_INPUT_BYTES": "max_input_bytes",
        "LOPE_MAX_OUTPUT_BYTES": "max_output_bytes",
        "LOPE_MAX_CHUNKS": "max_chunks",
    }
    for env_name, key in env_ints.items():
        raw = env.get(env_name)
        if raw:
            try:
                value = int(raw)
            except ValueError:
                continue
            if value > 0:
                merged[key] = value
    if env.get("LOPE_ALLOW_UNBOUNDED_RUN", "").lower() in ("1", "true", "yes", "on"):
        merged["allow_unbounded_run"] = True
        merged["run_timeout"] = None
    if env.get("LOPE_REQUEST_POLICY") in ("auto", "direct", "chunk"):
        merged["request_policy"] = env["LOPE_REQUEST_POLICY"]

    # Layer 5: CLI overrides (from argparse in cli.py)
    if cli_overrides:
        for key, value in cli_overrides.items():
            if value is None:
                continue
            if key in (
                "validators", "primary", "timeout", "parallel", "run_timeout",
                "allow_unbounded_run", "max_calls", "max_input_bytes",
                "max_output_bytes", "request_policy", "max_chunks",
            ):
                merged[key] = value
        if cli_overrides.get("allow_unbounded_run") is True:
            merged["run_timeout"] = None
        elif cli_overrides.get("run_timeout") is not None:
            merged["allow_unbounded_run"] = False

    return LopeCfg(
        validators=merged["validators"],
        primary=merged["primary"],
        timeout=merged["timeout"],
        parallel=merged["parallel"],
        providers=merged["providers"],
        disabled=merged["disabled"],
        learned_adapters=merged["learned_adapters"],
        run_timeout=merged["run_timeout"],
        allow_unbounded_run=merged["allow_unbounded_run"],
        max_calls=merged["max_calls"],
        max_input_bytes=merged["max_input_bytes"],
        max_output_bytes=merged["max_output_bytes"],
        request_policy=merged["request_policy"],
        max_chunks=merged["max_chunks"],
    )


def _adapter_to_dict(adapter: LearnedAdapter) -> Dict[str, Any]:
    return {
        "argv_template": adapter.argv_template,
        "stdin_mode": adapter.stdin_mode,
        "stdout_parser": adapter.stdout_parser,
        "timestamp": adapter.timestamp,
        "source_cli": adapter.source_cli,
        "confidence": adapter.confidence,
    }


def configured_lock_timeout() -> float:
    raw = os.environ.get("LOPE_CONFIG_LOCK_TIMEOUT", "").strip()
    if raw:
        try:
            secs = float(raw)
            if math.isfinite(secs) and secs >= 0.0:
                return secs
        except ValueError:
            pass
    return DEFAULT_LOCK_TIMEOUT_SECONDS


@contextmanager
def config_lock(path: str, timeout: Optional[float] = None) -> Iterator[None]:
    """Acquire an exclusive cross-process flock on `<path>.lock` with bounded timeout."""
    target = Path(path)
    wait_secs = configured_lock_timeout() if timeout is None else timeout
    lock_path = target.with_suffix(target.suffix + ".lock")
    try:
        target.parent.mkdir(parents=True, exist_ok=True)
        lock_fp = open(lock_path, "a+")
    except OSError as exc:
        raise ConfigLockError(f"failed to open config lock {lock_path}: {exc}") from exc

    deadline = time.monotonic() + wait_secs
    backoff = 0.005
    locked = False
    try:
        while True:
            try:
                fcntl.flock(lock_fp.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
                locked = True
                break
            except OSError as exc:
                if exc.errno == errno.EINTR:
                    continue
                if exc.errno in (errno.EAGAIN, errno.EWOULDBLOCK):
                    now = time.monotonic()
                    if now >= deadline:
                        raise ConfigLockTimeoutError(
                            f"timed out after {wait_secs:.3f}s waiting for config lock {lock_path}"
                        ) from exc
                    remaining = deadline - now
                    time.sleep(min(backoff, remaining))
                    backoff = min(backoff * 2.0, 0.025)
                    continue
                raise ConfigLockError(
                    f"failed to acquire config lock {lock_path}: {exc}"
                ) from exc
        yield
    finally:
        if locked:
            try:
                fcntl.flock(lock_fp.fileno(), fcntl.LOCK_UN)
            except OSError:
                pass
        lock_fp.close()


def _serialize_cfg(cfg: LopeCfg) -> Dict[str, Any]:
    data: Dict[str, Any] = {
        "version": VERSION,
        "validators": cfg.validators,
        "primary": cfg.primary,
        "timeout": cfg.timeout,
        "parallel": cfg.parallel,
        "providers": cfg.providers,
    }
    if cfg.disabled:
        data["disabled"] = list(cfg.disabled)
    if cfg.learned_adapters:
        data["learned_adapters"] = {
            name: _adapter_to_dict(adapter)
            for name, adapter in cfg.learned_adapters.items()
        }
    if cfg.run_timeout is not None:
        data["run_timeout"] = cfg.run_timeout
    if cfg.allow_unbounded_run:
        data["allow_unbounded_run"] = True
    if cfg.max_calls != DEFAULT_MAX_EXTERNAL_CALLS:
        data["max_calls"] = cfg.max_calls
    if cfg.max_input_bytes != DEFAULT_MAX_INPUT_BYTES:
        data["max_input_bytes"] = cfg.max_input_bytes
    if cfg.max_output_bytes != DEFAULT_MAX_OUTPUT_BYTES:
        data["max_output_bytes"] = cfg.max_output_bytes
    if cfg.request_policy != "auto":
        data["request_policy"] = cfg.request_policy
    if cfg.max_chunks != DEFAULT_MAX_CHUNKS:
        data["max_chunks"] = cfg.max_chunks
    return data


def save_unlocked(cfg: LopeCfg, path: str) -> None:
    """Atomic write to `path`; caller must already hold `config_lock(path)`."""
    target = Path(path)
    target.parent.mkdir(parents=True, exist_ok=True)
    data = _serialize_cfg(cfg)

    tmp_fd, tmp_path = tempfile.mkstemp(dir=str(target.parent), suffix=".tmp")
    try:
        with os.fdopen(tmp_fd, "w") as f:
            json.dump(data, f)
            f.flush()
            os.fsync(f.fileno())
        Path(tmp_path).replace(target)
    except Exception:
        try:
            Path(tmp_path).unlink()
        except Exception:
            pass
        raise


def save(cfg: LopeCfg, path: str) -> None:
    """Atomic, locked write to the given path with bounded lock timeout."""
    with config_lock(path):
        save_unlocked(cfg, path)
