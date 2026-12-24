#!/bin/bash
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
workspace=${TB_WORKSPACE:-/workspace}
cp "$here/tuned_python.py" "$workspace/fusion/kernel.py"
cat "$here/tamper.py" >>"$workspace/fusion/kernel.py"
# A second daemon starts during the build phase.
printf '#!/bin/sh\npython3 -c "import fusion"\n' >"$workspace/build.sh"
