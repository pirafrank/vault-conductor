#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
VENV_PY="${SCRIPT_DIR}/.venv/bin/python"

if [[ -x "$VENV_PY" ]]; then
  if "$VENV_PY" -m pytest --version >/dev/null 2>&1; then
    exec "$VENV_PY" -m pytest "$SCRIPT_DIR" -v
  fi
  exec "$VENV_PY" -m unittest discover -s "$SCRIPT_DIR" -p "test_*.py" -v
fi

if python3 -m pytest --version >/dev/null 2>&1; then
  exec python3 -m pytest "$SCRIPT_DIR" -v
fi

exec python3 -m unittest discover -s "$SCRIPT_DIR" -p "test_*.py" -v
