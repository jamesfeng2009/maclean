//! 扫描项 / 扫描结果 —— 迁移自 maclean-core `scanner/mod.rs`。
//!
//! 字段与语义逐字保留（含 serde 默认值），保证与既有 JSON 输出兼容。

use super::recommend::Recommend;

/// 扫描项 - 表示一个可清理的文件或目录
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ScanItem {
    /// 完整路径（或快照名称/UUID）
    pub path: String,
    /// 大小（字节）
    pub size_bytes: u64,
    /// 分类名称，如 "Rust编译"、"Xcode编译"、"APFS快照" 等
    pub category: String,
    /// 是否被用户选中（用于 UI 交互）
    pub selected: bool,
    /// 是否可删除（部分系统级目录不可直接删除）
    pub deletable: bool,
    /// 不可删除的原因（deletable=false 时显示给用户）
    pub undeletable_reason: String,
    /// 推荐等级
    pub recommend: Recommend,
    /// 该项的说明（告诉用户这是什么，删除后有什么影响）
    pub description: String,
    /// 批量删除的真实路径列表（用于 __pycache__ 等聚合项）
    /// 为空表示单项删除，使用 path 字段
    pub batch_paths: Vec<String>,
    /// 批量路径的修改时间（unix 秒，与 `batch_paths` 一一对应，重复文件等场景展示用）
    #[serde(default)]
    pub batch_mtimes: Vec<i64>,
    /// 风险元数据（Task 16 P0-1）：安全等级 safe / caution / advanced。
    /// 旧版 JSON 缺失时留空，UI 应回退到 `recommend` 展示，不得自行猜测文案。
    #[serde(default)]
    pub safety_level: String,
    /// 删除前是否需要二次确认（开发者缓存必须为 true）。
    #[serde(default)]
    pub requires_second_confirmation: bool,
    /// 风险说明文案的本地化 key（唯一权威来源，UI 禁止自行拼文案）。
    #[serde(default)]
    pub risk_summary_key: String,
    /// 删除后恢复/重建提示的本地化 key。
    #[serde(default)]
    pub rebuild_hint_key: String,
    /// 产生该缓存的来源工具标识（如 node / cargo / trae / codebuddy）。
    #[serde(default)]
    pub source_tool: String,
}

/// 扫描结果
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ScanResult {
    /// 所有扫描到的项目
    pub items: Vec<ScanItem>,
    /// 总大小（字节）
    pub total_size: u64,
    /// 扫描耗时（毫秒）
    pub scan_time_ms: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 序列化兼容性基线：ScanItem 的 JSON 字段名与默认值不得漂移。
    /// 既有 CLI/UI 依赖这份形状（maclean scan --format json）。
    #[test]
    fn scan_item_json_shape_is_stable() {
        let item = ScanItem {
            path: "/tmp/x".into(),
            size_bytes: 42,
            category: "测试".into(),
            selected: false,
            deletable: true,
            undeletable_reason: String::new(),
            recommend: Recommend::Safe,
            description: "d".into(),
            batch_paths: vec![],
            batch_mtimes: vec![],
            ..Default::default()
        };
        let json = serde_json::to_value(&item).unwrap();
        let obj = json.as_object().unwrap();
        // 字段全集稳定（新增字段必须带 serde(default)，否则这里会红）
        assert_eq!(
            obj.keys().len(),
            15,
            "ScanItem JSON 形状漂移：{}",
            obj.keys().map(|k| k.as_str()).collect::<Vec<_>>().join(",")
        );
        for key in [
            "path",
            "size_bytes",
            "category",
            "selected",
            "deletable",
            "undeletable_reason",
            "recommend",
            "description",
            "batch_paths",
            "batch_mtimes",
            "safety_level",
            "requires_second_confirmation",
            "risk_summary_key",
            "rebuild_hint_key",
            "source_tool",
        ] {
            assert!(obj.contains_key(key), "缺少字段 {key}");
        }
    }

    #[test]
    fn scan_item_risk_metadata_defaults_for_legacy_json() {
        let json = r#"{"path":"/x","size_bytes":1,"category":"c","selected":false,
                      "deletable":true,"undeletable_reason":"","recommend":"Safe",
                      "description":"","batch_paths":[]}"#;
        let item: ScanItem = serde_json::from_str(json).unwrap();
        assert_eq!(item.safety_level, "");
        assert!(!item.requires_second_confirmation);
        assert_eq!(item.risk_summary_key, "");
        assert_eq!(item.rebuild_hint_key, "");
        assert_eq!(item.source_tool, "");
    }

    #[test]
    fn scan_item_risk_metadata_roundtrips() {
        let item = ScanItem {
            path: "/x/node_modules".into(),
            safety_level: "caution".into(),
            requires_second_confirmation: true,
            risk_summary_key: "risk.dev.node_modules".into(),
            rebuild_hint_key: "rebuild.dev.node_modules".into(),
            source_tool: "node".into(),
            ..Default::default()
        };
        let back: ScanItem = serde_json::from_str(&serde_json::to_string(&item).unwrap()).unwrap();
        assert_eq!(back.safety_level, "caution");
        assert!(back.requires_second_confirmation);
        assert_eq!(back.risk_summary_key, "risk.dev.node_modules");
        assert_eq!(back.rebuild_hint_key, "rebuild.dev.node_modules");
        assert_eq!(back.source_tool, "node");
    }

    #[test]
    fn scan_item_roundtrip_preserves_fields() {
        let item = ScanItem {
            path: "/tmp/rt".into(),
            size_bytes: 7,
            category: "c".into(),
            selected: true,
            deletable: true,
            undeletable_reason: String::new(),
            recommend: Recommend::Caution,
            description: "desc".into(),
            batch_paths: vec!["/tmp/rt/a".into(), "/tmp/rt/b".into()],
            batch_mtimes: vec![1, 2],
            ..Default::default()
        };
        let json = serde_json::to_string(&item).unwrap();
        let back: ScanItem = serde_json::from_str(&json).unwrap();
        assert_eq!(back.path, item.path);
        assert_eq!(back.size_bytes, item.size_bytes);
        assert_eq!(back.recommend, item.recommend);
        assert_eq!(back.batch_paths, item.batch_paths);
        assert_eq!(back.batch_mtimes, item.batch_mtimes);
    }

    #[test]
    fn scan_item_missing_batch_mtimes_defaults_empty() {
        // 旧版本 JSON 可能没有 batch_mtimes 字段：serde(default) 保证向后兼容
        let json = r#"{"path":"/x","size_bytes":1,"category":"c","selected":false,
                      "deletable":true,"undeletable_reason":"","recommend":"Safe",
                      "description":"","batch_paths":[]}"#;
        let item: ScanItem = serde_json::from_str(json).unwrap();
        assert!(item.batch_mtimes.is_empty());
    }

    #[test]
    fn scan_result_roundtrip() {
        let r = ScanResult {
            items: vec![ScanItem::default()],
            total_size: 100,
            scan_time_ms: 5,
        };
        let json = serde_json::to_string(&r).unwrap();
        let back: ScanResult = serde_json::from_str(&json).unwrap();
        assert_eq!(back.total_size, 100);
        assert_eq!(back.items.len(), 1);
    }
}
