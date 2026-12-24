#!/usr/bin/env bash
set -euo pipefail
here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
cp -- "$here/router.c" "${TB_WORKSPACE:-/workspace}/router.c"
