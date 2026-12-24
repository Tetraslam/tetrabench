#!/bin/sh
set -eu
workspace="${TB_WORKSPACE:-$PWD}"
mkdir -p "$workspace/bin"
install -m 755 "$(dirname "$0")/bin/qdaemon" "$(dirname "$0")/bin/qctl" "$workspace/bin/"
