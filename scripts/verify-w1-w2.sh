#!/usr/bin/env bash
# 任务验收自动核对：W1（T-010~T-017）/ W2（T-020~T-025）/ W3.5（T-061~T-070）/ T-034 / T-038
#
# 目的：把"这批任务到底验没验"从口头承诺变成一条命令的输出。
# 分两类证据：
#   A. 单测证据  —— 每条任务都钉了专门命名的测试，这里逐个确认它真的跑了且 ok
#   B. 静态证据  —— 结构性要求（调用点消失、参数组合、常量存在）用 grep 断言
# 两者都不覆盖的部分（真机 / 断网 / 交互授权）在文末明确列出，不假装验过。
#
# 用法：
#   ./scripts/verify-w1-w2.sh          # 只跑 lib 单测（快，约 10s）
#   ./scripts/verify-w1-w2.sh --full   # 追加 fixtures_selftest（含 du 对照，约 30s）
set -uo pipefail

cd "$(dirname "$0")/.."
ROOT="$(pwd)"
FULL=0
[ "${1:-}" = "--full" ] && FULL=1

PASS=0
FAIL=0
declare -a FAILED_TASKS=()

green() { printf '\033[32m%s\033[0m' "$1"; }
red()   { printf '\033[31m%s\033[0m' "$1"; }

# ---------- A. 单测证据 ----------
OUT="$(mktemp)"
trap 'rm -f "$OUT"' EXIT
echo "▶ 运行 maclean-core lib 单测…"
if ! cargo test -p maclean-core --lib -- --test-threads=8 >"$OUT" 2>&1; then
  echo "$(red '✗ 整体测试未通过，先看 cargo test 输出')"
  tail -40 "$OUT"
  exit 1
fi
TOTAL_LINE="$(grep -E '^test result:' "$OUT" | tail -1)"
echo "  $TOTAL_LINE"

# macOS 自带 bash 3.2 没有关联数组，用 case 函数代替
# task -> 必须通过（且必须存在）的测试名，换行分隔
tests_for_task() {
  case "$1" in
    T-010) cat <<'X'
ops::w1_optimize_tests::privileged_tasks_are_wrapped_in_applescript_elevation
ops::w1_optimize_tests::admin_user_cancel_is_not_reported_as_failure
ops::w1_optimize_tests::cancel_detection_covers_version_specific_wording
ops::w1_optimize_tests::dns_task_end_to_end_reports_success_and_cancel_separately
ops::w1_optimize_tests::admin_success_returns_ok_without_message
ops::w1_optimize_tests::admin_real_failure_keeps_stderr_as_reason
X
    ;;
    T-011) cat <<'X'
ops::w1_optimize_tests::quicklook_failure_is_no_longer_reported_as_success
ops::w1_optimize_tests::launchservices_rebuild_uses_real_exit_code
ops::w1_optimize_tests::finder_restart_failure_is_reported_as_failure
X
    ;;
    T-012) cat <<'X'
ops::w1_optimize_tests::optimize_delete_refuses_paths_outside_whitelist
ops::w1_optimize_tests::permission_repair_targets_never_include_whole_library
ops::w1_optimize_tests::permissions_repair_stops_at_first_failure_and_reports_failed_count
X
    ;;
    T-013) echo "ops::w1_optimize_tests::lsregister_command_snapshot" ;;
    T-014) cat <<'X'
safety::w1_running_app_tests::owning_app_detects_running_app_data_dir_not_just_bundle
safety::w1_running_app_tests::owning_app_does_not_flag_unrelated_paths
safety::w1_running_app_tests::safety_check_blocks_running_app_data_dir
safety::w1_running_app_tests::candidate_hit_requires_exact_image_name_not_substring
safety::w1_running_app_tests::exe_path_in_bundle_is_case_insensitive_but_not_substring
safety::w1_running_app_tests::windows_exe_candidates_reads_vendor_app_layout
X
    ;;
    T-015) cat <<'X'
scanner::bulkdir::w1_reparse_tests::reparse_bit_detection_matches_windows_constant
scanner::bulkdir::w1_reparse_tests::hardlinks_are_counted_once_on_this_platform
scanner::bulkdir::tests::directory_symlink_ring_is_not_reported_as_subdir
X
    ;;
    T-016) echo "ops::w1_uac_script_tests::script_checks_reparse_before_recursing" ;;
    T-017) cat <<'X'
uninstall_exit::tests::reboot_required_codes_are_success_not_failure
uninstall_exit::tests::timeout_is_attributed_and_never_reported_as_success
uninstall_exit::tests::user_cancelled_uac_is_distinguishable_from_failure
exec::tests::scripted_runner_treats_reboot_required_as_success
exec::tests::system_runner_enforces_timeout_and_kills_child
X
    ;;
    T-020) cat <<'X'
scanner::dup_files::w2_collect_tests::time_budget_stops_the_walk
scanner::dup_files::w2_collect_tests::unc_root_is_skipped_without_traversal
scanner::dup_files::w2_collect_tests::collects_small_files_and_reports_stats
X
    ;;
    T-021) cat <<'X'
scanner::cloud_stub::tests::icloud_placeholder_name_is_recognized
scanner::cloud_stub::tests::mac_dataless_flag_is_recognized
scanner::cloud_stub::tests::windows_recall_and_offline_are_recognized
scanner::cloud_stub::tests::classify_prefers_attributes_over_name
scanner::cloud_stub::tests::every_kind_must_not_be_opened_and_has_ui_label
scanner::dup_files::w2_collect_tests::cloud_stub_files_never_become_candidates
X
    ;;
    T-022) cat <<'X'
scanner::bulkdir::tests::hardlinks_are_counted_once_by_inode
scanner::bulkdir::tests::distinct_inodes_with_equal_size_are_both_counted
scanner::bulkdir::tests::bulk_bytes_match_du_on_a_nested_tree
X
    ;;
    T-023) cat <<'X'
scanner::bulkdir::tests::bulk_is_one_syscall_per_dir_and_zero_stat_per_file
scanner::bulkdir::tests::bulk_matches_std_on_mixed_tree
scanner::bulkdir::tests::bulk_failure_falls_back_to_std_with_identical_result
scanner::bulkdir::tests::bulk_unreadable_dir_returns_err_not_zero_byte_complete_listing
X
    ;;
    T-024) cat <<'X'
scanner::fs_guard::tests::unc_paths_are_remote
scanner::fs_guard::tests::nt_drive_extraction
scanner::fs_guard::tests::is_remote_path_short_circuits_on_unc
scanner::fs_guard::tests::mount_prefix_matches_by_component_not_string_prefix
scanner::fs_guard::tests::tcc_container_roots_and_subtrees_are_protected
X
    ;;
    T-025) cat <<'X'
platform::tests::disk_capacity_matches_kernel_and_is_not_smaller_than_df
platform::tests::disk_error_codes_are_distinct_and_stable
platform::tests::judge_anchor_maps_every_case_without_inventing_numbers
platform::tests::nonexistent_anchor_is_not_reported_as_local
X
    ;;
    T-034) cat <<'X'
scheduler::tests::schtasks_runs_with_highest_privileges_and_one_task_name
scheduler::tests::uninstall_command_targets_the_same_task_name
X
    ;;
    T-038) echo "logger::tests::default_log_dir_sits_under_app_data_dir" ;;
    T-061) cat <<'X'
scanner::startup::tests::nested_label_in_plist_is_ignored
scanner::startup::tests::label_only_in_nested_dict_yields_none
scanner::startup::tests::label_is_found_among_sibling_keys
scanner::startup::tests::read_label_returns_none_without_label_key
scanner::startup::tests::read_label_reads_top_level_from_file
X
    ;;
    T-062) cat <<'X'
platform::tests::uchg_file_is_reported_undeletable_at_scan_time
platform::tests::zero_flags_is_not_locked
platform::tests::child_of_readonly_dir_needs_privilege
platform::tests::root_owned_needs_privilege_is_not_dead_code
X
    ;;
    T-064) cat <<'X'
platform::tests::app_data_dir_is_under_application_support
platform::tests::legacy_migration_only_when_target_is_free
X
    ;;
    T-068) echo "platform::tests::apps_use_light_theme_parsing_survives_noise" ;;
    T-069) cat <<'X'
scanner::dup_files::w2_collect_tests::content_dirs_sort_before_caches
safety::w1_running_app_tests::user_content_dirs_respect_component_boundaries
safety::w1_running_app_tests::user_content_gate_requires_opt_in_and_still_blocks_documents
X
    ;;
    T-070) cat <<'X'
scheduler::tests::hour_normalisation_rejects_out_of_range
scheduler::tests::plist_with_hour_uses_calendar_interval
scheduler::tests::plist_without_hour_keeps_start_interval
scheduler::tests::plist_clamps_out_of_range_hour
scheduler::tests::schtasks_adds_start_time_only_when_hour_given
X
    ;;
    *) : ;;
  esac
}

# ---------- B. 静态证据 ----------
# 用法：static <task> <描述> <期望 0=应命中/1=应缺席> <命令...>
static_case() {
  local task="$1" desc="$2" want="$3"; shift 3
  local got
  if "$@" >/dev/null 2>&1; then got=0; else got=1; fi
  if [ "$got" = "$want" ]; then
    STATIC_OK+=("$task")
  else
    STATIC_BAD+=("${task}｜${desc}")
  fi
}

has()  { grep -rqF -- "$2" "$1"; }
lacks(){ ! grep -rqF -- "$2" "$1"; }
has_re(){ grep -rqE -- "$2" "$1"; }

declare -a STATIC_OK=()
declare -a STATIC_BAD=()

OPT="crates/maclean-core/src/scanner/optimize.rs"
OPS="crates/maclean-core/src/ops/mod.rs"
BULK="crates/maclean-core/src/scanner/bulkdir.rs"
DUP="crates/maclean-core/src/scanner/dup_files.rs"
PLAT="crates/maclean-core/src/platform/mod.rs"

# T-012：优化任务不再裸删目录；统一入口存在
static_case T-012 'optimize.rs 仍直接 remove_dir_all' 0 lacks "$OPT" "remove_dir_all"
static_case T-012 '缺少统一删除入口 optimize_delete' 0 has "$OPS" "fn optimize_delete("
# T-013：-gc 不得再作为 lsregister 参数出现
# 只查 LSREGISTER_ARGS 常量块（测试里有一条"不得含 -gc"的反向断言，不能被它误判）
static_case T-013 'lsregister 参数块仍含 -gc' 0 bash -c "! sed -n '/const LSREGISTER_ARGS/,/];/p' crates/maclean-core/src/ops/mod.rs | grep -q -- '-gc'"
static_case T-013 'lsregister 参数缺 -domain user' 0 has "$OPS" '"-domain", "user"'
# T-017：卸载超时口径存在（180s）
static_case T-017 '卸载执行器缺少超时常量' 0 has_re "crates/maclean-core/src" 'UNINSTALL_TIMEOUT|from_secs\(180\)'
# T-020：60s 扫描预算 + 深度上限
static_case T-020 'dup 扫描缺少 60s 时间预算' 0 has "$DUP" "from_secs(60)"
# T-023：批量枚举走 getattrlistbulk，且只出现在 bulkdir
static_case T-023 '未使用 getattrlistbulk' 0 has "$BULK" "getattrlistbulk"
static_case T-023 'bulk 调用散落在 bulkdir 之外' 0 bash -c "! grep -rn 'getattrlistbulk(' crates/maclean-core/src | grep -v bulkdir.rs | grep -v '^[^:]*:[0-9]*: *//' | grep -q ."
# T-025：Foundation 容量口径 + 本地卷判定 + 数据卷锚点
static_case T-025 '缺 Foundation 可用容量 key' 0 has "$PLAT" "NSURLVolumeAvailableCapacityForImportantUsageKey"
static_case T-025 '缺 MNT_LOCAL 判定' 0 has "$PLAT" "MNT_LOCAL"
static_case T-025 '缺 /System/Volumes/Data 锚点' 0 has "$PLAT" "/System/Volumes/Data"

# ---------- B2. W3.5（T-061~T-070）/ T-034 / T-038 的静态证据 ----------
WA="crates/maclean-core/src/scanner/windows_apps.rs"
CFG="crates/maclean-core/src/config.rs"
STARTUP="crates/maclean-core/src/scanner/startup.rs"
ARGS="crates/maclean-cli/src/args.rs"
LOG="crates/maclean-core/src/logger.rs"
SCHED="crates/maclean-core/src/scheduler.rs"

static_case T-061 'startup.rs 缺 label_from_xml' 0 has "$STARTUP" "fn label_from_xml("
static_case T-062 'platform 缺 flags 判定（st_flags 需走 libc::lstat）' 0 has "$PLAT" "immutable_blocker_from_flags"
static_case T-063 'platform 缺 Windows 受保护目录判定' 0 has "$PLAT" "windows_protected_reason"
static_case T-063 'platform 缺根目录分量匹配 is_under_any_root' 0 has "$PLAT" "fn is_under_any_root("
static_case T-064 'platform 缺 app_data_dir_macos' 0 has "$PLAT" "fn app_data_dir_macos("
static_case T-064 'platform 缺一次性迁移' 0 has "$PLAT" "migrate_legacy_app_data_once"
static_case T-065 'UWP 卸载缺 PowerShell 降级分支' 0 has "$WA" "uwp_degraded_result"
static_case T-066 'AppData 扫描缺统一跳过判定' 0 has "$WA" "fn should_skip_appdata_dir("
static_case T-067 'ops 载荷未改用跨平台 residual_match::UninstallResidual' 0 has "$OPS" "residual_match::UninstallResidual"
static_case T-069 'config 缺 dup_scan_user_content 开关' 0 has "$CFG" "dup_scan_user_content"
static_case T-070 'CLI 缺 --hour 参数' 0 has "$ARGS" "hour: Option<u8>"
static_case T-070 'scheduler 缺带钟点的 plist 构造' 0 has "$SCHED" "fn launchd_plist_at("
static_case T-034 'schtasks 未带 /rl HIGHEST' 0 has "$SCHED" '"HIGHEST"'
static_case T-038 'logger 缺 default_log_dir' 0 has "$LOG" "fn default_log_dir("

# ---------- 汇总 ----------
echo
printf '%-8s %-10s %s\n' "任务" "证据" "结果"
for t in T-010 T-011 T-012 T-013 T-014 T-015 T-016 T-017 T-020 T-021 T-022 T-023 T-024 T-025 \
         T-034 T-038 T-061 T-062 T-063 T-064 T-065 T-066 T-067 T-068 T-069 T-070; do
  miss=0
  n_tests=$(tests_for_task "$t" | grep -c . )
  for name in $(tests_for_task "$t"); do
    grep -qE "^test ${name//\//\\/} \.\.\. ok$" "$OUT" || { miss=$((miss + 1)); [ -n "${VERBOSE:-}" ] && echo "    缺/红：$name"; }
  done
  st_bad=0
  for bad in "${STATIC_BAD[@]:-}"; do [[ "$bad" == "${t}｜"* ]] && st_bad=$((st_bad + 1)); done
  st_ok=0
  for ok in "${STATIC_OK[@]:-}"; do [ "$ok" = "$t" ] && st_ok=$((st_ok + 1)); done
  if [ "$n_tests" -eq 0 ]; then label="静态${st_ok}"; else label="单测${n_tests}+静${st_ok}"; fi
  if [ "$miss" -eq 0 ] && [ "$st_bad" -eq 0 ]; then
    printf '%-8s %-12s %s\n' "$t" "$label" "$(green 'PASS')"
    PASS=$((PASS + 1))
  else
    printf '%-8s %-12s %s (缺测试 %d / 静态不符 %d)\n' "$t" "FAIL" "$(red 'FAIL')" "$miss" "$st_bad"
    FAIL=$((FAIL + 1)); FAILED_TASKS+=("$t")
  fi
done

if [ "$FULL" = "1" ]; then
  echo
  echo "▶ 追加 fixtures_selftest（T-005/T-022 的 du 对照与夹具幂等）…"
  if cargo test -p maclean-core --test fixtures_selftest >/tmp/maclean_fix_selftest.log 2>&1; then
    echo "  $(grep -E '^test result:' /tmp/maclean_fix_selftest.log | tail -1)"
  else
    echo "  $(red '✗ fixtures_selftest 未通过')"; tail -20 /tmp/maclean_fix_selftest.log
    FAIL=$((FAIL + 1)); FAILED_TASKS+=("fixtures_selftest")
  fi
fi

echo
if [ "$FAIL" -gt 0 ]; then
  echo "$(red "✗ 未通过：${FAILED_TASKS[*]}")"
  for bad in "${STATIC_BAD[@]:-}"; do [ -n "$bad" ] && echo "  静态不符：$bad"; done
  exit 1
fi
echo "$(green "✓ 自动可验部分全部通过（${PASS} 条任务：W1 8 + W2 6 + W3.5 10 + T-034/T-038）")"
echo
cat <<'EOF'
仍需人工 / 真机确认（本脚本不覆盖，勿当作已验）：
  T-010 提权授权弹窗的真实交互（输密码 / 点取消）—— 单测用 ScriptedRunner 桩，真弹窗要人手点一次
  T-014 Windows 上运行中的 Notepad/Chrome 数据目录是否被列为"使用中"（需 Win 真机）
  T-015 Windows junction 环路（C:\Users\All Users 等）是否不再下钻（需 Win 真机）
  T-016 提权删除 junction 后目标目录是否仍在（需 Win 真机 + 管理员）
  T-017 真实安装器 3010/1641 与 180s 挂死（需 Win 真机跑一次 MSI 卸载）
  T-020 断网 SMB 挂载下 60s 返回（需挂一个不可达的 SMB 卷）
  T-022 Time Machine 本地副本目录与 du 的 <2% 误差（真机大目录）
  T-023 全盘扫描 syscall 数下降 ≥40%（dtruss / 计数埋点，需一次全盘跑）
  T-024 SMB 映射盘不进扫描（需 Windows 映射盘；macOS 侧由单测覆盖）
  T-025 与 Finder 差值 < 1 GB（已用「3 GB 增量验证」定案，见 TESTING.md）
  T-062 真 chflags uchg 文件在 Finder/CLI 里被拒绝且文案正确（单测用 chflags 夹具，已覆盖；真实用户路径建议手点一次）
  T-063 Windows 系统目录（C:\Program Files 等）判"需管理员"（需 Win 真机；且目前不区分"进程已提权"）
  T-064 首次启动把 ~/.maclean 整体迁移到 ~/Library/Application Support/maclean —— 真机已发生，需确认旧目录不再生成
  T-065 无 PowerShell 的 Windows 上 UWP 卸载是否走 winget 降级（需关掉 PS 的 Win 真机）
  T-066 AppData 跳过清单终稿（需 Win 真机扫一遍 ~/AppData 看是否还有噪声目录）
  T-070 launchd 每天 HH:00 真实触发 / schtasks /st HH:00 是否被系统接受（需真机装一次定时任务后 log show 验证）
EOF
exit 0