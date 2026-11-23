#!/usr/bin/env python3
"""r176 S1/S2: one reader per language for the packaging path overrides.

Read-only: imports the four soak scripts (module level only, no main()), checks that their
EVID follows SV_EVIDENCE_DIR, and checks the documented precedence. No machine state is touched.
"""
from __future__ import annotations

import importlib.util
import os
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent
sys.path.insert(0, str(ROOT))
import soak_common  # noqa: E402

KEYS = ("SV_EVIDENCE_DIR", "SV_BINDIR", "SV_SOAK_SV_BIN", "SV_TRAY_INSTALLED_BIN")


def load(name: str):
    spec = importlib.util.spec_from_file_location(f"r176_{name[:-3]}", ROOT / name)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


saved = {key: os.environ.get(key) for key in KEYS}
try:
    for key in KEYS:
        os.environ.pop(key, None)
    assert soak_common.evidence_dir() == Path("/root/sv1/ec/evidence")
    assert soak_common.sv_bin() == "/usr/local/bin/sv"

    with tempfile.TemporaryDirectory(prefix="sv-r176-paths-") as tmp:
        root = Path(tmp)
        os.environ["SV_EVIDENCE_DIR"] = str(root)
        os.environ["SV_BINDIR"] = str(root / "bin")
        assert soak_common.evidence_dir() == root
        assert soak_common.sv_bin() == str(root / "bin" / "sv")

        # The old drill override still beats the new SV_BINDIR.
        os.environ["SV_SOAK_SV_BIN"] = "/tmp/fake-sv"
        assert soak_common.sv_bin() == "/tmp/fake-sv"

        for name in ("soak-sample.py", "soak-verdict.py", "soak-drive.py", "stack-ab.py"):
            module = load(name)
            assert module.EVID == root, f"{name}: {module.EVID} != {root}"

    # stack-ab.py gained an explicit --jsonl; the CLI wins over the environment.
    out = subprocess.run(
        [sys.executable, str(ROOT / "stack-ab.py"), "--help"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout
    assert "--jsonl" in out, "stack-ab.py must accept an explicit --jsonl"
finally:
    for key, value in saved.items():
        if value is None:
            os.environ.pop(key, None)
        else:
            os.environ[key] = value

print("r176 path overrides: default, env and drill precedence OK")
