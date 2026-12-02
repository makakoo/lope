"""CW-6.2 regression tests for the Python compatibility runtime.

Covers all 6 upstream requirements:
  1. Typed config load state (missing | valid | invalid | unreadable) & fail-closed mutators.
  2. Lossless import of the exact legacy SleepBanana starter (both cw61 byte fixtures).
  3. Cross-process lock held from load through rename (20x concurrent race + lock timeout).
  4. Versioned `lope team list --json` with separate PATH availability, never invoking providers.
  5. No-discovery run mode (`--no-discovery` and `LOPE_NO_DISCOVERY=1`) with distinct exit code 78.
  6. Disabled built-in tombstones persisted in `disabled`, shown in list/--json, removed on enable.
"""

from __future__ import annotations

import concurrent.futures
import fcntl
import hashlib
import json
import os
import stat
import subprocess
import sys
import threading
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent

LEGACY_EMPTY_BYTES = (
    b'{\n  "primary": "claude",\n  "validators": [],\n  "parallel": true,\n  "timeout": 900\n}\n'
)
LEGACY_EMPTY_SHA256 = "dc0ad4e5ebf6778c11e8aad7036cd262321003cd84a60939ab3e8b56052496c6"

LEGACY_POPULATED_BYTES = (
    b'{\n  "primary": "codex",\n  "validators": [\n    "codex",\n    "gemini"\n  ],\n'
    b'  "parallel": true,\n  "timeout": 900\n}\n'
)
LEGACY_POPULATED_SHA256 = "e301187ce845e7ec27352f250fcaa3a8d47888dac283f6caefbfcebd22f26ea1"

EXIT_NO_VALIDATORS = 78


def _make_sandbox(tmp_path: Path):
    lope_home = tmp_path / "lope-home"
    home = tmp_path / "home"
    work = tmp_path / "work"
    bindir = tmp_path / "bin"
    for d in (lope_home, home, work, bindir):
        d.mkdir(parents=True, exist_ok=True)
    return lope_home, home, work, bindir


def _run_py_lope(
    lope_home: Path, home: Path, work: Path, bindir: Path, argv: list[str], extra_env=None, timeout: float = 10.0
):
    env = {
        "LOPE_HOME": str(lope_home),
        "HOME": str(home),
        "LOPE_WORKDIR": str(work),
        "PATH": str(bindir),
        "PYTHONPATH": str(REPO_ROOT),
        "PYTHONDONTWRITEBYTECODE": "1",
    }
    if extra_env:
        env.update(extra_env)
    return subprocess.run(
        [sys.executable, "-m", "lope", *argv],
        cwd=str(work),
        env=env,
        capture_output=True,
        text=True,
        timeout=timeout,
    )


def _install_stub(bindir: Path, name: str, log_path: Path) -> Path:
    p = bindir / name
    p.write_text(f'#!/bin/sh\necho invoked >> "{log_path}"\nexit 99\n')
    p.chmod(0o755)
    return p


def test_cw62_1_typed_load_state_and_refusal(tmp_path):
    from lope.config import load_state

    lope_home, home, work, bindir = _make_sandbox(tmp_path)
    cfg_path = lope_home / "config.json"

    res = load_state(str(cfg_path))
    assert res.state == "missing"

    invalid_cases = [
        b"{",
        b'{"version":1,"validators":"claude","primary":"","note":"keep"}',
        b'{"version":1,"validators":["codex"],"primary":"codex","providers":{"x":1}}',
        b'{"version":1,"validators":["codex"],"primary":"codex","providers":["bad"]}',
        b'{"version":1,"validators":["codex"],"primary":"codex","disabled":{"codex":true}}',
        b'{"version":1,"validators":["codex"],"primary":"codex","learned_adapters":[]}',
        LEGACY_EMPTY_BYTES,
        LEGACY_POPULATED_BYTES,
    ]
    for raw in invalid_cases:
        cfg_path.write_bytes(raw)
        st = load_state(str(cfg_path))
        assert st.state == "invalid" and st.reason
        for argv in (
            ["team", "enable", "opencode"],
            ["team", "disable", "codex"],
            ["team", "add", "c1", "--cmd", "echo {prompt}"],
            ["team", "remove", "codex"],
        ):
            p = _run_py_lope(lope_home, home, work, bindir, argv)
            assert p.returncode != 0, f"expected refusal for {argv} on {raw!r}"
            assert cfg_path.read_bytes() == raw

    if os.geteuid() != 0:
        valid_bytes = b'{"version":1,"validators":["codex"],"primary":"codex","timeout":480,"parallel":true,"providers":[]}'
        cfg_path.write_bytes(valid_bytes)
        cfg_path.chmod(0o000)
        try:
            st = load_state(str(cfg_path))
            assert st.state == "unreadable" and st.reason
            p = _run_py_lope(lope_home, home, work, bindir, ["team", "enable", "opencode"])
            assert p.returncode != 0
        finally:
            cfg_path.chmod(stat.S_IRUSR | stat.S_IWUSR)
        assert cfg_path.read_bytes() == valid_bytes


def test_cw62_2_import_legacy_starter(tmp_path):
    assert len(LEGACY_EMPTY_BYTES) == 84
    assert hashlib.sha256(LEGACY_EMPTY_BYTES).hexdigest() == LEGACY_EMPTY_SHA256
    assert len(LEGACY_POPULATED_BYTES) == 112
    assert hashlib.sha256(LEGACY_POPULATED_BYTES).hexdigest() == LEGACY_POPULATED_SHA256

    lope_home, home, work, bindir = _make_sandbox(tmp_path)
    cfg_path = lope_home / "config.json"

    cfg_path.write_bytes(LEGACY_EMPTY_BYTES)
    p = _run_py_lope(lope_home, home, work, bindir, ["team", "import-legacy-starter"])
    assert p.returncode == 0, p.stderr
    data = json.loads(cfg_path.read_text())
    assert data["version"] == 1
    assert data["validators"] == []
    assert data["primary"] == "claude"
    assert data["parallel"] is True
    assert data["timeout"] == 900

    cfg_path.write_bytes(LEGACY_POPULATED_BYTES)
    p = _run_py_lope(lope_home, home, work, bindir, ["team", "import-legacy-starter"])
    assert p.returncode == 0, p.stderr
    data = json.loads(cfg_path.read_text())
    assert data["version"] == 1
    assert data["validators"] == ["codex", "gemini"]
    assert data["primary"] == "codex"
    assert data["parallel"] is True
    assert data["timeout"] == 900

    for bad in (
        b'{"primary":"codex","validators":["codex"],"parallel":true}',
        b'{"primary":"codex","validators":["codex"],"parallel":true,"timeout":900,"extra":1}',
        b'{"primary":"claude","validators":["codex"],"parallel":true,"timeout":900}',
        b'{"primary":"unknown","validators":["unknown"],"parallel":true,"timeout":900}',
    ):
        cfg_path.write_bytes(bad)
        p = _run_py_lope(lope_home, home, work, bindir, ["team", "import-legacy-starter"])
        assert p.returncode != 0
        assert cfg_path.read_bytes() == bad


def test_cw62_3_concurrent_team_enable_race_20_trials_and_timeout(tmp_path):
    lope_home, home, work, bindir = _make_sandbox(tmp_path)
    cfg_path = lope_home / "config.json"
    blank = b'{"version":1,"validators":[],"primary":"","timeout":480,"parallel":true,"providers":[]}'

    for trial in range(1, 21):
        cfg_path.write_bytes(blank)
        barrier = threading.Barrier(3)

        def worker(member):
            barrier.wait()
            return _run_py_lope(lope_home, home, work, bindir, ["team", "enable", member])

        with concurrent.futures.ThreadPoolExecutor(2) as ex:
            f1 = ex.submit(worker, "codex")
            f2 = ex.submit(worker, "claude")
            barrier.wait()
            r1, r2 = f1.result(), f2.result()

        assert r1.returncode == 0, f"trial {trial}: {r1.stderr}"
        assert r2.returncode == 0, f"trial {trial}: {r2.stderr}"
        data = json.loads(cfg_path.read_text())
        assert set(data["validators"]) == {"codex", "claude"}, f"trial {trial}: {data}"

    # Lock timeout test
    initial = b'{"version":1,"validators":["codex"],"primary":"codex","timeout":480,"parallel":true,"providers":[]}'
    cfg_path.write_bytes(initial)
    lock_fp = open(lope_home / "config.json.lock", "a+")
    fcntl.flock(lock_fp.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
    try:
        p = _run_py_lope(
            lope_home,
            home,
            work,
            bindir,
            ["team", "enable", "claude"],
            extra_env={"LOPE_CONFIG_LOCK_TIMEOUT": "0.2"},
            timeout=3.0,
        )
    finally:
        fcntl.flock(lock_fp.fileno(), fcntl.LOCK_UN)
        lock_fp.close()
    assert p.returncode != 0
    assert "lock" in p.stderr.lower() and "timed out" in p.stderr.lower()
    assert cfg_path.read_bytes() == initial


def test_cw62_4_team_list_json_and_6_tombstones(tmp_path):
    lope_home, home, work, bindir = _make_sandbox(tmp_path)
    invoke_log = lope_home / "invoked.log"
    _install_stub(bindir, "codex", invoke_log)
    _install_stub(bindir, "gemini", invoke_log)

    p = _run_py_lope(lope_home, home, work, bindir, ["team", "list", "--json"])
    assert p.returncode == 0, p.stderr
    j = json.loads(p.stdout)
    assert j["schema"] == 1
    assert j["configState"] == "missing"

    assert _run_py_lope(lope_home, home, work, bindir, ["team", "enable", "codex", "gemini"]).returncode == 0
    assert _run_py_lope(lope_home, home, work, bindir, ["team", "disable", "gemini"]).returncode == 0

    data = json.loads((lope_home / "config.json").read_text())
    assert data["validators"] == ["codex"]
    assert data["disabled"] == ["gemini"]

    p_json = _run_py_lope(lope_home, home, work, bindir, ["team", "list", "--json"])
    assert p_json.returncode == 0, p_json.stderr
    j = json.loads(p_json.stdout)
    assert j["schema"] == 1
    assert j["configState"] == "valid"
    assert j["primary"] == "codex"
    assert [m["id"] for m in j["active"]] == ["codex"]
    assert j["active"][0]["pathAvailable"] is True
    assert any(m["id"] == "gemini" and m["pathAvailable"] is True for m in j["disabled"])
    assert not any(m["id"] == "gemini" for m in j["available"])

    p_txt = _run_py_lope(lope_home, home, work, bindir, ["team", "list"])
    assert p_txt.returncode == 0
    assert "Disabled" in p_txt.stdout and "gemini" in p_txt.stdout
    assert "Available built-ins" not in p_txt.stdout

    assert _run_py_lope(lope_home, home, work, bindir, ["team", "enable", "gemini"]).returncode == 0
    data_after = json.loads((lope_home / "config.json").read_text())
    assert data_after["validators"] == ["codex", "gemini"]
    assert "disabled" not in data_after
    assert not invoke_log.exists()


def test_cw62_5_no_discovery_mode_python(tmp_path):
    lope_home, home, work, bindir = _make_sandbox(tmp_path)
    invoke_log = lope_home / "invoked.log"
    _install_stub(bindir, "claude", invoke_log)

    p1 = _run_py_lope(lope_home, home, work, bindir, ["ask", "--no-discovery", "hello"])
    assert p1.returncode == EXIT_NO_VALIDATORS, p1.stderr
    assert "no validators" in p1.stderr.lower() and "discovery" in p1.stderr.lower()
    assert not (lope_home / "config.json").exists()
    assert not invoke_log.exists()

    (lope_home / "config.json").write_text(
        '{"version":1,"validators":[],"primary":"","timeout":480,"parallel":true,"providers":[]}'
    )
    p2 = _run_py_lope(
        lope_home,
        home,
        work,
        bindir,
        ["ask", "hello"],
        extra_env={"LOPE_NO_DISCOVERY": "1"},
    )
    assert p2.returncode == EXIT_NO_VALIDATORS, p2.stderr
    assert not invoke_log.exists()
