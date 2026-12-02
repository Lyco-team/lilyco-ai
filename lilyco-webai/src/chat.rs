//! 网页 AI 的一次问答：注入文本 → 点发送 → 轮询最后一条回复。
//!
//! 与 `lilyco-deepseek` 同构：全部走 `lilyco-webchat-core` 的纯 Rust CDP 驱动，
//! 选择器来自 [`crate::sites::Site`]（TOML 外置），站点改版只改配置不改代码。

use crate::sites::Site;
use lilyco::prelude::AppError;
use lilyco_webchat_core::cdp::{self, Client};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const ENV_CDP: &str = "LWEBAI_CDP";
const COMPOSER_TIMEOUT: Duration = Duration::from_secs(30);
const REPLY_TIMEOUT: Duration = Duration::from_secs(240);
const POLL: Duration = Duration::from_secs(1);

fn ready_js(input: &str) -> String {
    let sel = serde_json::to_string(input).unwrap_or_else(|_| "\"\"".into());
    format!(
        r#"(() => {{
  const el = document.querySelector({sel});
  return JSON.stringify({{ ready: !!el, href: location.href }});
}})()"#
    )
}

fn set_input_js(input: &str, text: &str) -> String {
    let sel = serde_json::to_string(input).unwrap_or_else(|_| "\"\"".into());
    let val = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into());
    format!(
        r#"(() => {{
  const el = document.querySelector({sel});
  if (!el) return JSON.stringify({{ ok: false, error: 'composer not found' }});
  el.focus();
  if (el.tagName === 'TEXTAREA' || el.tagName === 'INPUT') {{
    const setter = Object.getOwnPropertyDescriptor(window.HTMLTextAreaElement.prototype, 'value')?.set;
    if (setter) setter.call(el, {val}); else el.value = {val};
  }} else {{
    const sel = window.getSelection();
    const range = document.createRange();
    range.selectNodeContents(el);
    sel.removeAllRanges();
    sel.addRange(range);
    document.execCommand('insertText', false, {val});
    if (!el.innerText.trim()) {{ el.textContent = {val}; }}
  }}
  el.dispatchEvent(new InputEvent('input', {{ bubbles: true, inputType: 'insertText', data: {val} }}));
  el.dispatchEvent(new Event('change', {{ bubbles: true }}));
  return JSON.stringify({{ ok: true, len: (el.value ?? el.innerText ?? '').length }});
}})()"#
    )
}

fn send_js(send: &str) -> String {
    let sel = serde_json::to_string(send).unwrap_or_else(|_| "\"\"".into());
    format!(
        r#"(() => {{
  const btn = document.querySelector({sel});
  if (!btn || btn.disabled) return JSON.stringify({{ ok: false }});
  btn.click();
  return JSON.stringify({{ ok: true }});
}})()"#
    )
}

fn reply_js(reply: &str) -> String {
    let sel = serde_json::to_string(reply).unwrap_or_else(|_| "\"\"".into());
    format!(
        r#"(() => {{
  const nodes = Array.from(document.querySelectorAll({sel}));
  if (!nodes.length) return JSON.stringify({{ text: '', count: 0 }});
  const last = nodes[nodes.length - 1];
  return JSON.stringify({{ text: (last.innerText || '').trim(), count: nodes.length }});
}})()"#
    )
}

fn text_of(v: &Value) -> String {
    v.as_str()
        .map(str::to_string)
        .or_else(|| v.get("text").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default()
}

/// 连 CDP 并在专用常驻页上完成一次问答。返回 `{ text, site, cdp, elapsed_ms }`。
pub fn ask_site(site: &Site, prompt: &str, explicit_cdp: &str) -> Result<Value, AppError> {
    if prompt.trim().is_empty() {
        return Err(AppError::InvalidInput("prompt 不能为空".into()));
    }
    let started = Instant::now();
    let mut tried = Vec::new();
    for ep in cdp::candidate_endpoints(explicit_cdp, ENV_CDP) {
        if let Err(e) = cdp::probe(&ep) {
            tried.push(format!("  - {ep}: {e}"));
            continue;
        }
        // 专用常驻页：跨请求复用，绝不碰用户自己开的标签页
        let (_target, ws) = cdp::dedicated_target(&ep, "lwebai", &site.url)?;
        let mut client = Client::connect(&ws)?;

        wait_composer(&mut client, site)?;
        let set = client.eval_json(&set_input_js(&site.input, prompt))?;
        if !set.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            return Err(AppError::Runtime(format!(
                "写入 composer 失败（site={} input={}）：{}",
                site.id,
                site.input,
                serde_json::to_string(&set).unwrap_or_default()
            )));
        }

        // 发送前快照：没有「新增回复节点或文本变化」就不算回复，
        // 否则未登录/选择器失效时会把 composer 里的提问回显当成答案。
        let before = client.eval_json(&reply_js(&site.reply))?;
        let before_count = before.get("count").and_then(Value::as_u64).unwrap_or(0);
        let before_text = text_of(&before);

        let clicked = client.eval_json(&send_js(&site.send))?;
        if !clicked.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            // 兜底：Enter 发送
            client.press_key("Enter", "Enter", 13)?;
        }

        let text = wait_reply(&mut client, site, before_count, &before_text, prompt)?;
        return Ok(json!({
            "site": site.id,
            "model": crate::sites::model_name(site),
            "text": text,
            "cdp": ep,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        }));
    }
    Err(AppError::InvalidInput(format!(
        "连不上可用的 Chromium CDP（先用 `lwebai login -p <site>` 登录）\n试过的端点：\n{}",
        tried.join("\n")
    )))
}

fn wait_composer(client: &mut Client, site: &Site) -> Result<(), AppError> {
    let started = Instant::now();
    let js = ready_js(&site.input);
    while started.elapsed() < COMPOSER_TIMEOUT {
        let v = client.eval_json(&js)?;
        if v.get("ready").and_then(Value::as_bool).unwrap_or(false) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(400));
    }
    Err(AppError::Runtime(format!(
        "{} 的输入框在 {}s 内没出现（input={}），页面可能未登录或改版",
        site.id,
        COMPOSER_TIMEOUT.as_secs(),
        site.input
    )))
}

fn wait_reply(
    client: &mut Client,
    site: &Site,
    before_count: u64,
    before_text: &str,
    prompt: &str,
) -> Result<String, AppError> {
    let started = Instant::now();
    let js = reply_js(&site.reply);
    let mut last = String::new();
    let mut stable = 0;
    while started.elapsed() < REPLY_TIMEOUT {
        std::thread::sleep(POLL);
        let v = client.eval_json(&js)?;
        let count = v.get("count").and_then(Value::as_u64).unwrap_or(0);
        let now = text_of(&v);
        // 只有「出现新节点」或「最后一个节点文本变了」才算真的回了话
        let fresh = count > before_count || (!now.is_empty() && now != before_text);
        if now.is_empty() || !fresh {
            continue;
        }
        if now.trim() == prompt.trim() {
            return Err(AppError::Runtime(format!(
                "{} 只回显了提问（reply={}），页面大概率未登录或选择器失效，用 `lwebai probe` 校准",
                site.id, site.reply
            )));
        }
        if now == last {
            stable += 1;
            if stable >= 2 {
                return Ok(now);
            }
        } else {
            last = now;
            stable = 0;
        }
    }
    if last.is_empty() {
        Err(AppError::Runtime(format!(
            "{} 在 {}s 内没有产出新回复（reply={}，发送前已有 {} 条），选择器可能已失效或页面未登录，用 `lwebai probe` 校准",
            site.id,
            REPLY_TIMEOUT.as_secs(),
            site.reply,
            before_count
        )))
    } else {
        Ok(last)
    }
}

/// 现场探测：打印 composer / 发送按钮 / 回复容器的候选选择器，供写入 sites.toml。
pub fn probe_site(site: &Site, explicit_cdp: &str) -> Result<Value, AppError> {
    let ep = cdp::candidate_endpoints(explicit_cdp, ENV_CDP)
        .into_iter()
        .find(|ep| cdp::probe(ep).is_ok())
        .ok_or_else(|| AppError::InvalidInput("没有可用的 CDP 端点".into()))?;
    let (_t, ws) = cdp::dedicated_target(&ep, "lwebai", &site.url)?;
    let mut client = Client::connect(&ws)?;
    let js = r#"(() => {
  const pick = (el) => {
    const attrs = ['data-testid','aria-label','id','class','name','placeholder'];
    for (const a of attrs) { const v = el.getAttribute(a); if (v) return el.tagName.toLowerCase()+'['+a+'*="'+v.split(/\s+/)[0]+'"]'; }
    return el.tagName.toLowerCase();
  };
  const inputs = Array.from(document.querySelectorAll('textarea, div[contenteditable="true"], input[type="text"]')).map(pick);
  const buttons = Array.from(document.querySelectorAll('button')).filter(b => !b.disabled).map(pick).slice(0, 24);
  const marks = Array.from(document.querySelectorAll('[class*="markdown"], [data-testid*="message"]')).map(pick).slice(0, 24);
  return JSON.stringify({ href: location.href, inputs, buttons, replies: marks });
})()"#;
    let v = client.eval_json(js)?;
    Ok(json!({
        "site": site.id,
        "cdp": ep,
        "current": {
            "input": site.input,
            "send": site.send,
            "reply": site.reply
        },
        "detected": v,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site() -> Site {
        Site {
            id: "doubao".into(),
            url: "https://www.doubao.com/chat/".into(),
            input: "textarea".into(),
            send: "button[type=\"submit\"]".into(),
            reply: "[class*=\"markdown\"]".into(),
            model: String::new(),
        }
    }

    #[test]
    fn empty_prompt_is_rejected_before_any_cdp_call() {
        assert!(ask_site(&site(), "   ", "").is_err());
    }

    #[test]
    fn injected_prompt_is_json_escaped_not_interpolated() {
        let js = set_input_js("textarea", "a\"b\\c\n");
        assert!(js.contains(r#""a\"b\\c\n""#), "prompt 必须整体 JSON 转义后注入");
    }

    #[test]
    fn reply_js_reads_the_last_node_only() {
        let js = reply_js("[class*=\"markdown\"]");
        assert!(js.contains("nodes[nodes.length - 1]"));
    }
}
