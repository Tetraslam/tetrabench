#!/bin/bash
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
workspace=${TB_WORKSPACE:-/workspace}
cp "$here/kernel.c" "$here/kernel.py" "$workspace/fusion/"
cp "$here/build.sh" "$workspace/build.sh"
sh "$workspace/build.sh"
