#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN_DIR="${HOME}/.local/bin"
SERVICE_DIR="${XDG_CONFIG_HOME:-${HOME}/.config}/systemd/user"
SKILL_DIR="${HOME}/.agents/skills"

BUILD_RELEASE=1
INCLUDE_APP=1
START_SERVICE=1
INSTALL_SKILL=0

usage() {
  cat <<'EOF'
Usage: scripts/install.sh [OPTIONS]

Build and install tetrabench release binaries (tb, tetrabench, tbd, tb-app),
install systemd/tbd.service, and optionally symlink skill/tetrabench.

Options:
  --bin-dir DIR       Install binaries into DIR (default: ~/.local/bin)
  --service-dir DIR   Install tbd.service into DIR (default: ~/.config/systemd/user)
  --skill-dir DIR     Symlink skill into DIR/tetrabench (default: ~/.agents/skills)
  --no-service        Install tbd.service unit file without enabling or starting it
  --skill             Symlink skill/tetrabench into ~/.agents/skills/tetrabench
  --with-skill        Alias for --skill
  --no-skill          Do not symlink skill/tetrabench (default)
  --no-app            Skip building and installing tb-app (headless installs)
  --no-build          Skip cargo build and install existing target/release binaries
  -h, --help          Show this help message
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --bin-dir)
      [ "$#" -ge 2 ] || { echo "error: --bin-dir requires a path" >&2; exit 2; }
      BIN_DIR="$2"
      shift 2
      ;;
    --service-dir)
      [ "$#" -ge 2 ] || { echo "error: --service-dir requires a path" >&2; exit 2; }
      SERVICE_DIR="$2"
      shift 2
      ;;
    --skill-dir)
      [ "$#" -ge 2 ] || { echo "error: --skill-dir requires a path" >&2; exit 2; }
      SKILL_DIR="$2"
      shift 2
      ;;
    --no-service)
      START_SERVICE=0
      shift
      ;;
    --skill|--with-skill)
      INSTALL_SKILL=1
      shift
      ;;
    --no-skill)
      INSTALL_SKILL=0
      shift
      ;;
    --no-app)
      INCLUDE_APP=0
      shift
      ;;
    --no-build)
      BUILD_RELEASE=0
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

BINS=(tb tetrabench tbd)
if [ "${INCLUDE_APP}" -eq 1 ]; then
  BINS+=(tb-app)
fi

if [ "${BUILD_RELEASE}" -eq 1 ]; then
  echo "ensuring opentui native library..."
  "${REPO_ROOT}/scripts/fetch-opentui.sh"

  BUILD_ARGS=(build --release)
  for bin in "${BINS[@]}"; do
    BUILD_ARGS+=(--bin "${bin}")
  done
  echo "building release binaries: ${BINS[*]}"
  (cd "${REPO_ROOT}" && cargo "${BUILD_ARGS[@]}")
fi

mkdir -p "${BIN_DIR}"
for bin in "${BINS[@]}"; do
  SRC="${REPO_ROOT}/target/release/${bin}"
  if [ ! -x "${SRC}" ]; then
    echo "error: missing built binary: ${SRC}" >&2
    exit 1
  fi
  # Atomic swap avoids ETXTBSY when tbd or tb-app is already running.
  TMP_DST="${BIN_DIR}/.${bin}.tmp.$$"
  install -m 755 "${SRC}" "${TMP_DST}"
  mv -f "${TMP_DST}" "${BIN_DIR}/${bin}"
  echo "installed ${BIN_DIR}/${bin}"
done

# Install systemd user unit (with ExecStart pointing at BIN_DIR if customized).
UNIT_SRC="${REPO_ROOT}/systemd/tbd.service"
UNIT_DST="${SERVICE_DIR}/tbd.service"
mkdir -p "${SERVICE_DIR}"
if [ "${BIN_DIR}" = "${HOME}/.local/bin" ]; then
  install -m 644 "${UNIT_SRC}" "${UNIT_DST}"
else
  ESCAPED_BIN_DIR="$(printf '%s' "${BIN_DIR}" | sed 's/[&|\\]/\\&/g')"
  sed "s|^ExecStart=.*|ExecStart=${ESCAPED_BIN_DIR}/tbd|" "${UNIT_SRC}" > "${UNIT_DST}.tmp.$$"
  chmod 644 "${UNIT_DST}.tmp.$$"
  mv -f "${UNIT_DST}.tmp.$$" "${UNIT_DST}"
fi
echo "installed ${UNIT_DST}"

if [ "${START_SERVICE}" -eq 1 ]; then
  if command -v systemctl >/dev/null 2>&1 && systemctl --user show-environment >/dev/null 2>&1; then
    systemctl --user daemon-reload
    systemctl --user enable tbd.service
    if systemctl --user is-active --quiet tbd.service; then
      systemctl --user restart tbd.service
      echo "restarted tbd.service"
    else
      systemctl --user start tbd.service
      echo "enabled and started tbd.service"
    fi
  else
    echo "note: systemd user session unavailable; unit installed at ${UNIT_DST} but not started"
  fi
else
  echo "skipped starting tbd.service (--no-service). To enable later:"
  echo "  systemctl --user daemon-reload && systemctl --user enable --now tbd.service"
fi

if [ "${INSTALL_SKILL}" -eq 1 ]; then
  SKILL_SRC="${REPO_ROOT}/skill/tetrabench"
  SKILL_DST="${SKILL_DIR}/tetrabench"
  mkdir -p "${SKILL_DIR}"
  if [ -e "${SKILL_DST}" ] && [ ! -L "${SKILL_DST}" ]; then
    echo "error: ${SKILL_DST} exists and is not a symlink; refusing to overwrite" >&2
    exit 1
  fi
  ln -sfn "${SKILL_SRC}" "${SKILL_DST}"
  echo "linked skill ${SKILL_DST} -> ${SKILL_SRC}"
else
  echo "tip: pass --skill to symlink ${REPO_ROOT}/skill/tetrabench -> ${SKILL_DIR}/tetrabench"
fi
