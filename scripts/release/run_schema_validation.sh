#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
VENV_PY="${SCRIPT_DIR}/.venv/bin/python"

if [[ -x "$VENV_PY" ]]; then
  PYTHON_BIN="$VENV_PY"
else
  PYTHON_BIN="python3"
fi

exec "$PYTHON_BIN" - "$SCRIPT_DIR" <<'PY'
import json
import subprocess
import sys
import tempfile
from pathlib import Path

try:
    from jsonschema import Draft202012Validator, FormatChecker
except ImportError:
    print(
        "ERROR: Python package 'jsonschema' is required. "
        "Run scripts/release/setup_venv.sh or install jsonschema.",
        file=sys.stderr,
    )
    sys.exit(1)

script_dir = Path(sys.argv[1])
schema_path = script_dir / "build-environment.schema.json"
build_env_script = script_dir / "build_environment.py"

schema = json.loads(schema_path.read_text(encoding="utf-8"))
Draft202012Validator.check_schema(schema)
validator = Draft202012Validator(schema, format_checker=FormatChecker())

with tempfile.TemporaryDirectory() as tmp:
    tmp_path = Path(tmp)
    binary = tmp_path / "vault-conductor"
    archive = tmp_path / "vault-conductor-0.3.1-x86_64-unknown-linux-musl.tar.gz"
    sbom = tmp_path / "vault-conductor-0.3.1-x86_64-unknown-linux-musl.spdx.json"
    cross_toml = tmp_path / "Cross.toml"
    cross_ctx = tmp_path / "cross-context.json"
    cargo_out = tmp_path / "cargo-env.json"
    cross_out = tmp_path / "cross-env.json"

    binary.write_bytes(b"binary-bytes")
    archive.write_bytes(b"archive-bytes")
    sbom.write_text('{"spdxVersion": "SPDX-2.3"}\n', encoding="utf-8")
    cross_toml.write_text(
        '[target.x86_64-unknown-linux-gnu]\nimage = "ghcr.io/cross-rs/x86_64-unknown-linux-gnu:0.2.5"\n',
        encoding="utf-8",
    )

    subprocess.run(
        [
            sys.executable,
            str(build_env_script),
            "collect",
            "--app-name", "vault-conductor",
            "--app-version", "0.3.1",
            "--bin-name", "vault-conductor",
            "--target", "x86_64-unknown-linux-musl",
            "--builder", "cargo",
            "--binary-path", str(binary),
            "--archive-path", str(archive),
            "--output", str(cargo_out),
        ],
        check=True,
    )
    cargo_doc = json.loads(cargo_out.read_text(encoding="utf-8"))
    validator.validate(cargo_doc)

    subprocess.run(
        [
            sys.executable,
            str(build_env_script),
            "prepare-cross",
            "--target", "x86_64-unknown-linux-gnu",
            "--cross-config", str(cross_toml),
            "--cross-version", "cross 0.2.5",
            "--output", str(cross_ctx),
        ],
        check=True,
    )
    subprocess.run(
        [
            sys.executable,
            str(build_env_script),
            "collect",
            "--app-name", "vault-conductor",
            "--app-version", "0.3.1",
            "--bin-name", "vault-conductor",
            "--target", "x86_64-unknown-linux-gnu",
            "--builder", "cross",
            "--binary-path", str(binary),
            "--archive-path", str(archive),
            "--cross-context", str(cross_ctx),
            "--sbom-path", str(sbom),
            "--output", str(cross_out),
        ],
        check=True,
    )
    cross_doc = json.loads(cross_out.read_text(encoding="utf-8"))
    validator.validate(cross_doc)

    invalid_doc = dict(cargo_doc)
    invalid_doc["schema_version"] = "9.9"
    if validator.is_valid(invalid_doc):
        print("ERROR: Schema unexpectedly accepted invalid schema_version", file=sys.stderr)
        sys.exit(1)

print("Schema validation passed for build-environment.schema.json (cargo, cross+SBOM, negative test).")
PY
