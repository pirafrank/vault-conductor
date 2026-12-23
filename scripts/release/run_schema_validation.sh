#!/usr/bin/env bash
set -e

SCRIPT_DIR="$(cd -- "$(dirname "${BASH_SOURCE[0]}")" >/dev/null && pwd)"
cd -- "$SCRIPT_DIR" >/dev/null

VENV_PY="${SCRIPT_DIR}/.venv/bin/python"
if [[ -x "$VENV_PY" ]]; then
  PYTHON="$VENV_PY"
else
  PYTHON="python3"
fi

echo "Running JSON Schema validation..."

"$PYTHON" -c '
import json
import jsonschema

with open("./build-environment.schema.json") as schema_file:
    schema = json.load(schema_file)

jsonschema.Draft202012Validator.check_schema(schema)
print("Schema is valid Draft 2020-12")
'
