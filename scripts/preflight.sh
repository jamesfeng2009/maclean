#!/usr/bin/env bash
# =============================================================================
# 本地质量门禁（替代远端 macOS CI）
#
# 2026-11-13：GitHub Actions 额度按 2000 分钟/月计、macOS runner 10 倍计费，
# 而本机就是 macOS —— 远端再跑一遍 fmt/clippy/test 只是白烧额度。
# 这台机器上跑同一套命令即可，结果等价（差异只有"干净检出 vs 本地工作区"，
# 所以本脚本会先检查 git 工作区是否有未提交改动并提醒）。
#
# 2026-12-08（T-002）：补一步 Windows 交叉 check。本机是 macOS，跑不了 Windows
# 原生测试，但 `cargo xwin check --all-targets` 能把 `#[cfg(windows)]` 分支（含
# #[cfg(test)] 里的）全编一遍 —— 那正是历史上藏了 13 个错误的地方。这样本机一条
# 命令同时覆盖 macOS 门禁 + Windows 编译面，GitHub 上只剩"真跑 Windows 测试"。
#
# 用法：
#   ./scripts/preflight.sh              # fmt + clippy + 全量测试 + Windows 交叉 check
#   ./scripts/preflight.sh --fast       # 跳过测试（只跑 fmt + clippy + Windows check）
#   ./scripts/preflight.sh --no-windows # 跳过 Windows 交叉 check（没装 cargo-xwin 时）
#
# 发版前必须通过。远端仍保留 Linux 原生编译/测试（本机跑不了）。
# =============================================================================
set -euo pipefail
cd "$(dirname "$0")/.."

FAST=0
WINDOWS=1
for a in "$@"; do
  case "$a" in
    --fast) FAST=1 ;;
    --no-windows) WINDOWS=0 ;;
    *) echo "未知参数: $a" >&2; exit 2 ;;
  esac
done

step() { printf '\n\033[1m▶ %s\033[0m\n' "$1"; }

if [ -n "$(git status --porcelain)" ]; then
  echo "⚠ 工作区有未提交改动：本地门禁跑的不是将要发布的那个提交。"
  git status --short | head -10
fi

step "CI 配置门禁（不得自动触发 macOS runner）"
./scripts/check-no-macos-runner.sh

step "cargo fmt --check"
cargo fmt --all -- --check

step "cargo clippy --workspace --all-targets -D warnings"
cargo clippy --workspace --all-targets -- -D warnings

if [ "$FAST" -eq 0 ]; then
  step "cargo test --workspace"
  cargo test --workspace
fi

if [ "$WINDOWS" -eq 1 ]; then
  # 只 check 不跑：Windows 原生测试只能在 Windows 上跑（见 scripts/check-windows.sh）。
  step "Windows 交叉 check（cargo xwin --workspace --all-targets）"
  ./scripts/check-windows.sh
fi

printf '\n\033[32m✓ preflight 通过（CI 配置门禁 + macOS 门禁 + Windows 编译面）\033[0m\n'
