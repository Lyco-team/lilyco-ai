//! OpenAI 兼容 `messages[]` 里附件的提取与落盘：
//! - `image_url` 内容块（data URI / 裸 base64 / http(s) URL）→ 本地临时文件
//! - 供 ldeepseek / lchatgpt 的 serve 统一走 [`crate::cdp`] 上传链路
//! 所有临时文件带 `.attach-<pid>` 前缀，调用方负责用 [`cleanup`] 删除。

use crate::util;
use base64::Engine;
use lilyco::prelude::AppError;
use serde_json::Value;
use std::path::PathBuf;

/// 从 OpenAI `messages[]` 里抽取所有附件的本地路径。
/// 默认只处理**最后一条 user 消息**——这是「本轮提问附带图片/文件」的语义，
/// 历史轮次的图片已经在网页会话里，重复上传会制造噪音。
pub fn extract(messages: &[Value]) -> Result<Vec<PathBuf>, AppError> {
    let last_user = messages
        .iter()
        .rev()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("user"));
    let Some(msg) = last_user else { return Ok(Vec::new()) };
    let Some(content) = msg.get("content") else { return Ok(Vec::new()) };
    let Value::Array(parts) = content else { return Ok(Vec::new()) };

    let mut out = Vec::new();
    for part in parts {
        let kind = part.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "image_url" => {
                let url = part
                    .get("image_url")
                    .and_then(|u| u.get("url").or_else(|| u.get("image_url")))
                    .and_then(Value::as_str)
                    .or_else(|| part.get("image_url").and_then(Value::as_str))
                    .unwrap_or("");
                if url.is_empty() {
                    continue;
                }
                let (bytes, ext_hint) = decode_image_url(url)?;
                let ext = hint_ext(&bytes, &ext_hint);
                out.push(save_temp(&bytes, &ext)?);
            }
            "input_file" | "file" => {
                // 部分客户端用 input_file / file 内容块：file.file_id 或 file.data(base64)
                let file = part.get("file").unwrap_or(part);
                if let Some(b64) = file.get("data").and_then(Value::as_str) {
                    let bytes = decode_base64_loose(b64)?;
                    let name = file
                        .get("filename")
                        .or_else(|| file.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("file");
                    let ext = std::path::Path::new(name)
                        .extension()
                        .and_then(|e| e.to_str())
                        .filter(|e| e.len() <= 8 && e.chars().all(|c| c.is_ascii_alphanumeric()))
                        .map(|e| e.to_string())
                        .unwrap_or_else(|| hint_ext(&bytes, "").to_string());
                    out.push(save_temp(&bytes, &ext)?);
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

fn decode_image_url(url: &str) -> Result<(Vec<u8>, String), AppError> {
    if let Some(rest) = url.strip_prefix("data:") {
        // data:<mime>;base64,<payload>
        let (meta, payload) = rest
            .split_once(',')
            .ok_or_else(|| AppError::InvalidInput("data URI 缺少逗号".to_string()))?;
        let mime = meta.split(';').next().unwrap_or("").to_string();
        let b64 = payload.trim();
        let bytes = decode_base64_loose(b64)?;
        return Ok((bytes, mime));
    }
    if url.starts_with("http://") || url.starts_with("https://") {
        // 让调用方有机会提前拒绝：这里不支持直接抓 http（需登录态的 URL 客户端也打不开），
        // 给出明确错误而不是静默忽略。
        return Err(AppError::InvalidInput(
            "image_url 是 http(s) URL，暂不支持直接抓取；请改用 data: base64 data URI".to_string(),
        ));
    }
    // 裸 base64
    let bytes = decode_base64_loose(url)?;
    Ok((bytes, String::new()))
}

fn decode_base64_loose(s: &str) -> Result<Vec<u8>, AppError> {
    let cleaned: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    base64::engine::general_purpose::STANDARD
        .decode(&cleaned)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(&cleaned))
        .map_err(|e| AppError::InvalidInput(format!("base64 解码失败: {e}")))
}

fn hint_ext(bytes: &[u8], mime: &str) -> String {
    let (_, ext) = util::sniff_image_mime(bytes);
    if !ext.is_empty() {
        return ext.to_string();
    }
    let m = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    let e = match m.as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "application/pdf" => "pdf",
        "text/plain" => "txt",
        "application/json" => "json",
        _ => "bin",
    };
    e.to_string()
}

fn save_temp(bytes: &[u8], ext: &str) -> Result<PathBuf, AppError> {
    let dir = std::env::temp_dir().join(format!("lilyco-attach-{}", std::process::id()));
    std::fs::create_dir_all(&dir)
        .map_err(|e| AppError::Runtime(format!("创建附件临时目录失败: {e}")))?;
    let name = format!(
        "attach-{}-{}.{}",
        std::process::id(),
        now_nanos(),
        ext.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>()
    );
    let path = dir.join(name);
    std::fs::write(&path, bytes)
        .map_err(|e| AppError::Runtime(format!("写附件临时文件失败: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(path)
}

fn now_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// 删除本轮产生的临时附件文件（best-effort，失败只警告）
pub fn cleanup(files: &[PathBuf]) {
    for p in files {
        let _ = std::fs::remove_file(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extracts_data_uri_image() {
        // 1x1 透明 PNG
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFAAH/q842iQAAAABJRU5ErkJggg==";
        let messages = vec![json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "这是什么"},
                {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{png}")}}
            ]
        })];
        let files = extract(&messages).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].extension().and_then(|e| e.to_str()), Some("png"));
        let bytes = std::fs::read(&files[0]).unwrap();
        assert!(!bytes.is_empty());
        cleanup(&files);
    }

    #[test]
    fn ignores_history_images() {
        let messages = vec![
            json!({
                "role": "user",
                "content": [{"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}]
            }),
            json!({"role": "assistant", "content": "old answer"}),
            json!({"role": "user", "content": "new question without image"}),
        ];
        let files = extract(&messages).unwrap();
        assert!(files.is_empty());
    }

    #[test]
    fn multiple_images_in_one_message() {
        let jpg = "/9j/4AAQSkZJRgABAQEAYABgAAD/2wBDAAgGBgcGBQgHBwcJCQgKDBQNDAsLDBkSEw8UHRofHh0aHBwcJC4nICIsIxwcKDcpLDAxNDQ0Hyc5PTgyPDs0NDT/wAALCAABAAEBAREA/8QAFAABAQAAAAAAAAAAAAAAAAAAAAv/xAAUEAEAAAAAAAAAAAAAAAAAAAAA/8QAFBEBAAAAAAAAAAAAAAAAAAAAAP/aAAwDAQACEQMRAD8AmAA//9k=";
        let messages = vec![json!({
            "role": "user",
            "content": [
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFAAH/q842iQAAAABJRU5ErkJggg=="}},
                {"type": "image_url", "image_url": {"url": format!("data:image/jpeg;base64,{jpg}")}}
            ]
        })];
        let files = extract(&messages).unwrap();
        assert_eq!(files.len(), 2, "两张图应都落盘");
        let exts: Vec<&str> = files
            .iter()
            .map(|p| p.extension().and_then(|e| e.to_str()).unwrap_or(""))
            .collect();
        assert!(exts.contains(&"png"), "应有 PNG: {exts:?}");
        assert!(exts.contains(&"jpg"), "应有 JPG: {exts:?}");
        cleanup(&files);
    }

    #[test]
    fn bare_base64_is_accepted() {
        // 没有 data: 前缀的裸 base64（按魔数嗅探成 PNG）
        let messages = vec![json!({
            "role": "user",
            "content": [{"type": "image_url", "image_url": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFAAH/q842iQAAAABJRU5ErkJggg=="}]
        })];
        let files = extract(&messages).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].extension().and_then(|e| e.to_str()), Some("png"));
        cleanup(&files);
    }

    #[test]
    fn http_url_is_rejected() {
        let messages = vec![json!({
            "role": "user",
            "content": [{"type": "image_url", "image_url": {"url": "https://example.com/a.png"}}]
        })];
        let err = extract(&messages).unwrap_err();
        assert!(
            err.to_string().contains("http(s)"),
            "应明确拒绝 http(s) URL 并给出原因: {err}"
        );
    }

    #[test]
    fn invalid_base64_is_rejected() {
        let messages = vec![json!({
            "role": "user",
            "content": [{"type": "image_url", "image_url": {"url": "data:image/png;base64,@@@not-base64@@@"}}]
        })];
        let err = extract(&messages).unwrap_err();
        assert!(
            err.to_string().contains("base64"),
            "应报出 base64 解码失败: {err}"
        );
    }

    #[test]
    fn input_file_block_is_accepted() {
        let messages = vec![json!({
            "role": "user",
            "content": [{
                "type": "input_file",
                "file": {
                    "filename": "notes.pdf",
                    "data": "JVBERi0xLjQKJcTl8uXrp/Og0MTGCg=="
                }
            }]
        })];
        let files = extract(&messages).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].extension().and_then(|e| e.to_str()), Some("pdf"));
        cleanup(&files);
    }

    #[test]
    fn plain_text_messages_produce_no_attachments() {
        // 向后兼容：纯文本 messages（content 为字符串）不应产生任何附件
        let messages = vec![
            json!({"role": "system", "content": "你是助手"}),
            json!({"role": "user", "content": "2+2=?"}),
            json!({"role": "assistant", "content": "4"}),
        ];
        let files = extract(&messages).unwrap();
        assert!(files.is_empty(), "纯文本消息不应产生附件");
    }
}
