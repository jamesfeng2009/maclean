//! 删除路径的「来源准入」（A-07 / fail-closed 安全模型）。
//!
//! 安全闸门只允许删除**落在某个已声明扫描根下**的路径。扫描器在枚举根目录时
//! 调用 [`register_root`]；整个进程一个根都没注册时，任何文件删除都会被拒绝。
//!
//! 为什么是白名单而不是把黑名单再补厚：黑名单漏一条就是一次误删，准入根漏
//! 注册只是「少删一点」。这是 A-07 决策里「宁可少删不可误删」的落地方式。
//!
//! 与 `safety.rs` 的分工：
//! - `safety.rs` 的第 1~7 层负责**排除**（系统目录、home 黑名单、敏感文件名…）；
//! - 本模块负责**准入**（这个路径是否来自扫描器声明过的根）。
//!
//! 两者都通过才返回 `Safe`。

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{OnceLock, RwLock};

static ROOTS: OnceLock<RwLock<Vec<PathBuf>>> = OnceLock::new();
static CANDIDATES: OnceLock<RwLock<CandidateStore>> = OnceLock::new();
/// 大文件扫描器本轮实际枚举的根，仅用于兼容未回传 operation 的旧请求：
/// 只有这些根下的精确候选才可能进入大文件域；它本身不授权任何子路径。
static LARGE_FILE_SCAN_ROOTS: OnceLock<RwLock<Vec<PathBuf>>> = OnceLock::new();

fn roots() -> &'static RwLock<Vec<PathBuf>> {
    ROOTS.get_or_init(|| RwLock::new(Vec::new()))
}

fn candidates() -> &'static RwLock<CandidateStore> {
    CANDIDATES.get_or_init(|| RwLock::new(CandidateStore::default()))
}

/// 稳定的扫描操作域。授权只认它与精确候选路径，绝不认识中文显示分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanOperation {
    /// 大文件递归产生的单文件（可含视频/数据集等显示分类）。
    LargeFile,
    /// 磁盘分析产生的顶层文件/目录。
    LargeDirectory,
    /// Windows 应用缓存目录及其明确枚举的成员。
    AppCache,
    /// 有独立归属证据的应用数据/残留（由 windows_apps 窄 API 登记）。
    AppResidual,
    /// 其它扫描器实际返回的文件系统对象（开发缓存、重复文件、规则等）。
    /// 只表示“确为本轮扫描结果”，不表示可跳过风险分类或用户确认。
    General,
    /// 会执行外部命令的系统清理动作（Docker/OrbStack/APFS 快照）。
    /// 动作名必须由扫描器生成，不能由中文 category 或 IPC 请求补登记。
    SystemAction,
}

impl ScanOperation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LargeFile => "large_file",
            Self::LargeDirectory => "large_directory",
            Self::AppCache => "app_cache",
            Self::AppResidual => "app_residual",
            Self::General => "general",
            Self::SystemAction => "system_action",
        }
    }

    /// 只接受稳定 operation，不接受中文 category。
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "large_file" => Some(Self::LargeFile),
            "large_directory" => Some(Self::LargeDirectory),
            "app_cache" => Some(Self::AppCache),
            "app_residual" => Some(Self::AppResidual),
            "general" => Some(Self::General),
            "system_action" => Some(Self::SystemAction),
            _ => None,
        }
    }

    fn is_large(self) -> bool {
        matches!(self, Self::LargeFile | Self::LargeDirectory)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ObjectIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    /// inode 可能在删除重建后立即复用；ctime 纳秒让“同 inode 的新对象”
    /// 仍能被识别，避免扫描后替换目录绕过身份复查。
    #[cfg(unix)]
    ctime_sec: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
    #[cfg(windows)]
    volume_serial: u32,
    #[cfg(windows)]
    file_index: u64,
    #[cfg(windows)]
    creation_time: u64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ScanCandidate {
    /// 同一对象的词法键与 canonical 键。查询必须先匹配词法键，
    /// 否则替换后的 symlink 会以新目标键逃避扫描时身份复核。
    keys: Vec<String>,
    operation: ScanOperation,
    /// 文件候选必须有对象身份；无文件系统的系统动作使用 None。
    identity: Option<ObjectIdentity>,
}

/// 候选登记表 + 键到下标的倒排索引。
///
/// 删除聚合缓存时每个成员都会复核登记状态；逐项线性扫描数万条候选会让
/// 删除退化为 O(N²)。索引只在写锁内重建，查询走 O(1) 键查找并保持与
/// 原线性匹配完全相同的语义（任一 key 命中即命中）。
#[derive(Default)]
struct CandidateStore {
    list: Vec<ScanCandidate>,
    index: Option<HashMap<String, Vec<usize>>>,
}

impl CandidateStore {
    fn rebuild_index(&mut self) {
        let mut index: HashMap<String, Vec<usize>> = HashMap::new();
        for (position, candidate) in self.list.iter().enumerate() {
            for key in &candidate.keys {
                let entry = index.entry(key.clone()).or_default();
                if entry.last() != Some(&position) {
                    entry.push(position);
                }
            }
        }
        self.index = Some(index);
    }

    fn matching_indices(&self, keys: &[String]) -> Vec<usize> {
        let Some(index) = &self.index else {
            return self
                .list
                .iter()
                .enumerate()
                .filter(|(_, candidate)| candidate.keys.iter().any(|key| keys.contains(key)))
                .map(|(position, _)| position)
                .collect();
        };
        let mut matched = Vec::new();
        for key in keys {
            if let Some(positions) = index.get(key) {
                for &position in positions {
                    if !matched.contains(&position) {
                        matched.push(position);
                    }
                }
            }
        }
        matched.sort_unstable();
        matched
    }
}

const CANDIDATE_SNAPSHOT_VERSION: u32 = 1;

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CandidateSnapshot {
    version: u32,
    candidates: Vec<ScanCandidate>,
}

fn encode_candidate_snapshot(list: &[ScanCandidate]) -> Result<String, String> {
    serde_json::to_string(&CandidateSnapshot {
        version: CANDIDATE_SNAPSHOT_VERSION,
        candidates: list.to_vec(),
    })
    .map_err(|error| format!("序列化扫描候选快照失败: {error}"))
}

fn decode_candidate_snapshot(raw: &str) -> Result<Vec<ScanCandidate>, String> {
    let snapshot: CandidateSnapshot =
        serde_json::from_str(raw).map_err(|error| format!("解析扫描候选快照失败: {error}"))?;
    if snapshot.version != CANDIDATE_SNAPSHOT_VERSION {
        return Err(format!("不支持的扫描候选快照版本: {}", snapshot.version));
    }
    let mut restored = Vec::with_capacity(snapshot.candidates.len());
    for candidate in snapshot.candidates {
        if candidate.keys.is_empty() || candidate.keys.iter().any(|key| key.is_empty()) {
            continue;
        }
        if candidate.operation != ScanOperation::SystemAction && candidate.identity.is_none() {
            continue;
        }
        restored.push(candidate);
    }
    Ok(restored)
}

/// 导出当前进程登记表（精确路径键与对象身份），供桌面壳跨重启恢复。
/// 恢复不等于信任：删除时仍会逐项复核对象身份，路径被替换/文件变更会被拒绝。
pub fn export_candidates_snapshot() -> Result<String, String> {
    let store = candidates().read().unwrap_or_else(|e| e.into_inner());
    encode_candidate_snapshot(&store.list)
}

/// 从持久化快照恢复候选登记表；格式或版本非法整体拒绝。
/// 返回实际恢复的候选条数（缺少对象身份等不完整条目会被丢弃）。
pub fn restore_candidates_snapshot(raw: &str) -> Result<usize, String> {
    let restored = decode_candidate_snapshot(raw)?;
    let count = restored.len();
    let mut store = candidates().write().unwrap_or_else(|e| e.into_inner());
    store.list = restored;
    store.rebuild_index();
    Ok(count)
}

/// 候选复查结果。`NotRegistered` 与 `IdentityChanged` 必须区分，便于逐项报错。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CandidateAdmission {
    Allowed,
    NotRegistered,
    OperationMismatch,
    IdentityChanged,
}

#[cfg(unix)]
fn object_identity(path: &Path, metadata: &std::fs::Metadata) -> Option<ObjectIdentity> {
    let _ = path;
    use std::os::unix::fs::MetadataExt;
    Some(ObjectIdentity {
        dev: metadata.dev(),
        ino: metadata.ino(),
        ctime_sec: metadata.ctime(),
        ctime_nsec: metadata.ctime_nsec(),
    })
}

#[cfg(windows)]
fn object_identity(path: &Path, _metadata: &std::fs::Metadata) -> Option<ObjectIdentity> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, GetFileInformationByHandle, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING,
    };

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // 此处需要路径参数；函数签名在下方统一改为 path。
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle == 0 {
        return None;
    }
    let mut info = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
    unsafe { CloseHandle(handle) };
    if ok == 0 {
        return None;
    }
    let file_index = ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64;
    let creation_time = ((info.ftCreationTime.dwHighDateTime as u64) << 32)
        | info.ftCreationTime.dwLowDateTime as u64;
    Some(ObjectIdentity {
        volume_serial: info.dwVolumeSerialNumber,
        file_index,
        creation_time,
    })
}

#[cfg(not(any(unix, windows)))]
fn object_identity(_path: &Path, _metadata: &std::fs::Metadata) -> Option<ObjectIdentity> {
    None
}

fn candidate_keys(path: &Path) -> Vec<String> {
    let canonical = path.canonicalize().ok();
    candidate_keys_with_canonical(path, canonical.as_deref())
}

/// 复用调用方已经解析过的 canonical 路径生成候选键，避免同一路径在
/// 单次删除闸门内被反复 `realpath`。`canonical=None` 表示解析失败，
/// 此时只保留词法键（与直接调用 `candidate_keys` 的失败语义一致）。
pub(crate) fn candidate_keys_with_canonical(
    path: &Path,
    canonical: Option<&Path>,
) -> Vec<String> {
    let lexical = normalize(path);
    let mut paths = vec![lexical.clone()];
    if let Some(real) = canonical.map(|p| strip_verbatim(p.to_path_buf())) {
        if real != lexical {
            paths.push(real);
        }
    }
    finish_candidate_keys(paths)
}

fn finish_candidate_keys(paths: Vec<PathBuf>) -> Vec<String> {
    paths
        .into_iter()
        .map(|p| {
            let key = path_key_string(&p);
            if cfg!(target_os = "windows") {
                key.to_ascii_lowercase()
            } else {
                key
            }
        })
        .collect()
}

/// 非符号链接路径的键：父目录 canonicalize 一次后按目录缓存复用。
///
/// 扫描结果里同一缓存目录下往往有成千上万个文件，逐条 `realpath` 会成为
/// 与核心扫描同级的性能瓶颈；对已确认不是符号链接的成员，`canonical(path)`
/// 等价于 `canonical(parent).join(file_name)`，语义不变。
fn candidate_keys_for_non_symlink(
    path: &Path,
    parent_cache: &mut HashMap<PathBuf, Option<PathBuf>>,
) -> Vec<String> {
    let lexical = normalize(path);
    let mut paths = vec![lexical.clone()];
    let canonical = match (lexical.parent(), lexical.file_name()) {
        (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => {
            let parent_canonical = parent_cache
                .entry(parent.to_path_buf())
                .or_insert_with(|| parent.canonicalize().ok())
                .clone();
            parent_canonical.map(|p| p.join(name))
        }
        _ => lexical.canonicalize().ok(),
    };
    if let Some(real) = canonical.map(strip_verbatim) {
        if real != lexical {
            paths.push(real);
        }
    }
    finish_candidate_keys(paths)
}

struct PreparedCandidate {
    keys: Vec<String>,
    identity: ObjectIdentity,
}

/// 扫描结果的单条准入准备：确认非符号链接/重解析点后读取对象身份与键。
fn prepare_candidate(
    path: &Path,
    parent_cache: &mut HashMap<PathBuf, Option<PathBuf>>,
) -> Option<PreparedCandidate> {
    if path.as_os_str().is_empty() || path.parent().is_none() || !path.is_absolute() {
        return None;
    }
    // symlink_metadata 已拒绝符号链接；对非链接对象，meta 与 metadata(path) 等价，
    // 无需为同一对象再做一次 stat。
    let link_metadata = std::fs::symlink_metadata(path).ok()?;
    if link_metadata.file_type().is_symlink() || path_is_reparse_point(path) {
        return None;
    }
    let identity = object_identity(path, &link_metadata)?;
    let keys = candidate_keys_for_non_symlink(path, parent_cache);
    Some(PreparedCandidate { keys, identity })
}

fn persist_prepared_candidates(
    operation: ScanOperation,
    prepared: Vec<PreparedCandidate>,
) -> usize {
    if prepared.is_empty() {
        return 0;
    }
    let mut store = candidates().write().unwrap_or_else(|e| e.into_inner());
    persist_prepared_candidates_locked(&mut store, operation, prepared)
}

fn persist_prepared_candidates_locked(
    store: &mut CandidateStore,
    operation: ScanOperation,
    prepared: Vec<PreparedCandidate>,
) -> usize {
    if prepared.is_empty() {
        return 0;
    }
    let count = prepared.len();
    // 同一批内若有 canonical 键重叠的条目，后出现的覆盖先出现的（与逐条刷新一致）。
    let mut seen = HashSet::new();
    let mut unique_rev = Vec::with_capacity(prepared.len());
    for candidate in prepared.into_iter().rev() {
        if candidate.keys.iter().any(|key| seen.contains(key)) {
            continue;
        }
        for key in &candidate.keys {
            seen.insert(key.clone());
        }
        unique_rev.push(candidate);
    }
    unique_rev.reverse();
    let new_keys: HashSet<String> = unique_rev
        .iter()
        .flat_map(|candidate| candidate.keys.iter().cloned())
        .collect();
    store.list.retain(|existing| {
        !(existing.operation == operation && existing.keys.iter().any(|key| new_keys.contains(key)))
    });
    for candidate in unique_rev {
        store.list.push(ScanCandidate {
            keys: candidate.keys,
            operation,
            identity: Some(candidate.identity),
        });
    }
    store.rebuild_index();
    count
}

/// 登记扫描器**实际产出**的精确路径。重复扫描同一路径会刷新对象身份；
/// 不同 operation 的登记并存，由删除请求显式选择匹配域。
///
/// 不接受空路径、根目录、符号链接/junction 或当前无法取得对象身份的路径。
/// 漏登记只会少删；登记一个宽根（尤其整个 AppData）不是本 API 的用途。
pub fn register_scan_candidates<I, P>(operation: ScanOperation, paths: I) -> usize
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    let mut parent_cache = HashMap::new();
    let mut prepared = Vec::new();
    for path in paths {
        if let Some(candidate) = prepare_candidate(path.as_ref(), &mut parent_cache) {
            prepared.push(candidate);
        }
    }
    persist_prepared_candidates(operation, prepared)
}

/// Windows junction/reparse point 检查；非 Windows 的符号链接由 safety 第 2 层处理。
pub fn path_is_reparse_point(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        std::fs::symlink_metadata(path)
            .map(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
            .unwrap_or(false)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// 删除执行端使用的内部操作域解析。只在路径命中**本次进程**登记的唯一
/// 操作时返回；同一精确路径被多个操作登记时返回 None，交由调用方 fail-closed
/// （None 的兼容分支仍会检查其它静态白名单，但不会携带客户端自证的 op）。
pub fn operation_for_registered_candidate(path: &Path) -> Option<ScanOperation> {
    let keys = candidate_keys(path);
    operation_for_keys(&keys)
}

/// 用已生成的候选键解析唯一操作域，供已经做过一次 canonicalize 的删除闸门复用。
pub(crate) fn operation_for_keys(keys: &[String]) -> Option<ScanOperation> {
    let store = candidates().read().unwrap_or_else(|e| e.into_inner());
    let matching = store.matching_indices(keys);
    let mut ops = matching
        .into_iter()
        .map(|position| store.list[position].operation);
    let first = ops.next()?;
    if ops.all(|op| op == first) {
        Some(first)
    } else {
        // 多操作域并不自动等于危险：执行端应改用“任意已登记域且身份未变”
        // 复核。这里保留 None 的旧语义，避免调用方误选其中一个域。
        None
    }
}

/// 执行端解析路径的登记状态。与 [`operation_for_registered_candidate`] 不同，
/// 同一路径被多个扫描器以相同对象身份登记时仍可执行；但完全未登记必须与
/// “多域无法唯一选择”区分开，不能统一退回到旧的宽白名单。
pub fn registered_candidate_present(path: &Path) -> bool {
    let keys = candidate_keys(path);
    let store = candidates().read().unwrap_or_else(|e| e.into_inner());
    !store.matching_indices(&keys).is_empty()
}

/// 通用扫描结果的来源登记。只登记扫描器实际返回的真实文件系统对象；
/// `uninstall:` / `uwp:` / 快照等伪路径由各自的身份链授权，不能进入此表。
/// 已存在登记的路径保持原操作域，避免 Windows 缓存/残留被通用域覆盖。
/// 返回本次实际新增的候选数（刷新已有同域对象不计入）。
/// 系统动作不是文件路径，不能调用 `Path::metadata` 或复用文件身份。
/// 只允许扫描器当前会生成的固定动作/已枚举快照标识；IPC 传入的任意
/// `docker:*` 标签不会因为前缀匹配而获得授权。
pub fn is_registered_system_action(raw: &str) -> bool {
    let allowed = raw == "docker:system-prune"
        || raw == "orbstack:system-clean"
        || raw.starts_with("com.apple.TimeMachine.");
    if !allowed {
        return false;
    }
    let store = candidates().read().unwrap_or_else(|e| e.into_inner());
    let keys = vec![raw.to_string()];
    store.matching_indices(&keys).into_iter().any(|position| {
        let candidate = &store.list[position];
        candidate.operation == ScanOperation::SystemAction
            && candidate.keys.iter().any(|k| k == raw)
    })
}

pub fn register_scan_item_paths<I, P>(paths: I) -> usize
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    let mut system_actions = Vec::new();
    let mut normal_paths = Vec::new();
    for path in paths {
        let path = path.as_ref();
        let raw = path.to_string_lossy();
        if raw == "docker:system-prune"
            || raw == "orbstack:system-clean"
            || raw.starts_with("com.apple.TimeMachine.")
        {
            system_actions.push(raw.into_owned());
            continue;
        }
        if raw.is_empty()
            || raw.starts_with("uninstall:")
            || raw.starts_with("uwp:")
            || raw.starts_with("snapshot:")
            || raw.starts_with("docker:")
            || raw.starts_with("orbstack:")
            || raw.starts_with("com.apple.TimeMachine.")
            || !path.is_absolute()
        {
            continue;
        }
        normal_paths.push(path.to_path_buf());
    }

    let mut registered = 0usize;
    if !system_actions.is_empty() {
        // 用无文件身份的候选记录保存精确动作名。这里只由扫描结果收尾
        // 调用，不能从删除请求回调。
        let mut store = candidates().write().unwrap_or_else(|e| e.into_inner());
        for raw in system_actions {
            store.list.retain(|c| {
                !(c.operation == ScanOperation::SystemAction && c.keys.iter().any(|k| k == &raw))
            });
            store.list.push(ScanCandidate {
                keys: vec![raw],
                identity: None,
                operation: ScanOperation::SystemAction,
            });
            registered += 1;
        }
        store.rebuild_index();
    }
    if normal_paths.is_empty() {
        return registered;
    }

    // 批量准备：父目录 canonicalize 缓存把 N 个文件级 realpath 降为目录级；
    // 一次持锁批量合并，避免逐路径扫描全量候选表的 O(N²) 退化和重复 stat。
    let mut parent_cache = HashMap::new();
    let mut prepared = Vec::with_capacity(normal_paths.len());
    for path in normal_paths {
        if let Some(candidate) = prepare_candidate(&path, &mut parent_cache) {
            prepared.push(candidate);
        }
    }
    if prepared.is_empty() {
        return registered;
    }

    let mut store = candidates().write().unwrap_or_else(|e| e.into_inner());
    let mut general_keys: HashSet<String> = HashSet::new();
    let mut registered_keys: HashSet<String> = HashSet::new();
    for candidate in store.list.iter() {
        for key in &candidate.keys {
            registered_keys.insert(key.clone());
            if candidate.operation == ScanOperation::General {
                general_keys.insert(key.clone());
            }
        }
    }
    let mut pending_keys: HashSet<String> = HashSet::new();
    let mut to_register = Vec::new();
    for candidate in prepared {
        let has_general = candidate
            .keys
            .iter()
            .any(|key| general_keys.contains(key) || pending_keys.contains(key));
        let has_any = candidate
            .keys
            .iter()
            .any(|key| registered_keys.contains(key) || pending_keys.contains(key));
        if has_general || !has_any {
            // 普通缓存/开发项目/重复文件没有中文 category 对应的稳定 operation；
            // 使用 AppCache 会错误暗示“可再生缓存”，因此新增 General 域。
            // 同一路径重新扫描必须刷新对象身份；若已有 Windows 专用域登记，
            // 则让专用扫描器负责身份刷新，通用收尾不覆盖也不重复插入。
            for key in &candidate.keys {
                pending_keys.insert(key.clone());
            }
            to_register.push(candidate);
        }
    }
    registered +=
        persist_prepared_candidates_locked(&mut store, ScanOperation::General, to_register);
    registered
}

/// 撤销一组精确路径的全部旧扫描登记。
///
/// 只用于“卸载未确认完成/需要重启”这种安全语义：同一路径可能同时有
/// AppResidual、AppCache 或 General 记录，若只删除专用域，通用出口在
/// operation=None 时仍可借用其他旧域重放。下一次真实扫描重新登记后可恢复。
pub fn revoke_candidates_for_paths<I, P>(paths: I)
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    let keys: Vec<Vec<String>> = paths
        .into_iter()
        .map(|path| candidate_keys(path.as_ref()))
        .collect();
    if keys.is_empty() {
        return;
    }
    let mut store = candidates().write().unwrap_or_else(|e| e.into_inner());
    store.list.retain(|candidate| {
        !keys
            .iter()
            .any(|expected| candidate.keys.iter().any(|key| expected.contains(key)))
    });
    store.rebuild_index();
}

/// 检查精确候选及扫描时对象身份。
///
/// `requested_operation=None` 仅用于兼容尚未传递 operation 的旧 GUI/CLI：
/// 它仍必须命中同一条精确候选，不能借中文 category 放权。一旦调用方提供
/// operation，就必须与登记域一致。
pub fn check_scan_candidate(
    path: &Path,
    requested_operation: Option<ScanOperation>,
) -> CandidateAdmission {
    let keys = candidate_keys(path);
    check_scan_candidate_with_keys(path, &keys, requested_operation)
}

/// 与 [`check_scan_candidate`] 语义一致，但复用调用方已解析的 canonical
/// 路径对应的候选键，避免安全闸门中重复 `realpath`。
pub(crate) fn check_scan_candidate_with_keys(
    path: &Path,
    keys: &[String],
    requested_operation: Option<ScanOperation>,
) -> CandidateAdmission {
    let store = candidates().read().unwrap_or_else(|e| e.into_inner());
    let matched = store.matching_indices(&keys);
    let any_registered = !matched.is_empty();
    // 先按原始词法键匹配；即使当前路径已是指向别处的链接，也必须取回
    // 原候选并执行链接/身份检查，不能用 canonical 目标键绕过。
    #[allow(clippy::unnecessary_map_or)] // is_none_or 需 Rust 1.82，项目 MSRV 1.77
    let matching: Vec<&ScanCandidate> = matched
        .into_iter()
        .map(|position| &store.list[position])
        .filter(|c| requested_operation.map_or(true, |op| c.operation == op))
        .collect();
    if matching.is_empty() {
        return if requested_operation.is_some() && any_registered {
            CandidateAdmission::OperationMismatch
        } else {
            CandidateAdmission::NotRegistered
        };
    }

    // 先看 link 自身：已登记对象变成悬空 symlink/junction 时，metadata
    // 可能返回 NotFound，但绝不能按“已消失”放行删除链接本身。
    match std::fs::symlink_metadata(path) {
        Ok(link_meta) if link_meta.file_type().is_symlink() || path_is_reparse_point(path) => {
            return CandidateAdmission::IdentityChanged
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // 链接和目标都不存在：没有可删除对象，执行层会发 SKIP。
            return CandidateAdmission::Allowed;
        }
        Err(_) => return CandidateAdmission::IdentityChanged,
    }

    // 路径存在但无法读取目标元数据则 fail-closed。
    let metadata = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(_) => return CandidateAdmission::IdentityChanged,
    };
    if path_is_reparse_point(path) {
        return CandidateAdmission::IdentityChanged;
    }
    let Some(current) = object_identity(path, &metadata) else {
        return CandidateAdmission::IdentityChanged;
    };

    // 同一路径可能被多个扫描器登记。只要某个同路径候选仍对应当前对象，
    // 就证明它确由本轮扫描产出；旧轮次的失效记录不应否决新扫描的有效登记。
    // 指定 operation 时仍只在该域内匹配，不能跨域借用。
    let mut saw_candidate = false;
    for candidate in matching {
        saw_candidate = true;
        if candidate.identity.as_ref() == Some(&current) {
            return CandidateAdmission::Allowed;
        }
    }
    if saw_candidate {
        CandidateAdmission::IdentityChanged
    } else {
        CandidateAdmission::NotRegistered
    }
}

/// staging rename 后，用原路径的扫描候选身份复核已经移动到 `staging` 的对象。
///
/// 返回 `None` 表示原路径没有扫描候选（例如 GC 清理自身 staging），调用方
/// 可使用旧的“删除前身份”逻辑；`Some(true/false)` 是明确的匹配结果。
/// 不能对原路径调用 [`check_scan_candidate`]：rename 后原路径已不存在，
/// 该函数会把 NotFound 当作“目标已消失”。
pub fn scan_candidate_identity_matches_staging(original: &Path, staging: &Path) -> Option<bool> {
    let keys = candidate_keys(original);
    let store = candidates().read().unwrap_or_else(|e| e.into_inner());
    let matching: Vec<&ScanCandidate> = store
        .matching_indices(&keys)
        .into_iter()
        .map(|position| &store.list[position])
        .filter(|c| c.identity.is_some())
        .collect();
    if matching.is_empty() {
        return None;
    }
    let metadata = std::fs::symlink_metadata(staging).ok()?;
    if metadata.file_type().is_symlink() || path_is_reparse_point(staging) {
        return Some(false);
    }
    let current = object_identity(staging, &metadata)?;
    Some(
        matching
            .iter()
            .filter_map(|c| c.identity.as_ref())
            .any(|expected| expected.same_file_after_rename(&current)),
    )
}

impl ObjectIdentity {
    /// rename 会更新 Unix ctime，因此移动后的对象只能使用稳定的设备/inode
    /// 进行比较。删除前的原路径仍由完整 `==`（含 ctime）检查替换。
    fn same_file_after_rename(&self, current: &Self) -> bool {
        #[cfg(unix)]
        {
            self.dev == current.dev && self.ino == current.ino
        }
        #[cfg(windows)]
        {
            self.volume_serial == current.volume_serial
                && self.file_index == current.file_index
                && self.creation_time == current.creation_time
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = current;
            false
        }
    }
}

/// 该操作域是否允许使用“实际枚举路径”授权。保留此函数供调用方做契约断言。
pub fn operation_allows_personal_data(op: ScanOperation) -> bool {
    op.is_large()
}

/// `windows_apps` 后续接线使用的窄 API：登记一个已由扫描器确认归属的
/// AppData 缓存目录或明确残留目录/文件。
///
/// `kind` 只允许 `"cache"` / `"residual"`；调用方仍须先完成应用归属、
/// DataProtected、运行中应用、聊天/配置数据库等检查。本函数额外拒绝
/// AppData 根、Local/Roaming/LocalLow 根和 home 根，防止误把宽根传入。
///
/// 建议 windows_apps 侧在产出每个 `ScanItem` 时调用：
/// `register_windows_app_candidate(path, WindowsAppCandidateKind::Cache)`，
/// 聚合项则对 `path` 与 `batch_paths` 的每个真实成员逐一调用。
pub fn register_windows_app_candidate(
    path: &Path,
    kind: WindowsAppCandidateKind,
) -> Result<(), String> {
    if !path.is_absolute() {
        return Err("Windows 应用候选必须是绝对路径".into());
    }
    let key = path_key_string(&normalize(path));
    let normalized = key.replace('/', "\\");
    let lower = normalized.to_ascii_lowercase();
    const FORBIDDEN_SUFFIXES: &[&str] = &[
        "\\appdata",
        "\\appdata\\local",
        "\\appdata\\roaming",
        "\\appdata\\locallow",
        "\\appdata\\local\\packages",
    ];
    if FORBIDDEN_SUFFIXES
        .iter()
        .any(|suffix| lower.ends_with(suffix))
    {
        return Err("禁止把整个 AppData 或其容器根注册为删除候选".into());
    }
    if let Some(home) = dirs::home_dir() {
        if path_component_key_for(path, true) == path_component_key_for(&home, true) {
            return Err("禁止把用户主目录注册为应用删除候选".into());
        }
    }
    let operation = match kind {
        WindowsAppCandidateKind::Cache => ScanOperation::AppCache,
        WindowsAppCandidateKind::Residual => ScanOperation::AppResidual,
    };
    if register_scan_candidates(operation, [path]) == 1 {
        Ok(())
    } else {
        Err("候选不存在、是链接或无法取得稳定身份，未登记".into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsAppCandidateKind {
    Cache,
    Residual,
}

/// 供非 Windows 测试验证窄根约束：传入 home 与候选路径，判断它是否只是
/// AppData 容器根本身。不访问文件系统。
pub fn is_forbidden_windows_appdata_root(home: &Path, path: &Path) -> bool {
    let under_home = {
        let home_key = path_component_key_for(home, true);
        let path_key = path_component_key_for(path, true);
        !home_key.is_empty()
            && path_key.len() >= home_key.len()
            && home_key.iter().zip(path_key.iter()).all(|(a, b)| a == b)
    };
    if !under_home {
        return false;
    }
    let home_key = path_component_key_for(home, true);
    let path_key = path_component_key_for(path, true);
    let rel_components = &path_key[home_key.len()..];
    let rel = rel_components.join("/").to_ascii_lowercase();
    matches!(
        rel.as_str(),
        "appdata" | "appdata/local" | "appdata/roaming" | "appdata/locallow"
    )
}

/// 词法规范化：消解 `.` 与可消解的 `..`，不访问文件系统、不解析符号链接。
/// 符号链接由 `safety.rs` 第 2 层单独处理，这里只保证组件比较不被 `..` 骗过。
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                // 只在能确认上一级是普通组件时回退；不能拿它越出根边界。
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn add_root(list: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !candidate.as_os_str().is_empty() && !list.contains(&candidate) {
        list.push(candidate);
    }
}

/// 声明一个扫描根。扫描器应在枚举之前调用；重复注册无害。
///
/// 同时登记词法形态与 `canonicalize()` 后的形态 —— macOS 上 `/var/folders/...`
/// 的规范形态是 `/private/var/folders/...`，只存一种会让真实扫描结果匹配不上。
pub fn register_root(root: &Path) {
    let lexical = normalize(root);
    let canonical = root.canonicalize().ok();
    let mut list = roots().write().unwrap_or_else(|e| e.into_inner());
    add_root(&mut list, lexical.clone());

    // macOS 上 /var、/tmp 分别是 /private/var、/private/tmp 的符号链接。
    // 若注册时目录尚不存在（测试里先注册再造目录是常态），canonicalize
    // 会失败，此时只登记词法形态，扫描结果 canonical 后的
    // `/private/var/folders/...` 就永远匹配不上 —— 表现为「明明注册了根
    // 却仍被闸门拒绝」。这里显式补一份 /private 变体，不依赖文件系统状态。
    for (link, real) in [("/var", "/private/var"), ("/tmp", "/private/tmp")] {
        if let Ok(rel) = lexical.strip_prefix(link) {
            add_root(&mut list, Path::new(real).join(rel));
        }
    }

    if let Some(c) = canonical {
        add_root(&mut list, c);
    }
}

/// 平台无关的路径组件键。
///
/// Windows 的 `canonicalize()` 返回 `\\?\C:\...` verbatim 前缀，而注册表 /
/// `dirs::home_dir()` 给的是 `C:\...`；两者的 `Component::Prefix` 不相等，
/// 直接按 `Path::components()` 比较会让「扫描根准入」「home 黑名单」这类
/// 组件级前缀判定在 Windows 上**整体失效**（曾表现为第 8 层恒 false）。
/// 这里统一：归一分隔符、剥掉 verbatim 前缀、Windows 下大小写不敏感。
///
/// `windows_style` 由入参传入而非 `cfg!`，这样 Windows 分支在开发机上也能真跑。
pub(crate) fn path_component_key_for(path: &Path, windows_style: bool) -> Vec<String> {
    let raw = path.to_string_lossy().replace('\\', "/");
    let stripped = raw.strip_prefix("//?/").unwrap_or(raw.as_str());
    stripped
        .split('/')
        .filter(|c| !c.is_empty())
        .map(|c| {
            if windows_style {
                c.to_ascii_lowercase()
            } else {
                c.to_string()
            }
        })
        .collect()
}

pub(crate) fn path_component_key(path: &Path) -> Vec<String> {
    path_component_key_for(path, cfg!(target_os = "windows"))
}

/// 平台无关的字符串键：归一分隔符并剥掉 Windows verbatim 前缀，
/// 保留前导 `/` 与盘符，供仍按字符串前缀匹配的准入表使用。
pub(crate) fn path_key_string(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    raw.strip_prefix("//?/").unwrap_or(&raw).to_string()
}

/// 把 `canonicalize()` 返回的 `\\?\C:\...` 还原成普通盘符路径。
///
/// 只剥盘符形态（第三个字符是盘符、第四个是冒号）；`\\?\UNC\...` 保持原样，
/// 避免造出一个根本不存在的路径。下游凡是按 `Path::starts_with` / 组件比较的
/// 判定，都要求 canonical 与 home 有同一形态的 Prefix。
pub(crate) fn strip_verbatim(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    match s.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        _ => p,
    }
}

/// `path == root` 或 `path` 位于 `root` 之下（组件级，跨平台）。
/// 用组件而不是裸字符串 `starts_with`，避免 `CachesEvil` 命中 `Caches`。
pub(crate) fn path_is_under_key(path: &Path, root: &Path) -> bool {
    let p = path_component_key(path);
    let r = path_component_key(root);
    !r.is_empty() && p.len() >= r.len() && r.iter().zip(p.iter()).all(|(a, b)| a == b)
}

fn components_under(path: &Path, root: &Path) -> bool {
    path_is_under_key(path, root)
}

/// 路径是否落在任何已声明的扫描根下（fail-closed：无根注册时恒 false）。
pub fn is_vetted(path: &Path) -> bool {
    let lexical = normalize(path);
    let canonical = path.canonicalize().ok().map(strip_verbatim);
    let list = roots().read().unwrap_or_else(|e| e.into_inner());
    // 路径存在时只认真实路径：若中间组件被替换成 junction/符号链接，
    // 词法路径仍可能位于旧根内，但 canonical 目标已经越界。路径不存在时
    // 删除只会得到“已消失”，保留词法匹配以兼容 /var -> /private/var 等别名。
    if let Some(real) = canonical.as_deref() {
        list.iter().any(|root| components_under(real, root))
    } else {
        list.iter().any(|root| components_under(&lexical, root))
    }
}

/// 标准可清理根（A-07b / CORE-10）：只登记**明确属于可清理范围**的根，
/// 即已知工具缓存 / 应用数据目录；绝不把整个 `$HOME` 注册进来 —— 那样等于
/// 把准入制退化成原来的纯黑名单，§6.1 的 fail-closed 收敛就白做了。
///
/// Downloads / Desktop / Documents / 项目目录属于**用户数据**而非可再生缓存，
/// 已从本表移出，改由「大文件」类目按需登记，见 [`LARGE_FILE_HOME_ROOTS`]。
/// 抽成常量是为了能直接断言口径，且不受进程内全局注册表的并行测试干扰。
const STANDARD_HOME_ROOTS: &[&str] = &[
    "Library/Caches",
    "Library/Application Support",
    "Library/Containers",
    "Library/Group Containers",
    "Library/Logs",
    "Library/Preferences",
    "Library/Saved Application State",
    "Library/HTTPStorages",
    "Library/Developer",
    ".cache",
    ".npm",
    ".yarn",
    ".cargo",
    ".gradle",
    ".m2",
    ".pub-cache",
    ".nuget",
    "go",
];

/// CORE-10：「大文件 / 大目录」类目专用的准入根。
///
/// 这些是用户数据目录，不是可再生缓存根。它们只在
/// `LargeFileScanner::scan()` 运行时登记（谁枚举谁声明），且删除仍要求
/// 用户在大文件视图里**主动勾选** —— 第 8 层只做来源准入，不代替用户选择。
/// 常驻登记会让其它类目也顺带获得这些根的删除许可，把准入面放大。
const LARGE_FILE_HOME_ROOTS: &[&str] = &[
    "Downloads",
    "Desktop",
    "Documents",
    "Videos",
    "Movies",
    "workspace",
    "projects",
    "dev",
    "Development",
];

/// 注册 CLI 扫描入口的一组**标准可清理根**（A-07b）。
///
/// 各扫描器若枚举了表外的根，应在自己的 `scan()` 里追加 [`register_root`]
/// 或 [`register_large_file_roots`]；漏注册只会少删，不会误删。
pub fn register_standard_scan_roots() {
    if let Some(home) = dirs::home_dir() {
        for rel in STANDARD_HOME_ROOTS {
            register_root(&home.join(rel));
        }
    }
    for p in [
        "/Library/Caches",
        "/Library/Developer",
        "/Applications",
        "/tmp",
        "/private/tmp",
        "/var/tmp",
    ] {
        register_root(Path::new(p));
    }
    register_root(&std::env::temp_dir());
}

/// CORE-10：由大文件扫描器**按需**声明用户数据根。
///
/// 不在 [`register_standard_scan_roots`] 里常驻登记：其它类目的扫描器没有
/// 枚举这些根，也不该获得它们的删除许可。`home` 由调用方传入，测试可用
/// 临时 HOME 验证而不依赖进程环境。
pub fn register_large_file_roots(home: &Path) {
    let mut list = large_file_scan_roots()
        .write()
        .unwrap_or_else(|e| e.into_inner());
    for rel in LARGE_FILE_HOME_ROOTS {
        let root = home.join(rel);
        // 保留旧 API 的“扫描根已声明”语义；最终删除仍由 safety 第 8 层
        // 的精确候选检查收紧，不会只凭 is_vetted 放行个人数据。
        register_root(&root);
        add_root(&mut list, normalize(&root));
    }
}

fn large_file_scan_roots() -> &'static RwLock<Vec<PathBuf>> {
    LARGE_FILE_SCAN_ROOTS.get_or_init(|| RwLock::new(Vec::new()))
}

/// 路径是否位于大文件扫描器声明的用户数据目录内。**仅用于扫描范围/诊断**，
/// 不是删除授权；删除必须命中 [`register_scan_candidates`] 的精确候选。
pub fn is_within_large_file_scan_root(path: &Path) -> bool {
    let lexical = normalize(path);
    let canonical = path.canonicalize().ok().map(strip_verbatim);
    let list = large_file_scan_roots()
        .read()
        .unwrap_or_else(|e| e.into_inner());
    list.iter().any(|root| {
        components_under(&lexical, root)
            || canonical
                .as_deref()
                .is_some_and(|c| components_under(c, root))
    })
}

/// Windows Known Folder 真实路径（含 OneDrive 接管/其他盘重定向）。
/// `dirs` 在 Windows 上通过 `SHGetKnownFolderPath` 解析，而不是拼接
/// `%USERPROFILE%`；非 Windows 返回 None，主目录递归已覆盖对应目录。
pub fn redirected_large_file_known_folders() -> Vec<PathBuf> {
    let mut folders = Vec::new();
    for path in [
        dirs::download_dir(),
        dirs::desktop_dir(),
        dirs::document_dir(),
        dirs::video_dir(),
    ]
    .into_iter()
    .flatten()
    {
        if path.is_absolute() && !folders.contains(&path) {
            folders.push(path);
        }
    }
    folders
}

/// 大文件扫描的额外根：Known Folder 只在位于当前 home 之外时追加，
/// 避免重复遍历；其他盘重定向目录本身必须是绝对路径。
pub fn additional_large_file_scan_roots(home: &Path) -> Vec<PathBuf> {
    if crate::scanner::has_scan_home_override_for_e2e() {
        // E2E 的 home 是隔离目录；不能再通过真实 Known Folder API 把
        // 开发者 Desktop/Documents 等加入只读扫描或候选注册。
        return Vec::new();
    }
    redirected_large_file_known_folders()
        .into_iter()
        .filter(|p| !path_is_under_key(p, home))
        .collect()
}

/// 当前已注册的准入根快照（诊断/测试用）。
pub fn registered_roots() -> Vec<PathBuf> {
    roots().read().unwrap_or_else(|e| e.into_inner()).clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    // 注册表是进程内全局状态，测试并行执行。**不允许**在用例里 clear：
    // 那会随机抹掉别的用例刚注册的根，制造不稳定测试。每个用例用自己
    // 的唯一根，累加注册互不干扰。
    fn unique_root(tag: &str) -> PathBuf {
        Path::new("/__maclean_provenance_test__").join(tag)
    }

    #[test]
    fn unregistered_path_is_never_vetted() {
        assert!(!is_vetted(
            &unique_root("never_registered").join("sub/file")
        ));
    }

    #[test]
    fn component_prefix_rejects_sibling_with_same_string_prefix() {
        let root = unique_root("caches");
        register_root(&root);
        assert!(is_vetted(&root.join("foo/bar")));
        assert!(is_vetted(&root));

        let mut sibling = root.clone().into_os_string();
        sibling.push("Evil");
        assert!(!is_vetted(&PathBuf::from(sibling).join("foo")));
        assert!(!is_vetted(Path::new("/__maclean_provenance_test__")));
    }

    #[test]
    fn parent_dir_cannot_escape_root() {
        let root = unique_root("escape");
        register_root(&root);
        assert!(!is_vetted(Path::new(
            "/__maclean_provenance_test__/escape/../other/file"
        )));
        assert!(!is_vetted(Path::new(
            "/__maclean_provenance_test__/other/file"
        )));
    }

    #[test]
    fn multiple_roots_are_all_checked() {
        let a = unique_root("root-a");
        let b = unique_root("root-b");
        register_root(&a);
        register_root(&b);
        assert!(is_vetted(&a.join("one")));
        assert!(is_vetted(&b.join("two")));
        assert!(!is_vetted(&unique_root("root-c").join("three")));
    }

    #[test]
    fn macos_private_var_alias_covers_root_that_does_not_exist_yet() {
        // 回归：注册时目录不存在 → canonicalize 失败 → 只登记 /var 词法形态，
        // 扫描结果的 /private/var 规范形态匹配不上，闸门把正常项全拦下。
        let root = Path::new("/var/folders/zz/__maclean_missing_root_2026__");
        register_root(root);
        assert!(is_vetted(Path::new(
            "/private/var/folders/zz/__maclean_missing_root_2026__/sub/file"
        )));
    }

    #[test]
    fn standard_roots_registration_is_not_empty() {
        register_standard_scan_roots();
        assert!(!registered_roots().is_empty());
    }

    // ---------- CORE-10：准入根口径与文档一致 ----------

    #[test]
    fn c10_standard_roots_exclude_user_data_directories() {
        // 表本身的口径：标准根只含可再生缓存 / 应用数据根，两张表不重叠。
        for r in STANDARD_HOME_ROOTS {
            assert!(
                !LARGE_FILE_HOME_ROOTS.contains(r),
                "用户数据根混进了标准准入根表: {r}"
            );
        }
        // registered_roots() 快照与文档口径一致：表内每一项都确实登记了。
        // 只断言「在快照里」，不受其它用例并行追加注册的干扰。
        register_standard_scan_roots();
        let snap = registered_roots();
        let home = dirs::home_dir().unwrap_or_default();
        for rel in STANDARD_HOME_ROOTS {
            assert!(
                snap.iter().any(|p| p == &home.join(rel)),
                "标准根表里的 {rel} 没出现在 registered_roots() 快照中"
            );
        }
    }

    #[test]
    fn c10_large_file_roots_are_registered_on_demand() {
        // 用不存在的唯一假 home：真实 /tmp 已被标准表注册，is_vetted 会
        // 放行 /tmp 下的一切，用它会把断言掩盖掉。
        let home = Path::new("/__maclean_c10_probe__");
        let target = home.join("Downloads/big.dmg");
        assert!(!is_vetted(&target), "标准根不该覆盖用户数据目录");
        register_large_file_roots(home);
        assert!(is_vetted(&target), "大文件类目按需注册后应放行");
        assert!(is_vetted(&home.join("Documents/report.pdf")));
        assert!(
            !is_vetted(&home.join("NeverDeclared/never.declared")),
            "未声明的目录仍应 fail-closed"
        );
    }

    fn unique_existing_dir(tag: &str) -> PathBuf {
        let unique = format!(
            "maclean_win_r03_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&root).expect("create test directory");
        root
    }

    #[test]
    fn exact_candidate_allows_only_matching_operation_and_identity() {
        let root = unique_existing_dir("exact");
        let file = root.join("video.mp4");
        std::fs::write(&file, b"scan snapshot").unwrap();
        assert_eq!(
            check_scan_candidate(&file, Some(ScanOperation::LargeFile)),
            CandidateAdmission::NotRegistered
        );
        assert_eq!(
            register_scan_candidates(ScanOperation::LargeFile, [&file]),
            1
        );
        assert_eq!(
            check_scan_candidate(&file, Some(ScanOperation::LargeFile)),
            CandidateAdmission::Allowed
        );
        assert_eq!(
            check_scan_candidate(&file, Some(ScanOperation::AppCache)),
            CandidateAdmission::OperationMismatch
        );

        // 同一路径替换为另一个对象后，扫描时身份失效。先创建替换对象再
        // rename 覆盖，避免删除后立即重建导致文件系统复用同一个 inode。
        let replacement = root.join("replacement-source.bin");
        std::fs::write(&replacement, b"replacement").unwrap();
        std::fs::rename(&replacement, &file).unwrap();
        assert_eq!(
            check_scan_candidate(&file, Some(ScanOperation::LargeFile)),
            CandidateAdmission::IdentityChanged
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn staging_identity_distinguishes_scanned_object_from_replacement() {
        let root = unique_existing_dir("staging-identity");
        let original = root.join("cache-dir");
        let staged_a = root.join("staged-a");
        let replacement = root.join("replacement-b");
        std::fs::create_dir(&original).unwrap();
        std::fs::write(original.join("a.bin"), b"A").unwrap();
        assert_eq!(
            register_scan_candidates(ScanOperation::General, [&original]),
            1
        );

        std::fs::rename(&original, &staged_a).unwrap();
        assert_eq!(
            scan_candidate_identity_matches_staging(&original, &staged_a),
            Some(true),
            "rename 不应改变扫描对象身份"
        );

        // 原路径出现 B，staging 中仍是 A。对原路径查询已不存在，不能用
        // NotFound 的 Allowed；必须直接比较 staging 与扫描快照。
        std::fs::create_dir(&original).unwrap();
        std::fs::write(original.join("b.bin"), b"B").unwrap();
        assert_eq!(
            scan_candidate_identity_matches_staging(&original, &staged_a),
            Some(true),
            "staging 仍是 A，B 出现在原路径不改变 A 的身份"
        );
        std::fs::rename(&original, &replacement).unwrap();
        assert_eq!(
            scan_candidate_identity_matches_staging(&original, &replacement),
            Some(false),
            "B 不得被误认为扫描时的 A"
        );
        assert_eq!(
            scan_candidate_identity_matches_staging(&original, &root.join("missing")),
            None
        );

        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn replaced_symlink_cannot_escape_registered_lexical_candidate() {
        use std::os::unix::fs::symlink;

        let root = unique_existing_dir("symlink");
        let original = root.join("cache");
        let outside = root.join("outside");
        std::fs::create_dir(&original).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("keep.txt"), b"keep").unwrap();
        assert_eq!(
            register_scan_candidates(ScanOperation::AppCache, [&original]),
            1
        );

        std::fs::remove_dir(&original).unwrap();
        symlink(&outside, &original).unwrap();
        assert_eq!(
            check_scan_candidate(&original, Some(ScanOperation::AppCache)),
            CandidateAdmission::IdentityChanged
        );
        let decision = crate::safety::gate_decision_with_operation(
            &original.to_string_lossy(),
            "GPUCache",
            Some("app_cache"),
        );
        assert!(matches!(decision, crate::safety::SafetyCheck::Danger(_)));
        assert!(outside.join("keep.txt").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn appdata_container_roots_are_rejected_but_narrow_cache_can_register() {
        let home = Path::new(r"C:\Users\Bob");
        for rel in [
            r"AppData",
            r"AppData\Local",
            r"AppData\Roaming",
            r"AppData\LocalLow",
        ] {
            let candidate = PathBuf::from(format!(r"C:\Users\Bob\{rel}"));
            assert!(
                is_forbidden_windows_appdata_root(home, &candidate),
                "{rel} 是容器根，不得注册; home={home:?} candidate={candidate:?} home_key={:?} path_key={:?}",
                path_component_key_for(home, true),
                path_component_key_for(&candidate, true),
            );
        }
        assert!(!is_forbidden_windows_appdata_root(
            home,
            Path::new(r"C:\Users\Bob\AppData\Local\Vendor\Cache")
        ));

        let root = unique_existing_dir("cache");
        let cache = root.join("VendorCache");
        std::fs::create_dir(&cache).unwrap();
        assert_eq!(
            register_windows_app_candidate(&cache, WindowsAppCandidateKind::Cache),
            Ok(())
        );
        assert_eq!(
            check_scan_candidate(&cache, Some(ScanOperation::AppCache)),
            CandidateAdmission::Allowed
        );
        // 精确候选不是父根：未登记的任意子文件/兄弟目录不能删除。
        assert_eq!(
            check_scan_candidate(
                &cache.join("unregistered.bin"),
                Some(ScanOperation::AppCache)
            ),
            CandidateAdmission::NotRegistered
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn windows_path_keys_are_component_wise_and_case_insensitive() {
        let a = Path::new(r"C:\Users\Bob\AppData\Local\Vendor\Cache");
        let b = Path::new(r"\\?\c:/users/bob/appdata/local/vendor/cache");
        assert_eq!(
            path_component_key_for(a, true),
            path_component_key_for(b, true)
        );
        assert!(path_is_under_key(
            a,
            Path::new(r"C:\Users\Bob\AppData\Local\Vendor")
        ));
        assert!(!path_is_under_key(
            Path::new(r"C:\Users\Bob\AppData\Local\VendorEvil\Cache"),
            Path::new(r"C:\Users\Bob\AppData\Local\Vendor")
        ));
    }

    #[test]
    fn batch_item_registration_refreshes_identity() {
        let root = unique_existing_dir("batch_items");
        let nested = root.join("cache/deep");
        std::fs::create_dir_all(&nested).unwrap();
        let mut paths = Vec::new();
        for index in 0..64 {
            let path = nested.join(format!("item-{index:02}.bin"));
            std::fs::write(&path, format!("payload-{index}")).unwrap();
            paths.push(path);
        }
        assert_eq!(register_scan_item_paths(paths.clone()), paths.len());
        for path in &paths {
            assert_eq!(
                check_scan_candidate(path, Some(ScanOperation::General)),
                CandidateAdmission::Allowed,
                "批量登记后的成员必须能通过准入检查: {}",
                path.display()
            );
        }
        let replaced = &paths[0];
        std::fs::write(replaced, b"replacement-with-different-size").unwrap();
        assert_eq!(register_scan_item_paths(paths.clone()), paths.len());
        assert_eq!(
            check_scan_candidate(replaced, Some(ScanOperation::General)),
            CandidateAdmission::Allowed,
            "同路径重新扫描必须刷新对象身份"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn redirected_known_folders_are_absolute_and_deduplicated() {
        let home = Path::new("C:/Users/Bob");
        let roots = additional_large_file_scan_roots(home);
        let mut unique = roots.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(roots.len(), unique.len());
        assert!(roots.iter().all(|path| path.is_absolute()));
    }

    #[test]
    fn candidate_snapshot_roundtrip_preserves_keys_and_identity() {
        let root = unique_existing_dir("snapshot");
        let path = root.join("model.bin");
        std::fs::write(&path, b"payload").unwrap();
        let mut cache = HashMap::new();
        let prepared = prepare_candidate(&path, &mut cache).unwrap();
        let original = ScanCandidate {
            keys: prepared.keys.clone(),
            operation: ScanOperation::LargeFile,
            identity: Some(prepared.identity.clone()),
        };

        let raw = encode_candidate_snapshot(&[original.clone()]).unwrap();
        let decoded = decode_candidate_snapshot(&raw).unwrap();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].operation, ScanOperation::LargeFile);
        assert_eq!(decoded[0].keys, original.keys);
        assert_eq!(decoded[0].identity, original.identity);

        // 非系统动作缺少对象身份时不可恢复，避免退化成仅凭路径放行。
        let missing_identity = ScanCandidate {
            keys: original.keys.clone(),
            operation: ScanOperation::LargeFile,
            identity: None,
        };
        let raw = encode_candidate_snapshot(&[missing_identity]).unwrap();
        assert!(decode_candidate_snapshot(&raw).unwrap().is_empty());

        assert!(decode_candidate_snapshot(r#"{"version":99,"candidates":[]}"#).is_err());
        let _ = std::fs::remove_dir_all(root);
    }
}
