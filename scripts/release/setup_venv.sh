#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
VENV_DIR="${SCRIPT_DIR}/.venv"

if command -v uv >/dev/null 2>&1; then
  uv venv "$VENV_DIR"
  uv pip install --python "${VENV_DIR}/bin/python" -e "${SCRIPT_DIR}[dev]"
else
  python3 -m venv "$VENV_DIR"
  "${VENV_DIR}/bin/python" -m pip install --upgrade pip
  "${VENV_DIR}/bin/python" -m pip install -e "${SCRIPT_DIR}[dev]"
fi

echo "Release script virtualenv ready at ${VENV_DIR}"
