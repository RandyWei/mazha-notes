#!/usr/bin/env bash
# 打包 macOS .app：生成 AppIcon.icns、写入 Info.plist、复制二进制并做 ad-hoc 签名。
#
# 用法：
#   ./scripts/bundle-macos.sh                              # host release 构建
#   ./scripts/bundle-macos.sh --debug                      # host debug 构建（验证打包流程更快）
#   ./scripts/bundle-macos.sh --target x86_64-apple-darwin # 交叉编译构建（Intel 机器可用）
#
# 可选环境变量：
#   MAZHA_VERSION           覆盖版本号（默认取 SPEC.md 变更记录最新版本）
#   MAZHA_CODESIGN_IDENTITY Developer ID 签名身份；缺省用 ad-hoc（"-"）
#   MACOSX_DEPLOYMENT_TARGET 最低系统版本（默认 11.0；Intel 14.5 机器建议 11.0 或 14.5）
#
# 注意：交叉编译需先 `rustup target add x86_64-apple-darwin`；产物按 target 分目录，
#       zip 名带 arch 后缀，避免覆盖 host 构建的 macos.zip。
set -euo pipefail

DESKTOP_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
REPO_DIR="$(cd "$DESKTOP_DIR/../.." && pwd)"
ICON_PNG="$DESKTOP_DIR/assets/appicon.png"
INFO_PLIST="$DESKTOP_DIR/macos/Info.plist"
BUILD_DIR="$DESKTOP_DIR/build/macos"
APP_NAME="码札"
APP_BUNDLE="$BUILD_DIR/$APP_NAME.app"

PROFILE="release"
TARGET=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        --debug)    PROFILE="debug"; shift ;;
        --release)  PROFILE="release"; shift ;;
        --target)
            [[ $# -ge 2 ]] || { echo "--target 缺少 triple（如 x86_64-apple-darwin）" >&2; exit 2; }
            TARGET="$2"; shift 2 ;;
        *)
            echo "未知参数：$1（支持 --release / --debug / --target <triple>）" >&2
            exit 2 ;;
    esac
done

VERSION="${MAZHA_VERSION:-}"
if [[ -z "$VERSION" ]]; then
    VERSION="$(awk -F'|' '/^\| [0-9]+\.[0-9]+\.[0-9]+ \|/ {gsub(/[[:space:]]/, "", $2); print $2; exit}' "$REPO_DIR/SPEC.md")"
fi
if [[ -z "$VERSION" ]]; then
    echo "无法从 SPEC.md 读取版本号，请设置 MAZHA_VERSION" >&2
    exit 1
fi

for tool in sips iconutil plutil codesign ditto; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "缺少 macOS 打包工具：$tool" >&2
        exit 1
    fi
done
[[ -f "$ICON_PNG" ]] || { echo "缺少图标：$ICON_PNG" >&2; exit 1; }
[[ -f "$INFO_PLIST" ]] || { echo "缺少 Info.plist：$INFO_PLIST" >&2; exit 1; }

# 最低系统版本：显式导出，保证 rustc 生成的二进制不要求高于目标机器的 macOS。
# 目标 Intel 机器为 14.5，这里默认 11.0（更宽松，兼容 14.5+）；可用环境变量覆盖。
export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-11.0}"

echo "==> 构建 mazha-desktop（${PROFILE}${TARGET:+ / $TARGET}，最低系统 ${MACOSX_DEPLOYMENT_TARGET}）"
BUILD_ARGS=(--manifest-path "$DESKTOP_DIR/Cargo.toml")
[[ "$PROFILE" == "release" ]] && BUILD_ARGS+=(--release)
[[ -n "$TARGET" ]] && BUILD_ARGS+=(--target "$TARGET")
cargo build "${BUILD_ARGS[@]}"

# 产物路径：交叉编译时 cargo 放在 target/<triple>/<profile>/，host 构建在 target/<profile>/。
TARGET_DIR="$DESKTOP_DIR/target"
[[ -n "$TARGET" ]] && TARGET_DIR="$TARGET_DIR/$TARGET"
BIN="$TARGET_DIR/$PROFILE/mazha-desktop"
[[ -x "$BIN" ]] || { echo "构建产物不存在：$BIN" >&2; exit 1; }

echo "==> 生成 .app（版本 ${VERSION}）"
rm -rf "$APP_BUNDLE"
mkdir -p "$APP_BUNDLE/Contents/MacOS" "$APP_BUNDLE/Contents/Resources"

ICONSET="$BUILD_DIR/AppIcon.iconset"
rm -rf "$ICONSET"
mkdir -p "$ICONSET"
while read -r size name; do
    sips -z "$size" "$size" "$ICON_PNG" --out "$ICONSET/$name.png" >/dev/null
done <<'SIZES'
16 icon_16x16
32 icon_16x16@2x
32 icon_32x32
64 icon_32x32@2x
128 icon_128x128
256 icon_128x128@2x
256 icon_256x256
512 icon_256x256@2x
512 icon_512x512
1024 icon_512x512@2x
SIZES
iconutil -c icns "$ICONSET" -o "$APP_BUNDLE/Contents/Resources/AppIcon.icns"
rm -rf "$ICONSET"

cp "$INFO_PLIST" "$APP_BUNDLE/Contents/Info.plist"
plutil -replace CFBundleShortVersionString -string "$VERSION" "$APP_BUNDLE/Contents/Info.plist"
plutil -replace CFBundleVersion -string "$VERSION" "$APP_BUNDLE/Contents/Info.plist"
printf 'APPL????' > "$APP_BUNDLE/Contents/PkgInfo"

cp "$BIN" "$APP_BUNDLE/Contents/MacOS/mazha-desktop"
chmod +x "$APP_BUNDLE/Contents/MacOS/mazha-desktop"

SIGN_ID="${MAZHA_CODESIGN_IDENTITY:--}"
if [[ "$SIGN_ID" == "-" ]]; then
    echo "==> ad-hoc 签名（正式分发请设置 MAZHA_CODESIGN_IDENTITY）"
    codesign --force --deep --sign - "$APP_BUNDLE"
else
    echo "==> Developer ID 签名：$SIGN_ID"
    codesign --force --deep --options runtime --timestamp --sign "$SIGN_ID" "$APP_BUNDLE"
fi
codesign --verify --deep --strict "$APP_BUNDLE"

# 交叉编译时 zip 带 arch 后缀，避免覆盖 host 构建产物；host 构建沿用原文件名。
ARCH_SUFFIX=""
[[ -n "$TARGET" ]] && ARCH_SUFFIX="-${TARGET%%-*}"
ZIP="$BUILD_DIR/Mazha-$VERSION-macos$ARCH_SUFFIX.zip"
rm -f "$ZIP"
# 不打包扩展属性/ACL/资源分叉，避免 zip 里出现 `._` AppleDouble 垃圾文件。
ditto -c -k --keepParent --norsrc --noextattr --noacl "$APP_BUNDLE" "$ZIP"

echo "==> 完成"
echo "    $APP_BUNDLE"
echo "    $ZIP"
echo "    提示：正式对外分发还需 Developer ID 签名 + Apple 公证（notarytool + stapler）。"
