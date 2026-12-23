#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname "${BASH_SOURCE[0]}")" >/dev/null && pwd)"
SCHEMA_PATH="${SCRIPT_DIR}/build-environment.schema.json"

VENV_PY="${SCRIPT_DIR}/.venv/bin/python"
if [[ -x "$VENV_PY" ]]; then
  PYTHON="$VENV_PY"
else
  PYTHON="python3"
fi

echo "Running JSON Schema validation..."

"$PYTHON" - "$SCHEMA_PATH" "$@" <<'EOF'
import json
from pathlib import Path
import sys

import jsonschema

schema_path = Path(sys.argv[1])
record_paths = [Path(arg) for arg in sys.argv[2:]]

schema = json.loads(schema_path.read_text(encoding="utf-8"))
jsonschema.Draft202012Validator.check_schema(schema)
print("Schema is valid Draft 2020-12")

validator = jsonschema.Draft202012Validator(schema)
for record_path in record_paths:
    record = json.loads(record_path.read_text(encoding="utf-8"))
    validator.validate(record)
    print(f"Validated {record_path}")
EOF
