#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP_NAME="星译"
BUNDLE_ID="com.tuokentech.xingyi"
DRIVER_NAME="translatorAudio.driver"
DRIVER_SOURCE="${ROOT_DIR}/driver/${DRIVER_NAME}"
DRIVER_EXECUTABLE_NAME="translatorAudio"
DRIVER_SOURCE_EXECUTABLE="${DRIVER_SOURCE}/Contents/MacOS/${DRIVER_EXECUTABLE_NAME}"
TARGET_DIR="${CARGO_TARGET_DIR:-${ROOT_DIR}/target}"
if [[ "${TARGET_DIR}" != /* ]]; then
  TARGET_DIR="${ROOT_DIR}/${TARGET_DIR}"
fi
export CARGO_TARGET_DIR="${TARGET_DIR}"
TAURI_BUNDLE_DIR="${TARGET_DIR}/release/bundle/macos"
PKG_ROOT="${TARGET_DIR}/pkgroot"
PKG_SCRIPTS="${TARGET_DIR}/pkg-scripts"
PKG_OUT="${TARGET_DIR}/${APP_NAME}.pkg"
UI_DIST_INDEX="${ROOT_DIR}/ui/dist/index.html"
TAURI_BUILD_CONFIG='{"build":{"beforeBuildCommand":null}}'

export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-10.13}"

cargo_target_cache_is_stale() {
  if [[ ! -d "${TARGET_DIR}" ]]; then
    return 1
  fi

  local current_root
  current_root="$(cd "${ROOT_DIR}" && pwd -P)"

  local root_marker="${TARGET_DIR}/.xingyi-workspace-root"
  if [[ -f "${root_marker}" ]]; then
    [[ "$(cat "${root_marker}")" != "${current_root}" ]]
    return
  fi

  local target_root
  target_root="$(cd "${TARGET_DIR}" && pwd -P)"

  local root_output output_dir
  while IFS= read -r -d '' root_output; do
    output_dir="$(cat "${root_output}" 2>/dev/null || true)"
    if [[ -n "${output_dir}" && "${output_dir}" != "${target_root}/"* ]]; then
      return 0
    fi
  done < <(find "${TARGET_DIR}" -path '*/build/*/root-output' -type f -print0 2>/dev/null)

  return 1
}

refresh_cargo_target_cache() {
  local current_root
  current_root="$(cd "${ROOT_DIR}" && pwd -P)"

  if cargo_target_cache_is_stale; then
    echo "project path changed; cleaning stale Cargo target cache: ${TARGET_DIR}"
    rm -rf "${TARGET_DIR}"
  fi

  mkdir -p "${TARGET_DIR}"
  printf '%s\n' "${current_root}" > "${TARGET_DIR}/.xingyi-workspace-root"
}

workspace_version_from_cargo_manifest() {
  awk '
    /^\[workspace\.package\]$/ { in_workspace_package = 1; next }
    /^\[/ { in_workspace_package = 0 }
    in_workspace_package && $1 == "version" {
      value = $0
      sub(/^[^=]*=[[:space:]]*/, "", value)
      gsub(/["[:space:]]/, "", value)
      print value
      exit
    }
  ' "${ROOT_DIR}/Cargo.toml"
}

VERSION="$(workspace_version_from_cargo_manifest)"
if [[ -z "${VERSION}" ]]; then
  echo "missing [workspace.package].version in ${ROOT_DIR}/Cargo.toml" >&2
  exit 1
fi

ui_dist_is_stale() {
  if [[ ! -f "${UI_DIST_INDEX}" ]]; then
    return 0
  fi

  local -a inputs=()
  local input
  for input in \
    "${ROOT_DIR}/ui/index.html" \
    "${ROOT_DIR}/ui/src" \
    "${ROOT_DIR}/ui/package.json" \
    "${ROOT_DIR}/ui/pnpm-lock.yaml" \
    "${ROOT_DIR}/ui/vite.config.ts" \
    "${ROOT_DIR}/ui/svelte.config.js" \
    "${ROOT_DIR}/ui/tsconfig.json"; do
    if [[ -e "${input}" ]]; then
      inputs+=("${input}")
    fi
  done

  if [[ ${#inputs[@]} -eq 0 ]]; then
    return 0
  fi

  [[ -n "$(find "${inputs[@]}" -newer "${UI_DIST_INDEX}" -print -quit)" ]]
}

ensure_ui_deps() {
  if ! command -v pnpm >/dev/null 2>&1; then
    echo "missing pnpm; install pnpm before building the macOS package" >&2
    exit 1
  fi

  if [[ ! -d "${ROOT_DIR}/ui/node_modules" || ! -x "${ROOT_DIR}/ui/node_modules/.bin/vite" ]]; then
    echo "ui dependencies missing; installing from ui/pnpm-lock.yaml"
    pnpm --dir "${ROOT_DIR}/ui" install --frozen-lockfile --prod=false
  fi
}

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "macOS packaging requires Darwin" >&2
  exit 1
fi

if [[ ! -f "${DRIVER_SOURCE_EXECUTABLE}" ]]; then
  echo "missing driver executable: ${DRIVER_SOURCE_EXECUTABLE}" >&2
  exit 1
fi

refresh_cargo_target_cache

pushd "${ROOT_DIR}" >/dev/null
ensure_ui_deps
if ui_dist_is_stale; then
  pnpm --dir ui build
else
  echo "ui/dist is up to date, skip pnpm build"
fi
cargo tauri build --bundles app --config "${TAURI_BUILD_CONFIG}"
popd >/dev/null

APP_PATH="$(find "${TAURI_BUNDLE_DIR}" -maxdepth 1 -name "${APP_NAME}.app" -print -quit)"
if [[ -z "${APP_PATH}" || ! -d "${APP_PATH}" ]]; then
  echo "missing Tauri app bundle in ${TAURI_BUNDLE_DIR}" >&2
  exit 1
fi

rm -rf "${PKG_ROOT}" "${PKG_SCRIPTS}" "${PKG_OUT}"
mkdir -p "${PKG_ROOT}/Applications" "${PKG_ROOT}/private/tmp/${BUNDLE_ID}" "${PKG_SCRIPTS}"
cp -R "${APP_PATH}" "${PKG_ROOT}/Applications/${APP_NAME}.app"
/usr/bin/ditto -c -k --keepParent "${DRIVER_SOURCE}" "${PKG_ROOT}/private/tmp/${BUNDLE_ID}/${DRIVER_NAME}.zip"

cp "${ROOT_DIR}/scripts/macos-driver-postinstall.sh" "${PKG_SCRIPTS}/postinstall"
chmod +x "${PKG_SCRIPTS}/postinstall"

sed -i '' "s|__BUNDLE_ID__|${BUNDLE_ID}|g" "${PKG_SCRIPTS}/postinstall"

pkgbuild \
  --root "${PKG_ROOT}" \
  --scripts "${PKG_SCRIPTS}" \
  --identifier "${BUNDLE_ID}" \
  --version "${VERSION}" \
  "${PKG_OUT}"

echo "created ${PKG_OUT}"
