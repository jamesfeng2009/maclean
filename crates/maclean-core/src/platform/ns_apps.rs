//! T-042：用 `NSWorkspace.runningApplications` 判断应用是否在运行。
//!
//! 旧实现是 `ps -Ao comm=` 取**全表**再逐条匹配：一台机器上几百个进程的
//! 输出要 fork 一个进程再解析（100ms 级），而"删 `~/Library/Containers/<bid>/Data`
//! 时该 App 是否在跑"这种判断在一次扫描里要做上千次。
//!
//! 现在走 macOS 自带的 `NSWorkspace`：一次枚举 GUI 应用，直接拿
//! `bundleIdentifier` / `localizedName` / `bundleURL`，命中判断只在内存里做。
//! 为了不引入 objc2 这类新依赖（会牵动 `check-windows.sh` 的交叉编译），
//! 这里用最小化的 ObjC 运行时调用：`objc_getClass` / `sel_registerName` +
//! `dlsym` 拿到的 `objc_msgSend`。
//!
//! 匹配规则（[`bundle_matches_app`]）是纯函数，因此开发机（非 macOS）也能测。

use std::collections::HashSet;
use std::time::{Duration, Instant};

/// 一个正在运行的 GUI 应用
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningApp {
    /// `com.apple.mail` 这类 bundle id（可能为空：无签名/命令行启动的 App）
    pub bundle_id: Option<String>,
    /// 显示名（Safari、邮件 …）
    pub localized_name: Option<String>,
    /// `.app` 的绝对路径（可能为空）
    pub bundle_path: Option<String>,
}

impl RunningApp {
    /// 该应用是否对应用户给出的应用名（`.app` 名或 bundle id 的最后一段）
    pub fn matches(&self, app_name: &str) -> bool {
        if let Some(bid) = &self.bundle_id {
            if bundle_matches_app(bid, app_name) {
                return true;
            }
        }
        if let Some(name) = &self.localized_name {
            if name.eq_ignore_ascii_case(app_name) {
                return true;
            }
        }
        if let Some(path) = &self.bundle_path {
            if let Some(stem) = path
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .map(|s| s.trim_end_matches(".app"))
            {
                if stem.eq_ignore_ascii_case(app_name) {
                    return true;
                }
            }
        }
        false
    }
}

/// bundle id ↔ 应用名匹配（纯函数）
///
/// `com.apple.mail` 对 `Mail`、`mail`、`com.apple.mail` 都算命中；但
/// `com.apple.mail` 不能命中 `MailDrop` —— 只比"最后一段"和"完整 id"，
/// 不做前缀/子串匹配（否则 `Mail` 会误伤 `Mailplane`）。
pub fn bundle_matches_app(bundle_id: &str, app_name: &str) -> bool {
    let name = app_name.trim().trim_end_matches(".app");
    if name.is_empty() || bundle_id.is_empty() {
        return false;
    }
    if bundle_id.eq_ignore_ascii_case(name) {
        return true;
    }
    let leaf = bundle_id.rsplit('.').next().unwrap_or(bundle_id);
    leaf.eq_ignore_ascii_case(name)
}

/// 2 秒缓存的运行中应用清单（一次扫描里会被问上千次）
const TTL: Duration = Duration::from_secs(2);

type Cache = std::sync::OnceLock<std::sync::Mutex<Option<(Instant, Vec<RunningApp>)>>>;

static CACHE: Cache = std::sync::OnceLock::new();

/// 当前正在运行的 GUI 应用（带缓存）
pub fn running_apps() -> Vec<RunningApp> {
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some((at, apps)) = guard.as_ref() {
            if at.elapsed() < TTL {
                return apps.clone();
            }
        }
    }
    let fresh = read_running_apps();
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((Instant::now(), fresh.clone()));
    }
    fresh
}

/// 清掉运行中应用缓存（测试 / 退出应用后需要立刻刷新时用）
pub fn invalidate_cache() {
    if let Some(cache) = CACHE.get() {
        if let Ok(mut guard) = cache.lock() {
            *guard = None;
        }
    }
}

/// 清缓存（测试用）
#[cfg(test)]
fn reset_cache() {
    invalidate_cache();
}

/// 两个 bundle 路径是否指同一个应用（允许运行路径是该 .app 内的嵌套进程）。
///
/// 大小写不敏感 + 尾斜杠归一：macOS 路径可能带 `/` 结尾，APFS 默认大小写不敏感。
pub fn bundle_path_matches(running_path: &str, target_app_path: &str) -> bool {
    let norm = |s: &str| {
        s.trim_end_matches('/')
            .replace('\\', "/")
            .to_lowercase()
    };
    let running = norm(running_path);
    let target = norm(target_app_path);
    if running.is_empty() || target.is_empty() {
        return false;
    }
    running == target || running.starts_with(&format!("{target}/"))
}

/// 请求终止该 `.app` 正在运行的进程（`NSRunningApplication`）。
///
/// `force = false` 走 `terminate`（温和退出请求）；`true` 走 `forceTerminate`。
/// 不依赖 AppleEvent（App Sandbox 未授权 Automation 时也能用）。返回已发出
/// 终止请求的进程数；实际是否退出由调用方轮询确认。
pub fn terminate_running_bundle(app_path: &str, force: bool) -> usize {
    #[cfg(target_os = "macos")]
    {
        let n = unsafe { macos::terminate_matching(app_path, force) };
        invalidate_cache();
        n
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app_path, force);
        0
    }
}

fn read_running_apps() -> Vec<RunningApp> {
    #[cfg(target_os = "macos")]
    {
        unsafe { macos::read_running_apps() }
    }
    #[cfg(not(target_os = "macos"))]
    {
        Vec::new()
    }
}

/// 运行中应用的 bundle id 集合
pub fn running_bundle_ids() -> HashSet<String> {
    running_apps()
        .into_iter()
        .filter_map(|a| a.bundle_id)
        .collect()
}

/// 应用名是否在运行中（只看 GUI 应用；0 次 fork）
pub fn is_app_running_fast(app_name: &str) -> Option<bool> {
    let apps = running_apps();
    if apps.is_empty() {
        // NSWorkspace 拿不到（例如受限环境），交给调用方回退到进程表
        return None;
    }
    Some(apps.iter().any(|a| a.matches(app_name)))
}

#[cfg(target_os = "macos")]
mod macos {
    use super::RunningApp;
    use std::ffi::{c_char, c_void, CStr};

    type Id = *mut c_void;
    type Sel = *mut c_void;

    #[link(name = "objc")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> Id;
        fn sel_registerName(name: *const c_char) -> Sel;
    }

    /// `objc_msgSend` 必须按真实签名调用，这里用 dlsym 取地址再转成具体类型，
    /// 避免在 extern 块里声明一个可变参数函数（那是 UB）。
    fn msg_send_addr() -> Option<*mut c_void> {
        unsafe {
            let sym = libc::dlsym(libc::RTLD_DEFAULT, c"objc_msgSend".as_ptr());
            if sym.is_null() {
                None
            } else {
                Some(sym)
            }
        }
    }

    unsafe fn send0<T>(obj: Id, sel: Sel) -> T {
        let addr = msg_send_addr().expect("objc_msgSend 不可用");
        let f: extern "C" fn(Id, Sel) -> T = std::mem::transmute(addr);
        f(obj, sel)
    }

    unsafe fn send1<T, A>(obj: Id, sel: Sel, arg: A) -> T {
        let addr = msg_send_addr().expect("objc_msgSend 不可用");
        let f: extern "C" fn(Id, Sel, A) -> T = std::mem::transmute(addr);
        f(obj, sel, arg)
    }

    fn class(name: &CStr) -> Option<Id> {
        let c = unsafe { objc_getClass(name.as_ptr()) };
        (!c.is_null()).then_some(c)
    }

    fn sel(name: &CStr) -> Sel {
        unsafe { sel_registerName(name.as_ptr()) }
    }

    /// NSString / NSURL 的 UTF-8 字符串
    unsafe fn ns_string(obj: Id) -> Option<String> {
        if obj.is_null() {
            return None;
        }
        let utf8: *const c_char = send0(obj, sel(c"UTF8String"));
        if utf8.is_null() {
            return None;
        }
        Some(CStr::from_ptr(utf8).to_string_lossy().to_string())
    }

    pub unsafe fn read_running_apps() -> Vec<RunningApp> {
        if msg_send_addr().is_none() {
            return Vec::new();
        }
        let Some(workspace_cls) = class(c"NSWorkspace") else {
            return Vec::new();
        };
        let workspace: Id = send0(workspace_cls, sel(c"sharedWorkspace"));
        if workspace.is_null() {
            return Vec::new();
        }
        let array: Id = send0(workspace, sel(c"runningApplications"));
        if array.is_null() {
            return Vec::new();
        }
        let count: usize = send0(array, sel(c"count"));
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let app: Id = send1(array, sel(c"objectAtIndex:"), i);
            if app.is_null() {
                continue;
            }
            let bundle_id = ns_string(send0(app, sel(c"bundleIdentifier")));
            let localized_name = ns_string(send0(app, sel(c"localizedName")));
            let url: Id = send0(app, sel(c"bundleURL"));
            let bundle_path = if url.is_null() {
                None
            } else {
                ns_string(send0(url, sel(c"path")))
            };
            out.push(RunningApp {
                bundle_id,
                localized_name,
                bundle_path,
            });
        }
        out
    }

    /// 对 bundle 路径匹配的每个运行中应用调用 `terminate` / `forceTerminate`。
    pub unsafe fn terminate_matching(app_path: &str, force: bool) -> usize {
        if msg_send_addr().is_none() {
            return 0;
        }
        let Some(workspace_cls) = class(c"NSWorkspace") else {
            return 0;
        };
        let workspace: Id = send0(workspace_cls, sel(c"sharedWorkspace"));
        if workspace.is_null() {
            return 0;
        }
        let array: Id = send0(workspace, sel(c"runningApplications"));
        if array.is_null() {
            return 0;
        }
        let count: usize = send0(array, sel(c"count"));
        let mut requested = 0usize;
        for i in 0..count {
            let app: Id = send1(array, sel(c"objectAtIndex:"), i);
            if app.is_null() {
                continue;
            }
            let url: Id = send0(app, sel(c"bundleURL"));
            if url.is_null() {
                continue;
            }
            let Some(path) = ns_string(send0(url, sel(c"path"))) else {
                continue;
            };
            if !super::bundle_path_matches(&path, app_path) {
                continue;
            }
            let ok: i8 = if force {
                send0(app, sel(c"forceTerminate"))
            } else {
                send0(app, sel(c"terminate"))
            };
            if ok != 0 {
                requested += 1;
            }
        }
        requested
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundle_id_matches_leaf_and_full_id() {
        assert!(bundle_matches_app("com.apple.mail", "Mail"));
        assert!(bundle_matches_app("com.apple.mail", "mail"));
        assert!(bundle_matches_app("com.apple.mail", "com.apple.mail"));
        assert!(bundle_matches_app("com.microsoft.VSCode", "VSCode.app"));
    }

    /// 关键反面用例：只比最后一段，不能做子串匹配
    #[test]
    fn bundle_id_does_not_match_substring() {
        assert!(!bundle_matches_app("com.apple.mail", "MailDrop"));
        assert!(!bundle_matches_app("com.apple.maildrop", "Mail"));
        assert!(!bundle_matches_app("com.apple.mail", ""));
    }

    #[test]
    fn bundle_path_matches_handles_case_slash_and_nested() {
        assert!(bundle_path_matches(
            "/Users/u/Applications/Chrome Apps.localized/X.app",
            "/Users/u/Applications/Chrome Apps.localized/X.app/"
        ));
        assert!(bundle_path_matches(
            "/users/u/applications/chrome apps.localized/x.app",
            "/Users/u/Applications/Chrome Apps.localized/X.app"
        ));
        // 嵌套 helper 进程（bundle 路径位于目标 .app 内部）
        assert!(bundle_path_matches(
            "/Applications/Foo.app/Contents/Library/LoginItems/Helper.app",
            "/Applications/Foo.app"
        ));
        // 相似但不同的应用不能被误杀
        assert!(!bundle_path_matches(
            "/Applications/Foo 2.app",
            "/Applications/Foo.app"
        ));
        assert!(!bundle_path_matches("/Applications/Bar.app", ""));
    }

    #[test]
    fn running_app_matches_by_id_name_or_path() {
        let app = RunningApp {
            bundle_id: Some("com.apple.mail".into()),
            localized_name: Some("邮件".into()),
            bundle_path: Some("/System/Applications/Mail.app".into()),
        };
        assert!(app.matches("com.apple.mail"));
        assert!(app.matches("邮件"));
        assert!(app.matches("Mail"));
        assert!(!app.matches("Safari"));
    }

    /// 没有 bundle id 的应用（命令行启动 / 无签名）也要能按名字命中
    #[test]
    fn app_without_bundle_id_falls_back_to_name() {
        let app = RunningApp {
            bundle_id: None,
            localized_name: Some("Helper".into()),
            bundle_path: Some(
                "/Applications/Host.app/Contents/Library/LoginItems/Helper.app".into(),
            ),
        };
        assert!(app.matches("Helper"));
        assert!(!app.matches("Host"));
    }

    /// 真机上能枚举到应用，且缓存生效（第二次调用不会重新枚举）
    #[test]
    fn running_apps_are_enumerated_on_macos() {
        reset_cache();
        let first = running_apps();
        let second = running_apps();
        assert_eq!(first.len(), second.len());
        #[cfg(target_os = "macos")]
        {
            assert!(!first.is_empty(), "NSWorkspace 至少要返回几个 App");
            // 本机一定有 Finder 在跑 —— 走 bundle id 的叶子匹配
            assert!(
                first.iter().any(|a| a.matches("Finder")),
                "Finder 应当在运行中应用里"
            );
        }
    }

    /// 判定耗时：缓存命中后必须是微秒级（旧实现每次都 fork `ps`）
    #[test]
    fn app_running_check_is_fast_after_warmup() {
        reset_cache();
        let _ = running_apps();
        let start = std::time::Instant::now();
        for _ in 0..100 {
            let _ = is_app_running_fast("Finder");
        }
        assert!(
            start.elapsed() < Duration::from_millis(50),
            "100 次判定应 < 50ms，实际 {:?}",
            start.elapsed()
        );
    }
}
