//! 站点配置（TOML 外置）：每个网页 AI 的 composer 选择器、发送按钮、回复容器。
//!
//! 选择器属于「随网页改版而变」的运维数据，按 lyco_dev 的配置外置铁律抽到
//! `~/.config/lwebai/sites.toml`，缺失时用本文件的内置默认值。
//!
//! ```toml
//! [[site]]
//! id = "doubao"
//! url = "https://www.doubao.com/chat/"
//! input = "textarea, div[contenteditable=\"true\"]"
//! send = "button[aria-label*=\"发送\"], [data-testid=\"send-button\"]"
//! reply = "[data-testid=\"message_text_content\"], [class*=\"markdown\"]"
//! model = "lwebai:doubao"
//! ```

use lilyco::prelude::AppError;
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Debug, Clone, Deserialize)]
pub struct Site {
    /// 站点 id（doubao / qianwen / kimi / zcode）
    pub id: String,
    /// 对话页 URL
    pub url: String,
    /// 输入框选择器（textarea 或 contenteditable）
    pub input: String,
    /// 发送按钮选择器（点不到时回落到 Enter）
    pub send: String,
    /// 助手回复容器选择器（取最后一个节点的 innerText）
    pub reply: String,
    /// 对外模型名，空则自动 `lwebai:<id>`
    #[serde(default)]
    pub model: String,
}

#[derive(Debug, Deserialize)]
struct SiteFile {
    #[serde(default)]
    site: Vec<Site>,
}

/// 配置文件位置：`$XDG_CONFIG_HOME/lwebai/sites.toml` 或 `~/.config/lwebai/sites.toml`
pub fn config_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("LWEBAI_SITES") {
        let p = PathBuf::from(p);
        if !p.as_os_str().is_empty() {
            return Some(p);
        }
    }
    if let Some(x) = std::env::var_os("XDG_CONFIG_HOME") {
        let p = PathBuf::from(x);
        if !p.as_os_str().is_empty() {
            return Some(p.join("lwebai").join("sites.toml"));
        }
    }
    std::env::var_os("HOME").map(|h| {
        PathBuf::from(h)
            .join(".config")
            .join("lwebai")
            .join("sites.toml")
    })
}

/// 内置默认值：只保证「能定位到 composer 与最后一个 markdown 块」这一个最低共识，
/// 具体站点改版后请用 `lwebai probe` 现场校准并写进 sites.toml。
pub fn defaults() -> Vec<Site> {
    let input = "textarea, div[contenteditable=\"true\"], div[contenteditable=\"plaintext-only\"]";
    vec![
        Site {
            id: "doubao".into(),
            url: "https://www.doubao.com/chat/".into(),
            input: input.into(),
            send: "button[aria-label*=\"发送\"], [data-testid=\"send-button\"], button[type=\"submit\"]".into(),
            reply: "[data-testid=\"message_text_content\"], [class*=\"markdown\"]".into(),
            model: String::new(),
        },
        Site {
            id: "qianwen".into(),
            url: "https://www.qianwen.com/".into(),
            input: input.into(),
            send: "button[type=\"submit\"], button[aria-label*=\"发送\"]".into(),
            reply: "[class*=\"markdown\"], [class*=\"answer\"]".into(),
            model: String::new(),
        },
        Site {
            id: "kimi".into(),
            url: "https://www.kimi.com/".into(),
            input: input.into(),
            send: "button[class*=\"send\"], button[type=\"submit\"]".into(),
            reply: "[class*=\"markdown\"]".into(),
            model: String::new(),
        },
        Site {
            id: "zcode".into(),
            url: "https://chat.z.ai/".into(),
            input: input.into(),
            send: "button[type=\"submit\"], button[id*=\"send\"]".into(),
            reply: "[class*=\"markdown\"], [class*=\"message\"]".into(),
            model: String::new(),
        },
    ]
}

/// 读配置：文件存在则整份替换默认值；解析失败直接报结构化错误，不静默降级。
pub fn load() -> Result<Vec<Site>, AppError> {
    let Some(path) = config_path() else {
        return Ok(defaults());
    };
    if !path.exists() {
        return Ok(defaults());
    }
    let raw = std::fs::read_to_string(&path)
        .map_err(|e| AppError::Runtime(format!("读配置失败 {}: {e}", path.display())))?;
    let parsed: SiteFile = toml::from_str(&raw)
        .map_err(|e| AppError::InvalidInput(format!("解析 {} 失败: {e}", path.display())))?;
    if parsed.site.is_empty() {
        return Err(AppError::InvalidInput(format!(
            "{} 里没有任何 [[site]] 段",
            path.display()
        )));
    }
    validate(parsed.site)
}

fn validate(list: Vec<Site>) -> Result<Vec<Site>, AppError> {
    let mut seen = std::collections::HashSet::new();
    for s in &list {
        if s.id.trim().is_empty() || s.url.trim().is_empty() {
            return Err(AppError::InvalidInput("site 的 id / url 不能为空".into()));
        }
        if !seen.insert(s.id.clone()) {
            return Err(AppError::InvalidInput(format!("site id 重复: {}", s.id)));
        }
    }
    Ok(list)
}

/// 按 id 取站点，接受 provider 别名（豆包 / 千问 / 通义 / 月之暗面 / 智谱）。
pub fn get(list: &[Site], raw: &str) -> Result<Site, AppError> {
    let id = match raw.trim() {
        "" | "doubao" | "db" | "豆包" => "doubao",
        "qianwen" | "qwen" | "tongyi" | "千问" | "通义" => "qianwen",
        "kimi" | "moonshot" | "月之暗面" => "kimi",
        "zcode" | "z-ai" | "zai" | "智谱" => "zcode",
        other => other,
    };
    list.iter()
        .find(|s| s.id == id)
        .cloned()
        .ok_or_else(|| AppError::InvalidInput(format!("未知 site: {raw}（可选: doubao/qianwen/kimi/zcode）")))
}

/// 对外模型名。
pub fn model_name(site: &Site) -> String {
    if site.model.trim().is_empty() {
        format!("lwebai:{}", site.id)
    } else {
        site.model.clone()
    }
}
