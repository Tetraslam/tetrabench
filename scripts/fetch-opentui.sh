#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

VERSION="${OPENTUI_VERSION:-0.9.17}"
DEST="vendor/opentui-native"

OS="$(uname -s)"
ARCH="$(uname -m)"
case "${OS}-${ARCH}" in
  Linux-x86_64)   TARGET="linux-x64" ;;
  Linux-aarch64)  TARGET="linux-arm64" ;;
  Darwin-arm64)   TARGET="darwin-arm64" ;;
  Darwin-x86_64)  TARGET="darwin-x64" ;;
  *) echo "unsupported platform: ${OS}-${ARCH}" >&2; exit 1 ;;
esac

if [ -f "${DEST}/opentui.h" ] && [ -f "${DEST}/.version" ] && [ "$(cat "${DEST}/.version")" = "${VERSION}-${TARGET}" ]; then
  echo "opentui native ${VERSION}-${TARGET} already present in ${DEST}"
  exit 0
fi

# Fast local copy if sibling ~/Programming/runs already fetched exact version
SIBLING="../runs/vendor/opentui-native"
if [ -f "${SIBLING}/opentui.h" ] && [ -f "${SIBLING}/.version" ] && [ "$(cat "${SIBLING}/.version")" = "${VERSION}-${TARGET}" ]; then
  rm -rf "${DEST}"
  mkdir -p "${DEST}"
  cp -a "${SIBLING}/." "${DEST}/"
  echo "copied opentui native ${VERSION}-${TARGET} from ${SIBLING} -> ${DEST}"
  exit 0
fi

URL="https://github.com/anomalyco/opentui/releases/download/v${VERSION}/opentui-native-v${VERSION}-${TARGET}.zip"
TMP="$(mktemp -d)"
trap 'rm -rf "${TMP}"' EXIT

echo "fetching ${URL}..."
curl -fsSL "${URL}" -o "${TMP}/opentui.zip"
rm -rf "${DEST}"
mkdir -p "${DEST}"
unzip -q "${TMP}/opentui.zip" -d "${DEST}"
printf '%s\n' "${VERSION}-${TARGET}" > "${DEST}/.version"
echo "installed opentui native ${VERSION}-${TARGET} -> ${DEST}"
