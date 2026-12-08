#!/usr/bin/env bash
# 在 Windows 原生 runner 上实跑 `cargo test --workspace --target x86_64-pc-windows-msvc`。
#
# 2026-12-08（T-004）重写：**不再创建/推送任何临时分支**。
# 旧版的做法是 `git switch -c ci/gc-verify-*` → `git add` 若干文件 → push 临时分支 →
# `gh workflow run --ref <临时分支>`。它违反仓库红线（只保留 main），而且代价很大：
#   - 远端会留下一堆 ci/gc-verify-* 分支等人清理；
#   - 临时 commit 只带 11 个文件，跑出来的绿和 main 的真实状态不是一回事（假绿来源）；
#   - 失败后工作区还原靠 trap，脚本被 Ctrl-C 之外的异常打断就留在临时分支上。
#
# 现在的语义更朴素、也更严格：**只验证 main 上已经推上去的那个 commit**。
#   1. 校验当前分支必须是 main（不切换、不创建）；
#   2. 校验工作区干净、本地 main 与 origin/main 完全一致 —— 否则告诉你先 commit/push，
#      因为 runner 只能跑远端已有的 ref，本地未提交的改动不可能被验证；
#   3. `gh workflow run windows-ci.yml --ref main` 触发（workflow_dispatch），等结果。
#
# 用法：
#   ./scripts/verify-windows-runner.sh            # 验证 origin/main 当前 HEAD
#   WAIT=0 ./scripts/verify-windows-runner.sh    # 只触发，不等待

set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

REPO="${REPO:-jamesfeng2009/maclean}"
WORKFLOW="${WORKFLOW:-windows-ci.yml}"
BRANCH="main"
WAIT="${WAIT:-1}"

die() { echo "错误：$*" >&2; exit 2; }

command -v gh >/dev/null 2>&1 || die "需要 gh CLI（brew install gh）"

# 1) 分支红线：只允许 main。
CURRENT="$(git rev-parse --abbrev-ref HEAD)"
[ "$CURRENT" = "$BRANCH" ] || die "当前分支是 ${CURRENT}，只允许在 ${BRANCH} 上验证（本仓库不建临时分支）"

# 2) 已跟踪文件必须干净：脏工作区意味着"要验证的代码还没进 main"。
#    只看到 `--untracked-files=no`：仓库里常年躺着未跟踪的 logo / 文档 / docx，
#    它们不进 commit 也就进不了远端构建，拿它们挡路没有意义。
if [ -n "$(git status --porcelain --untracked-files=no)" ]; then
  echo "有已跟踪文件未提交，下面是清单：" >&2
  git status --short --untracked-files=no >&2
  die "runner 只能跑远端已有的 commit。先 commit 并 push 到 main，再跑本脚本"
fi

git fetch -q origin "$BRANCH" || die "git fetch 失败"
LOCAL="$(git rev-parse HEAD)"
REMOTE="$(git rev-parse "origin/${BRANCH}")"
[ "$LOCAL" = "$REMOTE" ] || die "本地 ${BRANCH}(${LOCAL:0:8}) 与 origin/${BRANCH}(${REMOTE:0:8}) 不一致，先 push"

echo "验证目标：${BRANCH}@${LOCAL:0:8}"

# 3) 触发 + 等待。
gh workflow run "$WORKFLOW" --repo "$REPO" --ref "$BRANCH" || die "触发 workflow 失败"

RUN_ID=""
for _ in $(seq 1 10); do
  RUN_ID="$(gh run list --repo "$REPO" --workflow "$WORKFLOW" --branch "$BRANCH" \
    --limit 1 --json databaseId --jq '.[0].databaseId' 2>/dev/null || true)"
  [ -n "$RUN_ID" ] && [ "$RUN_ID" != "null" ] && break
  sleep 3
done
[ -n "$RUN_ID" ] && [ "$RUN_ID" != "null" ] \
  || die "run 未出现，手动查看：gh run list --repo $REPO --workflow $WORKFLOW --branch $BRANCH"

URL="https://github.com/$REPO/actions/runs/$RUN_ID"
echo "Run: $URL"

if [ "$WAIT" = "0" ]; then
  echo "已触发，未等待（WAIT=0）。查看：gh run watch $RUN_ID"
  exit 0
fi

echo "等待 Windows runner（cargo check + cargo test --workspace）..."
gh run watch "$RUN_ID" --repo "$REPO" --exit-status
RC=$?

echo
echo "=== 失败 job 日志（若有） ==="
gh run view "$RUN_ID" --repo "$REPO" --log-failed 2>/dev/null | tail -80 || true
echo
echo "=== 结论 ==="
if [ "$RC" -eq 0 ]; then
  echo "Windows 原生 runner 全绿 ✅"
else
  echo "Windows 原生 runner 未通过（退出码 ${RC}）❌"
fi
echo "结果页: $URL"
exit "$RC"