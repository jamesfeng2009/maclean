#!/usr/bin/env bash
# 在 macOS / Linux 上一条命令完成 Windows 编译检查（T-002）。
#
# 为什么不是裸 `cargo check --target x86_64-pc-windows-msvc`：
# workspace 里有 `ureq → rustls → ring`，ring 的 build script 要编译 C，
# 而 macOS 上没有 MSVC 头文件（`fatal error: 'assert.h' file not found`），
# 只 check `maclean-core`（纯 Rust）能过，check CLI 必挂在 ring 上。
# `cargo xwin` 会拉一份 xwin 的 MSVC CRT/SDK 头文件，让 check 能过。
#
# 用法：
#   ./scripts/check-windows.sh              # workspace + all-targets（含 #[cfg(test)] 分支）
#   ./scripts/check-windows.sh --no-tests   # 只 check 库，跳过测试目标（更快）
#
# 首次使用前：cargo install cargo-xwin --locked

set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

TARGET="x86_64-pc-windows-msvc"
ARGS=(check --target "$TARGET")
if [ "${1:-}" != "--no-tests" ]; then
  # --all-targets 必须带：否则 #[cfg(test)] 里的 Windows 分支不会被编译，
  # 历史上正是漏了这个参数让 13 个 Windows 编译错误躺了很久。
  ARGS+=(--workspace --all-targets)
else
  ARGS+=(-p maclean-core -p maclean-types)
fi

if cargo xwin --version >/dev/null 2>&1; then
  echo "== cargo xwin ${ARGS[*]} =="
  exec cargo xwin "${ARGS[@]}"
fi

echo "未安装 cargo-xwin，退化为纯 Rust crate 的裸 cargo check。" >&2
echo "  装一次即可全量：cargo install cargo-xwin --locked" >&2
echo "  （CLI 侧依赖 ring 的 C 代码，没有 MSVC 头文件时无法交叉 check）" >&2
exec cargo check --target "$TARGET" -p maclean-core -p maclean-types