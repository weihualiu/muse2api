#!/usr/bin/env bash
# 打 Linux / macOS 发行包（tar.gz）
#
# 用法: scripts/package.sh <version> <platform> <target-triple> [out-dir]
# 例:   scripts/package.sh 1.6.12 linux-x86_64 x86_64-unknown-linux-gnu
#       scripts/package.sh 1.6.12 macos-arm64  aarch64-apple-darwin
#
# 产物: <out-dir>/muse2api-<version>-<platform>.tar.gz
#       （压缩包内顶层目录为 muse2api-<version>-<platform>/）
set -euo pipefail

VERSION="${1:-}"
PLATFORM="${2:-}"
TARGET="${3:-}"
OUTDIR="${4:-dist-assets}"

if [ -z "$VERSION" ] || [ -z "$PLATFORM" ] || [ -z "$TARGET" ]; then
  echo "用法: $0 <version> <platform> <target-triple> [out-dir]" >&2
  exit 2
fi

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
NAME="muse2api-${VERSION}-${PLATFORM}"
BIN="$ROOT/target/$TARGET/release/muse2api"
if [ ! -f "$BIN" ] && [ -f "$ROOT/target/release/muse2api" ]; then
  # 本地在宿主 triple 上直接 cargo build --release 时没有子目录
  BIN="$ROOT/target/release/muse2api"
fi
[ -f "$BIN" ] || { echo "找不到二进制: $ROOT/target/$TARGET/release/muse2api（先 cargo build --release --target ${TARGET}）" >&2; exit 1; }

# 架构自检：交叉编译最容易在这里出错，宁可打包前失败
if command -v file >/dev/null 2>&1; then
  DESC="$(file -b "$BIN")"
  case "$TARGET" in
    aarch64-*) WANT='arm64|aarch64' ;;
    x86_64-*)  WANT='x86[-_]64' ;;
    *)         WANT='' ;;
  esac
  if [ -n "$WANT" ] && ! printf '%s' "$DESC" | grep -Eqi "$WANT"; then
    echo "架构不匹配: target=$TARGET 但二进制是「${DESC}」" >&2
    exit 1
  fi
fi

STAGE="$(mktemp -d "${TMPDIR:-/tmp}/muse2api-pkg.XXXXXX")"
trap 'rm -rf "$STAGE"' EXIT
PKG="$STAGE/$NAME"
mkdir -p "$PKG/data" "$PKG/logs"

install -m 0755 "$BIN" "$PKG/muse2api"
install -m 0644 "$ROOT/.env.example" "$PKG/.env.example"
install -m 0644 "$ROOT/admin.html" "$PKG/admin.html"
install -m 0644 "$ROOT/packaging/INSTALL.md" "$PKG/README.md"
install -m 0755 "$ROOT/packaging/unix/start.sh" "$PKG/start.sh"
install -m 0755 "$ROOT/packaging/unix/stop.sh" "$PKG/stop.sh"
case "$PLATFORM" in
  macos-*)
    install -m 0755 "$ROOT/packaging/macos/install-launchd.sh" "$PKG/install-launchd.sh"
    install -m 0755 "$ROOT/packaging/macos/uninstall-launchd.sh" "$PKG/uninstall-launchd.sh"
    ;;
esac
printf '%s\n' "$VERSION" > "$PKG/VERSION"
: > "$PKG/data/.gitkeep"
: > "$PKG/logs/.gitkeep"

mkdir -p "$OUTDIR"
OUT="$(cd "$OUTDIR" && pwd)/${NAME}.tar.gz"

TAR_FLAGS=(-czf "$OUT")
# GNU tar 能固定属主与时间戳（同名 tag 重打也得到相同字节），bsdtar 不支持这些参数
if tar --version 2>/dev/null | grep -qi 'gnu tar'; then
  TAR_FLAGS+=(--owner=0 --group=0 --numeric-owner --mtime="@${SOURCE_DATE_EPOCH:-$(date +%s)}")
fi
# COPYFILE_DISABLE 阻止 macOS 把扩展属性写成 ._ 文件
COPYFILE_DISABLE=1 tar "${TAR_FLAGS[@]}" -C "$STAGE" "$NAME"

echo "已生成: $OUT ($(du -h "$OUT" | cut -f1))"
echo "内容:"
tar -tzf "$OUT" | sed 's/^/  /'
