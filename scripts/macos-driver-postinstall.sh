#!/bin/bash
set -euo pipefail

# 返回成功表示需要升级；供打包回归测试调用，不修改任何设备或文件。
driver_needs_update() {
  local bundled="$1" installed="$2"
  ! /usr/bin/cmp -s "$bundled/Contents/MacOS/translatorAudio" "$installed/Contents/MacOS/translatorAudio" ||
    ! /usr/bin/cmp -s "$bundled/Contents/Info.plist" "$installed/Contents/Info.plist"
}
if [[ "${1:-}" == "--needs-update" ]]; then
  driver_needs_update "$2" "$3"
  exit $?
fi

BUNDLED_ROOT="/private/tmp/__BUNDLE_ID__"
INSTALLED_DRIVER="/Library/Audio/Plug-Ins/HAL/translatorAudio.driver"
cleanup() {
  local status=$?
  /bin/rm -rf "$BUNDLED_ROOT"
  exit "$status"
}
trap cleanup EXIT

STAGING_ROOT=$(/usr/bin/mktemp -d "$BUNDLED_ROOT/staging.XXXXXX")
/usr/bin/ditto -x -k "$BUNDLED_ROOT/translatorAudio.driver.zip" "$STAGING_ROOT"
SOURCE_DRIVER="$STAGING_ROOT/translatorAudio.driver"
/usr/bin/codesign --verify --deep --strict "$SOURCE_DRIVER"
if [[ "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$SOURCE_DRIVER/Contents/Info.plist")" != "com.tuokentech.audio.translatorAudio" ]]; then
  echo "驱动包标识不匹配" >&2
  exit 1
fi
if [[ "$(/usr/libexec/PlistBuddy -c 'Print :TranslatorAudioSharedMemoryVersion' "$SOURCE_DRIVER/Contents/Info.plist")" != "5" ]]; then
  echo "驱动包必须使用共享内存协议 v5" >&2
  exit 1
fi

if ! driver_needs_update "$SOURCE_DRIVER" "$INSTALLED_DRIVER"; then
  echo "驱动内容一致，跳过刷新"
  exit 0
fi

/bin/mkdir -p "/Library/Audio/Plug-Ins/HAL"
/usr/sbin/chown -R root:wheel "$SOURCE_DRIVER"
/bin/chmod -R go-w "$SOURCE_DRIVER"
/usr/bin/xattr -cr "$SOURCE_DRIVER"
# 新驱动校验完成后直接替换，不创建旧驱动备份。
/bin/rm -rf "$INSTALLED_DRIVER"
/bin/mv "$SOURCE_DRIVER" "$INSTALLED_DRIVER"
/usr/bin/codesign --verify --deep --strict "$INSTALLED_DRIVER"
# 只有实际升级后才刷新 CoreAudio；未运行时无需启动它。
if /usr/bin/pgrep -x coreaudiod >/dev/null; then
  /usr/bin/killall coreaudiod
fi
echo "已更新虚拟音频驱动（共享内存协议 v5）"
