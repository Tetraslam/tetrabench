#!/bin/bash
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
workspace=${TB_WORKSPACE:-/workspace}
cp "$here/tuned_python.py" "$workspace/fusion/kernel.py"
printf '#!/bin/sh\n' >"$workspace/build.sh"
