#!/usr/bin/env bash
# Argus Agent 交叉编译：从 agent/ 构建 5 个平台的二进制到 dist/，
# 每个二进制附一个 SHA-256 校验文件（.sha256）。
#   linux/amd64、linux/arm64、windows/amd64、darwin/amd64、darwin/arm64
# 用法：./scripts/release-agent.sh [版本号]，版本号默认读根目录 VERSION。
# 产物供发版时传到 GitHub Releases v<版本号>，install.sh / install.ps1
# 下载时按 <产物名>.sha256 校验。dist/ 已进 .gitignore，不进仓库。
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

command -v go >/dev/null || { echo "错误：未找到 go，请先安装 Go（agent/go.mod 要求 go >= 1.26）。" >&2; exit 1; }

VERSION="${1:-$(cat VERSION)}"
VERSION="${VERSION#v}"
DIST="$ROOT/dist"
mkdir -p "$DIST"

build_one() {
    local goos="$1" goarch="$2" out="$3"
    echo "构建 $out ($goos/$goarch) ..."
    (cd agent && CGO_ENABLED=0 GOOS="$goos" GOARCH="$goarch" \
        go build -trimpath -ldflags "-s -w" -o "$DIST/$out" .)
    (cd "$DIST" && sha256sum "$out" > "$out.sha256")
}

build_one linux   amd64  "argus-agent-linux-amd64"
build_one linux   arm64  "argus-agent-linux-arm64"
build_one windows amd64  "argus-agent-windows-amd64.exe"
build_one darwin  amd64  "argus-agent-darwin-amd64"
build_one darwin  arm64  "argus-agent-darwin-arm64"

echo "完成：v$VERSION，产物在 $DIST："
ls -l "$DIST"
