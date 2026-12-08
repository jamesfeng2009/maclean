#!/usr/bin/env bash
# 任务验收自动核对：W1（T-010~T-017）/ W2（T-020~T-025）/ W3.5（T-061~T-070）/ W3（T-030~T-045）/ W4（T-050~T-060）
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

# CLI 侧也有要钉的用例（T-043 的 system-data 文案就在 handler.rs 里）。
# 整套 --lib 要跑 110s（含一次全盘 breakdown），这里只跑 handler::tests。
echo "▶ 运行 maclean-cli handler 定向单测…"
if ! cargo test -p maclean-cli-contract --lib handler::tests >>"$OUT" 2>&1; then
  echo "$(red '✗ maclean-cli handler 单测未通过')"
  grep -E '^(test .*FAILED|failures:)' -A5 "$OUT" | tail -30
  exit 1
fi
echo "  $(grep -E '^test result:' "$OUT" | tail -1)"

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
scheduler::tests::task_to_run_is_parsed_from_verbose_listing
scheduler::tests::task_to_run_mismatch_detects_moved_install_dir
X
    ;;
    T-038) cat <<'X'
logger::tests::default_log_dir_sits_under_app_data_dir
platform::tests::local_app_data_dir_never_roams
X
    ;;
    T-030) cat <<'X'
platform::tests::drives_from_mask_maps_bits_to_letters
platform::tests::drive_letter_of_accepts_drive_paths_and_verbatim_prefix
platform::tests::windows_dir_follows_system_drive_on_windows
safety::tests::drive_templates_follow_a_non_c_system_drive
X
    ;;
    T-031) cat <<'X'
reg_tree::tests::subtree_is_split_into_keys_with_values
reg_tree::tests::quoted_uninstall_string_keeps_quotes
reg_tree::tests::value_lookup_is_case_insensitive_and_survives_reg_in_data
reg_tree::tests::empty_values_and_junk_lines_are_tolerated
reg_tree::tests::default_value_is_parsed
X
    ;;
    T-032) cat <<'X'
platform::tests::long_path_prefix_is_added_once_and_unc_is_handled
X
    ;;
    T-033) cat <<'X'
platform::tests::recycle_batch_script_is_promptless_and_loops_in_one_process
platform::tests::recycle_batch_output_parsing_is_exact
X
    ;;
    T-035) cat <<'X'
platform::restore_point::tests::admin_access_denied_is_needs_admin_not_generic_failure
platform::restore_point::tests::disabled_system_protection_is_its_own_outcome
platform::restore_point::tests::non_admin_is_classified_as_needs_admin_regardless_of_wording
platform::restore_point::tests::throttle_from_windows_is_not_reported_as_failure
platform::restore_point::tests::unknown_error_keeps_the_first_stderr_line_and_is_never_success
X
    ;;
    T-036) cat <<'X'
uninstall_cmd::tests::commas_outside_quotes_split_and_inside_quotes_do_not
uninstall_cmd::tests::elevated_script_escapes_single_quotes_and_omits_empty_args
uninstall_cmd::tests::elevated_script_never_joins_args_into_one_quoted_string
uninstall_cmd::tests::empty_and_unterminated_quotes_do_not_panic
uninstall_cmd::tests::quoted_path_with_spaces_survives
uninstall_cmd::tests::unquoted_path_with_spaces_is_not_truncated
X
    ;;
    T-037) cat <<'X'
container_tools::tests::windows_table_uses_windows_paths_and_matches
scanner::dev_cache::tests::docker_windows_dirs_cover_new_and_legacy_locations
X
    ;;
    T-039) cat <<'X'
scanner::startup::tests::login_item_names_are_parsed
scanner::startup::tests::btm_dump_is_parsed_into_entries
scanner::startup::tests::btm_entries_without_uuid_get_unique_keys
scanner::startup::tests::coverage_distinguishes_zero_items_from_unavailable
scanner::startup::tests::scan_reports_every_source
scanner::startup::tests::elevated_move_script_quotes_paths_safely
scanner::startup::tests::elevation_is_only_required_for_system_launchd
X
    ;;
    T-040) cat <<'X'
elevated_delete::tests::codes_are_unique_and_stable
elevated_delete::tests::script_checks_identity_before_touching_anything
elevated_delete::tests::paths_are_quoted_safely
elevated_delete::tests::result_parsing_maps_every_branch
elevated_delete::tests::identity_and_staging_helpers
elevated_delete::tests::script_is_valid_posix_sh
elevated_delete::tests::script_really_runs_against_real_files
X
    ;;
    T-041) cat <<'X'
scanner::uninstall::tests::byhost_prefs_match_bundle_id_prefix_only
scanner::uninstall::tests::receipt_matching_is_prefix_not_substring
scanner::uninstall::tests::pkg_receipts_lookup_is_bounded
X
    ;;
    T-042) cat <<'X'
platform::ns_apps::tests::bundle_id_matches_leaf_and_full_id
platform::ns_apps::tests::bundle_id_does_not_match_substring
platform::ns_apps::tests::running_app_matches_by_id_name_or_path
platform::ns_apps::tests::app_without_bundle_id_falls_back_to_name
platform::ns_apps::tests::running_apps_are_enumerated_on_macos
platform::ns_apps::tests::app_running_check_is_fast_after_warmup
safety::w1_running_app_tests::app_bundle_running_uses_real_workspace_not_substring
X
    ;;
    T-043) cat <<'X'
platform::apfs_snapshot::tests::snapshot_listing_is_parsed_with_purgeable_flag
platform::apfs_snapshot::tests::only_mounted_volumes_are_kept
platform::apfs_snapshot::tests::reclaimable_bound_is_explained_not_zero
platform::apfs_snapshot::tests::report_covers_multiple_volumes_on_macos
handler::tests::snapshot_detail_never_passes_a_bound_off_as_exact
X
    ;;
    T-044) cat <<'X'
scan_purpose::tests::purpose_maps_to_expected_unit
scan_purpose::tests::pick_differs_by_purpose_and_every_purpose_explains_itself
scan_purpose::tests::sparse_file_allocated_is_smaller_than_logical
X
    ;;
    T-045) cat <<'X'
scheduler::tests::explicit_exe_wins_and_must_exist
scheduler::tests::falls_back_to_current_exe_then_errors
X
    ;;
    # ---- W4（T-050~T-060）----
    T-050) cat <<'X'
safety::w1_running_app_tests::t050_windows_cache_dirs_are_whitelisted_and_user_docs_are_not
safety::w1_running_app_tests::t050_windows_cache_prefix_must_be_component_level
scanner::dup_files::w2_collect_tests::t050_real_directory_yields_duplicate_group
scanner::dup_files::w2_collect_tests::t050_windows_skip_list_hits_system_dirs_only
X
    ;;
    T-051) cat <<'X'
scanner::windows_startup::tests::t051_run_keys_map_to_startup_approved
scanner::windows_startup::tests::t051_parse_reg_query_handles_spaces_and_quotes
scanner::windows_startup::tests::t051_startup_approved_bytes_are_reversible
scanner::windows_startup::tests::t051_parse_startup_approved_reads_real_output
scanner::windows_startup::tests::t051_parse_task_xml_is_locale_independent
scanner::windows_startup::tests::t051_parse_sc_output_uses_numbers_not_words
scanner::windows_startup::tests::t051_parse_services_start_only_auto_start
scanner::windows_startup::tests::t051_item_id_roundtrip
scanner::windows_startup::tests::t051_task_name_normalization
X
    ;;
    T-053) cat <<'X'
platform::elevation::tests::wf4_parse_integrity_level_from_real_whoami_shape
platform::elevation::tests::wf4_integrity_levels_are_ordered
scanner::optimize::tests::every_windows_task_has_an_i18n_label
X
    ;;
    T-056) cat <<'X'
platform::fda::tests::t056_probe_uses_real_permission_errors
platform::fda::tests::t056_denied_state_has_actionable_guidance
platform::fda::tests::t056_url_is_the_privacy_pane
X
    ;;
    T-057) cat <<'X'
dir_analysis::tests::t057_top_files_sorted_and_capped
dir_analysis::tests::t057_by_ext_aggregates_and_sorts
dir_analysis::tests::t057_missing_path_reports_reason_not_empty_success
X
    ;;
    T-058) cat <<'X'
dir_analysis::tests::t058_unreadable_volume_is_reported
dir_analysis::tests::t058_volumes_always_include_a_readable_root
dir_analysis::tests::t058_probe_volume_marks_permission_denied
X
    ;;
    T-060) cat <<'X'
backup::tests::t060_restorable_and_recovery_agree_with_real_behavior
backup::tests::t060_windows_recycle_items_are_neither_failed_nor_permanent
backup::tests::t060_legacy_manifest_without_recovery_defaults_to_permanent
X
    ;;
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

# ---------- B3. W3（T-030~T-045）静态证据 ----------
UNINST="crates/maclean-core/src/scanner/uninstall.rs"
APFS_SNAP="crates/maclean-core/src/platform/apfs_snapshot.rs"
ELEV="crates/maclean-core/src/elevated_delete.rs"
PURPOSE="crates/maclean-core/src/scan_purpose.rs"
REGTREE="crates/maclean-core/src/reg_tree.rs"
NSAPPS="crates/maclean-core/src/platform/ns_apps.rs"

static_case T-030 'platform 缺 system_drive' 0 has "$PLAT" "fn system_drive()"
static_case T-030 'ops 里清理路径未使用 system_drive()' 0 has "$OPS" "system_drive()"
static_case T-031 '缺注册表子树解析模块' 0 has "$REGTREE" "fn parse_reg_query_subtree("
static_case T-031 'windows_apps 仍在逐键 reg query' 0 lacks "$WA" 'fn query_app_info('
static_case T-032 'platform 缺长路径转换' 0 has "$PLAT" "fn windows_long_path("
static_case T-032 'CLI 缺控制台 UTF-8 初始化' 0 has "apps/maclean-cli/src/main.rs" "SetConsoleOutputCP"
static_case T-032 '缺 manifest 嵌入的 build.rs' 0 has "apps/maclean-cli/build.rs" "windows.manifest"
static_case T-032 '缺 manifest 链接参数输出' 0 has "apps/maclean-cli/build.rs" "rustc-link-arg-bins"
static_case T-032 '缺 exe 资源校验脚本' 0 has "scripts/verify-windows-manifest.sh" "RT_MANIFEST"
static_case T-033 '回收站仍走 VB SendToRecycleBin' 0 lacks "$PLAT" "SendToRecycleBin("
static_case T-033 '缺 SHFileOperation 批量回收实现' 0 has "$PLAT" "SHFILEOPSTRUCT"
static_case T-033 '缺批量回收站实现' 0 has "$PLAT" "fn move_many_to_trash("
static_case T-034 'is_registered 未比对 Task To Run' 0 has "$SCHED" "fn task_to_run_matches_exe("
static_case T-035 '缺还原点结果类型' 0 has "crates/maclean-core/src/platform/restore_point.rs" "enum RestorePointOutcome"
static_case T-036 '解析逻辑未搬出 cfg(windows) 模块' 0 has "crates/maclean-core/src/uninstall_cmd.rs" "fn parse_uninstall_command("
static_case T-037 '容器工具表缺 Windows 项' 0 has "crates/maclean-core/src/container_tools.rs" "WINDOWS_TOOLS"
static_case T-037 'dev_cache 缺新版 Docker vhdx 目录' 0 has "crates/maclean-core/src/scanner/dev_cache.rs" "fn docker_windows_vhdx_dirs("
static_case T-038 '备份目录未走非漫游目录' 0 has "crates/maclean-core/src/backup.rs" "local_app_data_dir()"
static_case T-039 '启动项缺四源（登录项）' 0 has "$STARTUP" "fn scan_login_items("
static_case T-039 '启动项缺来源覆盖状态' 0 has "$STARTUP" "struct SourceCoverage"
static_case T-039 '系统级禁用缺提权通道' 0 has "$STARTUP" "fn disable_startup_item_elevated("
static_case T-040 '缺身份校验 + staging 流程' 0 has "$ELEV" "fn delete_script("
static_case T-040 '提权删除仍原地 rm -rf' 0 lacks "$OPS" 'format!("rm -rf -- '
static_case T-041 '缺 ByHost 扫描' 0 has "$UNINST" "fn scan_byhost_prefs("
static_case T-041 '缺 pkgutil 收据发现' 0 has "$UNINST" "fn find_pkg_receipts("
static_case T-042 '运行中应用判定未换 NSRunningApplication' 0 has "$NSAPPS" "runningApplications"
static_case T-042 '仅剩 ps 全表判定（NSWorkspace 未接线）' 0 has "crates/maclean-core/src/safety.rs" "ns_apps::is_app_running_fast"
static_case T-043 '缺快照度量模块' 0 has "$APFS_SNAP" "fn reclaimable_upper_bound("
static_case T-043 'APFS 扫描仍只跑 tmutil listlocalsnapshots' 0 lacks "crates/maclean-core/src/scanner/apfs.rs" 'arg("listlocalsnapshots")'
static_case T-044 '缺 ScanPurpose 类型' 0 has "$PURPOSE" "enum ScanPurpose"
static_case T-044 'dup 扫描仍直接 meta.len() 取大小' 0 lacks "$DUP" "let size = meta.len();"

# ---------- 汇总 ----------
echo
printf '%-8s %-10s %s\n' "任务" "证据" "结果"
for t in T-010 T-011 T-012 T-013 T-014 T-015 T-016 T-017 T-020 T-021 T-022 T-023 T-024 T-025 \
         T-030 T-031 T-032 T-033 T-034 T-035 T-036 T-037 T-038 T-039 T-040 T-041 T-042 T-043 T-044 T-045 \
         T-061 T-062 T-063 T-064 T-065 T-066 T-067 T-068 T-069 T-070 \
         T-050 T-051 T-053 T-056 T-057 T-058 T-060; do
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

if [ "$FULL" = "1" ]; then
  # T-032：manifest 只在链接期生效，check 完全看不出来，必须真构建一次 exe
  if cargo xwin --version >/dev/null 2>&1; then
    echo
    echo "▶ 追加 Windows exe 资源校验（T-032：manifest / 图标是否真进了 exe）…"
    if ./scripts/verify-windows-manifest.sh >/tmp/maclean_manifest.log 2>&1; then
      grep -E "资源类型|manifest 大小|✓" /tmp/maclean_manifest.log | tail -3
    else
      echo "  $(red '✗ exe 资源校验未通过')"; tail -20 /tmp/maclean_manifest.log
      FAIL=$((FAIL + 1)); FAILED_TASKS+=("T-032-exe")
    fi
  else
    echo "  （跳过 T-032 exe 资源校验：未装 cargo-xwin）"
  fi
fi

echo
if [ "$FAIL" -gt 0 ]; then
  echo "$(red "✗ 未通过：${FAILED_TASKS[*]}")"
  for bad in "${STATIC_BAD[@]:-}"; do [ -n "$bad" ] && echo "  静态不符：$bad"; done
  exit 1
fi
echo "$(green "✓ 自动可验部分全部通过（${PASS} 条任务：W1 8 + W2 6 + W3.5 10 + W3 16）")"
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
  T-030 非 C: 系统盘的 Windows 机器上受保护目录/清理路径是否随盘符走（需一台系统盘不是 C: 的 Win 真机）
  T-031 300+ 应用的 Win 真机上 app-cache 扫描是否 <10s（reg query /s 单进程口径，需 Win 真机计时）
  T-032 超长路径（>260 字符）目录在 Win 上能否被扫描/删除、cmd(936) 下中文是否正常（需 Win 真机 + 组策略；manifest 已由 --full 校验）
  T-033 批量回收站在 Win 真机上 100 项 <3s、且被占用文件不弹窗（需 Win 真机）
  T-035 还原点创建/节流/组策略禁用三种真实返回（需 Win 真机）
  T-036 特殊卸载串（含逗号、含空格裸路径、MSI 带参数）在真安装器上是否被切对（需 Win 真机抽查）
  T-037 Windows 上 Docker/WSL/Hyper-V 的真实缓存目录是否被登记（需 Win 真机）
  T-039 登录项在系统设置里的增删是否与列表一致；BTM 需 root 才会出现真实条目（需真机 + 一次 sudo）
  T-040 提权删除的真实授权弹窗（指纹/密码）、中途失败回滚（可用 chflags 或只读父目录构造）（需真机 + 管理员）
  T-041 5 个真实 App 卸载后 ByHost / /Library/Application Support / 收据是否清干净（需真机抽查）
  T-042 拿一个沙盒 App 跑着删它的 Containers/Data 是否被拦住（需真机，注意别真删）
  T-043 多卷（外置 APFS 盘）上的快照是否都被列出（需接一块 APFS 外置盘）
  T-044 同一目录在清理页/重复文件页/大文件页的数字差异是否有解释（需真机对比一次）
EOF
exit 0