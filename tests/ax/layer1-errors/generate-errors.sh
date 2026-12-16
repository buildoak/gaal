#!/usr/bin/env bash
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
exec "${AX_PYTHON:-python3}" -I -B "$here/../runner.py" generate "$@"
