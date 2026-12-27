#!/usr/bin/env bash
# 真机验证：GC 收尾「连续失败 3 次后放弃自动重试」（MAX_RETRY_ATTEMPTS）。
#
# 场景：父目录只读（0555）→ 非 root 用户删不掉其中的 staging 残留（EACCES），
# 与真机 root:staff 属主 staging 同型（普通用户 rm 触发 EPERM/EACCES）。
#
# 验证矩阵（正向 + 异常）：
#   正向-1：前 2 次启动 = 软失败，journal 保留记录，attempts 递增 (1→2)
#   正向-2：第 3 次启动 = 放弃（needs_admin），journal 线索关闭，残留原地保留
#   正向-3：第 4 次启动 = 不再重试，不再刷「收尾失败」，耗时≈0（不白等遍历）
#   异常-1：正常残留（可删）在 3 次内被收掉，不受放弃逻辑影响
#   异常-2：journal 无 attempts 字段的老格式（v=1 兼容）也能正确起步计数
#
# 走真实 CLI 命令入口 recover_if_needed()，不是单测夹具。全程隔离 HOME。
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
export MACLEAN_NO_TELEMETRY=1

PASS=0; FAIL=0
pass() { printf '  PASS  %s\n' "$1"; PASS=$((PASS+1)); }
fail() { printf '  FAIL  %s\n' "$1"; FAIL=$((FAIL+1)); }

echo "=========================================================="
echo " GC 重试上限真机验证  $(date '+%H:%M:%S')"
echo "=========================================================="

cargo build -q -p maclean-cli --bin maclean 2>&1 || { echo "CLI 构建失败"; exit 1; }
BIN="$ROOT/target/debug/maclean"

# ---------- 场景 A：只读父目录（EACCES，等效 root 属主） ----------
echo; echo "[A] 只读父目录 → 连续失败 3 次后放弃"
base="$(mktemp -d "${TMPDIR:-/tmp}/maclean-gc-retrylimit.XXXXXX")"
home="$base/home"; work="$base/work"
# macOS app_data_dir = $HOME/Library/Application Support/maclean（不是 ~/.maclean）
appdir="$home/Library/Application Support/maclean"
mkdir -p "$appdir" "$work"
staging="$work/.maclean_stage_999999_ab12_0"
mkdir -p "$staging"; printf 'payload' > "$staging/payload.bin"
dev="$(stat -f '%d' "$staging")"; ino="$(stat -f '%i' "$staging")"
journal="$appdir/staging.journal"
# 老格式（无 attempts）—— 同时验证异常-2 兼容性
printf '{"v":1,"ts":%s,"pid":999999,"path":"%s","dev":%s,"ino":%s}\n' \
  "$(date +%s)" "$staging" "$dev" "$ino" > "$journal"
# 父目录只读：非 root 删不掉其中条目
chmod 0555 "$work"

run_cli() { HOME="$home" "$BIN" list >/dev/null 2>"$appdir/cli.err" || true; }

attempts_of() { grep -o '"attempts":[0-9]*' "$journal" | grep -o '[0-9]*' | tail -1; }

# 第 1 次：attempts 应为 1
run_cli
a1="$(attempts_of)"
[ "$a1" = "1" ] && pass "第1次失败后 attempts=1 落盘（老格式 journal 兼容起步）" || fail "第1次 attempts=$a1（期望1）"
[ -d "$staging" ] && pass "第1次残留原地保留" || fail "第1次残留被误删"

# 第 2 次：attempts 应为 2
run_cli
a2="$(attempts_of)"
[ "$a2" = "2" ] && pass "第2次失败后 attempts=2 递增" || fail "第2次 attempts=$a2（期望2）"

# 第 3 次：放弃。abandon 会写 done(needs_admin) 并被 compact 清掉（journal 归零），
# 所以证据在 stderr 的 warn 日志，而不是 journal。
run_cli
if grep -q '放弃自动重试' "$appdir/cli.err" || grep -q 'needs_admin' "$appdir/cli.err"; then
  pass "第3次放弃并打 needs_admin 日志"
else
  fail "第3次未打放弃日志"
fi
# abandon 后 compact 应把 journal 压成 0 行（不再有 open 记录）
if [ ! -s "$journal" ]; then
  pass "放弃后 journal 压缩归零、open 线索关闭"
else
  fail "放弃后 journal 仍有内容: $(cat "$journal" 2>/dev/null | head -1)"
fi
[ -d "$staging" ] && pass "放弃 ≠ 删除：磁盘残留原地保留" || fail "放弃时误删了残留"

# 第 4 次：不应再刷「收尾失败」，journal 保持空
run_cli
if grep -q '\[gc\] 收尾失败' "$appdir/cli.err"; then
  fail "第4次仍在重试刷「收尾失败」——没有停止"
else
  pass "第4次不再重试、不再刷「收尾失败」"
fi

# 还原权限以便清理
chmod 0755 "$work"
test -n "$base" && test "$base" != "/" && rm -rf -- "$base"

# ---------- 场景 B：正常可删残留（异常路径：不受放弃逻辑影响） ----------
echo; echo "[B] 正常残留必须在首次启动就被收掉（不触发重试）"
base="$(mktemp -d "${TMPDIR:-/tmp}/maclean-gc-normal.XXXXXX")"
home="$base/home"; work="$base/work"
appdir="$home/Library/Application Support/maclean"
mkdir -p "$appdir" "$work"
staging="$work/.maclean_stage_999999_cd34_0"
mkdir -p "$staging"; printf 'payload' > "$staging/payload.bin"
dev="$(stat -f '%d' "$staging")"; ino="$(stat -f '%i' "$staging")"
journal="$appdir/staging.journal"
printf '{"v":1,"ts":%s,"pid":999999,"path":"%s","dev":%s,"ino":%s}\n' \
  "$(date +%s)" "$staging" "$dev" "$ino" > "$journal"

HOME="$home" "$BIN" list >/dev/null 2>"$appdir/cli.err" || true
[ ! -d "$staging" ] && pass "正常残留首次启动即被收掉" || fail "正常残留未被收掉"
if grep -q '\[gc\] 收尾失败' "$appdir/cli.err"; then
  fail "正常残留竟然刷了「收尾失败」"
else
  pass "正常残留路径不刷失败日志"
fi
test -n "$base" && test "$base" != "/" && rm -rf -- "$base"

echo; echo "=========================================================="
printf ' 汇总: PASS=%d  FAIL=%d\n' "$PASS" "$FAIL"
echo "=========================================================="
[ "$FAIL" -eq 0 ] || exit 1
