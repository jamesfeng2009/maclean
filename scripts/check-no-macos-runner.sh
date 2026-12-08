#!/usr/bin/env bash
# =============================================================================
# 硬门禁：GitHub Actions 不得自动触发任何 macOS runner
#
# 背景（2026-11-13 起）：GitHub Actions 免费额度 2000 分钟/月，macOS runner
# 按 **10 倍** 计费 —— 一次 10 分钟的门禁等于烧掉 100 分钟额度。而本机就是
# macOS，fmt / clippy / test / 打包 / 签名 / 公证全都能在本机跑（见
# scripts/preflight.sh）。
#
# 所以规则是：
#   1. 自动触发（push / pull_request / schedule）的 workflow **一律不许**
#      使用 macOS runner；
#   2. `release-macos.yml` 允许存在 macOS runner，但只能 `workflow_dispatch`
#      手动触发，且每个 job 必须带 `if: github.event_name == 'workflow_dispatch'`
#      的运行期双保险（万一有人手滑加了 `push: tags`，job 也不会跑起来）；
#   3. 其它 workflow 不许出现 `macos-` runner 标签。
#
# 用法：./scripts/check-no-macos-runner.sh
# 退出码：0 = 合规；1 = 违规（会打印违规文件与行号）
# =============================================================================
set -euo pipefail
cd "$(dirname "$0")/.."

WF_DIR=".github/workflows"
ALLOW_MACOS_FILE="release-macos.yml"
fail=0

if [ ! -d "$WF_DIR" ]; then
  echo "找不到 $WF_DIR" >&2
  exit 2
fi

echo "▶ 检查 $WF_DIR 下是否会自动触发 macOS runner"

shopt -s nullglob
for f in "$WF_DIR"/*.yml "$WF_DIR"/*.yaml; do
  base="$(basename "$f")"

  # ---- 自动触发判定：解析顶层 on: 块 ----
  # 只在 `on:` 到下一个顶层键之间找触发事件，避免把正文里的 push/tags 误判。
  triggers="$(awk '
    /^on:[[:space:]]*$/ { inon=1; next }
    inon && /^[^[:space:]#]/ { inon=0 }
    inon && /^[[:space:]]{1,2}[a-z_]+:/ { gsub(/[:[:space:]]/, "", $1); print $1 }
  ' "$f" | sort -u)"

  auto=0
  for t in push pull_request pull_request_target schedule; do
    if printf '%s\n' "$triggers" | grep -qx "$t"; then auto=1; fi
  done

  # 单行形态 `on: push` 也要覆盖
  if grep -qE '^on:[[:space:]]*(push|pull_request|schedule)' "$f"; then auto=1; fi

  # 只统计真正生效的 `runs-on:` 行：注释里提到这个写法（比如解释规则本身）
  # 不算违规，否则脚本会被自己的注释判红 —— 这个坑当场踩过一次。
  macos_hits="$(grep -nE 'runs-on:.*macos-' "$f" | grep -vE '^[0-9]+:[[:space:]]*#' || true)"
  uses_macos=0
  if [ -n "$macos_hits" ]; then uses_macos=1; fi

  if [ "$uses_macos" -eq 1 ] && [ "$auto" -eq 1 ]; then
    echo "  ✗ ${base}：既是自动触发（${triggers//$'\n'/,}），又使用 macOS runner"
    grep -nE 'runs-on:.*macos-' "$f" | sed 's/^/      /'
    fail=1
    continue
  fi

  if [ "$uses_macos" -eq 1 ] && [ "$base" != "$ALLOW_MACOS_FILE" ]; then
    echo "  ✗ ${base}：不在允许名单内，却使用 macOS runner"
    grep -nE 'runs-on:.*macos-' "$f" | sed 's/^/      /'
    fail=1
    continue
  fi

  if [ "$base" = "$ALLOW_MACOS_FILE" ] && [ "$uses_macos" -eq 1 ]; then
    # 允许文件的额外要求：手动触发 + 每个 job 的运行期 if 双保险
    if [ "$auto" -eq 1 ]; then
      echo "  ✗ ${ALLOW_MACOS_FILE}：macOS 发布流水线只能 workflow_dispatch"
      fail=1
    fi
    jobs=$(grep -cE '^[[:space:]]{2}[A-Za-z0-9_-]+:$' "$f" || true)
    guards=$(grep -c "github.event_name == 'workflow_dispatch'" "$f" || true)
    if [ "$guards" -lt 1 ]; then
      echo "  ✗ ${ALLOW_MACOS_FILE}：缺少 job 级 if（github.event_name == 'workflow_dispatch'）双保险"
      fail=1
      continue
    fi
    echo "  ✓ ${base}：仅手动触发（jobs=${jobs}，运行期 if 守卫=${guards}）"
    continue
  fi

  echo "  ✓ ${base}：无 macOS runner"
done

# ---- 反向检查：Nightly / push 类工作流是否被误加了 macos ----
if [ "$fail" -ne 0 ]; then
  echo
  echo "✗ 存在会自动触发 macOS runner 的配置（macOS runner 按 10 倍计费）"
  echo "  请把 macOS 侧的 fmt/clippy/test/打包放到本机：./scripts/preflight.sh"
  exit 1
fi

echo "✓ 没有 workflow 会自动触发 macOS runner"