//! `ldeepseek` —— 基于 `lilyco-webchat-core` 的 `chat.deepseek.com` 四端域工具 + OpenAI 兼容网关。
//!
//! 复用了 `lilyco-webchat-core` 的全部通用能力：
//! - 纯 Rust CDP 浏览器驱动（含 `page_count <= 1` 防误杀保护、坐标点击、长文本 DOM 写入）
//! - `SerialQueue`（并发=1 串行队列）+ `verify_bearer`（可选 API Key 鉴权）
//! - `SessionStore`（锚点会话绑定 + 增量续聊）+ `estimate_tokens` + `cap_transcript` + `Diff`

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lilyco::prelude::*;
use lilyco_webchat_core::cdp::{self, Client};
use serde_json::{json, Value};

#[cfg(feature = "server")]
mod serve;

const SITE_URL: &str = "https://chat.deepseek.com/";
const DOMAIN_FILTER: &str = "deepseek.com";
const ENV_CDP: &str = "LDEEPSEEK_CDP";
const COMPOSER_TIMEOUT: Duration = Duration::from_secs(30);
const REPLY_TIMEOUT: Duration = Duration::from_secs(240);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

/// 默认登录态保存路径：`~/.local/share/ldeepseek/session.json`
pub fn default_session_path() -> PathBuf {
    let base = std::env::var("XDG_DATA_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|h| PathBuf::from(h).join(".local/share"))
        })
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join("ldeepseek").join("session.json")
}

/// 人工交接登录并导出 Cookies + localStorage，供无头服务器直接复用（T1）
#[derive(App)]
#[app(
    name = "login",
    run = "run_login",
    safety = "t1",
    about = "Open chat.deepseek.com with a floating Lilyco handoff overlay ('Lilyco 智能助手控制中'), let the user sign in and click '导出 Cookies 并保存', and write cookies + localStorage (0600) to --out for headless server reuse. Safety T1."
)]
pub struct Login {
    #[arg(
        about = "Output JSON path for exported cookies + localStorage (empty means ~/.local/share/ldeepseek/session.json)",
        default = ""
    )]
    out: PathBuf,
    #[arg(
        about = "Explicit CDP endpoint, e.g. http://127.0.0.1:9229",
        default = ""
    )]
    cdp: String,
}

fn run_login(app: &Login, ctx: &Context) -> Result<Value, AppError> {
    let start = Instant::now();
    let out_path = if app.out.as_os_str().is_empty() {
        default_session_path()
    } else {
        app.out.clone()
    };
    let mut tried = Vec::new();
    for ep in cdp::candidate_endpoints(&app.cdp, ENV_CDP) {
        if let Err(e) = cdp::probe(&ep) {
            tried.push(format!("  - {ep}: {e}"));
            continue;
        }
        ctx.log(
            LogLevel::Info,
            format!(
                "已在浏览器打开 chat.deepseek.com 并弹出悬浮提示窗，请登录后点击「导出 Cookies 并保存」→ {}",
                out_path.display()
            ),
        );
        let res = cdp::handoff_login(
            &ep,
            SITE_URL,
            DOMAIN_FILTER,
            "登录 chat.deepseek.com",
            &out_path,
            LOGIN_TIMEOUT,
        )?;
        ctx.log(
            LogLevel::Info,
            format!(
                "已导出 {} 条 Cookies 到 {}",
                res["cookie_count"], res["saved_to"]
            ),
        );
        ctx.done(res.clone(), start.elapsed().as_millis() as u64);
        return Ok(res);
    }
    Err(AppError::InvalidInput(format!(
        "连不上可用的 Chromium CDP（请先启动 ego-browser）\n试过的端点：\n{}",
        tried.join("\n")
    )))
}

/// 检查本机 CDP 浏览器是否就绪（只读 T0）
#[derive(App)]
#[app(
    name = "check",
    run = "run_check",
    about = "Check whether a local Chromium CDP endpoint (ego-lite 9229 by default) is reachable for chat.deepseek.com. Read-only (safety T0)."
)]
pub struct Check {
    #[arg(
        about = "Explicit CDP endpoint, e.g. http://127.0.0.1:9229",
        default = ""
    )]
    cdp: String,
}

fn run_check(app: &Check, ctx: &Context) -> Result<Value, AppError> {
    let start = Instant::now();
    let candidates = cdp::candidate_endpoints(&app.cdp, ENV_CDP);
    let mut probed = Vec::new();
    let mut active: Option<String> = None;
    for ep in &candidates {
        match cdp::probe(ep) {
            Ok(()) => {
                if active.is_none() {
                    active = Some(ep.clone());
                }
                probed.push(json!({ "endpoint": ep, "ok": true, "pages": cdp::page_count(ep) }));
            }
            Err(e) => {
                probed.push(json!({ "endpoint": ep, "ok": false, "error": format!("{e}") }));
            }
        }
    }
    let out = json!({
        "site": SITE_URL,
        "active_cdp": active,
        "candidates": probed,
    });
    if let Some(ep) = out["active_cdp"].as_str() {
        ctx.log(LogLevel::Info, format!("CDP 就绪: {ep}"));
    } else {
        ctx.log(
            LogLevel::Warn,
            "未发现可用的 CDP 浏览器（请先启动 ego-browser）".to_string(),
        );
    }
    ctx.done(out.clone(), start.elapsed().as_millis() as u64);
    Ok(out)
}

/// 向 `chat.deepseek.com` 发一条消息（T1）
#[derive(App)]
#[app(
    name = "ask",
    run = "run_ask",
    safety = "t1",
    about = "Send one prompt to chat.deepseek.com through a logged-in Chromium CDP tab (optional --deep-think for R1 reasoning mode). Safety T1."
)]
pub struct Ask {
    #[arg(about = "Prompt text to send")]
    prompt: String,
    #[arg(
        about = "Enable DeepThink (R1) toggle on the DeepSeek web composer",
        default = false
    )]
    deep_think: bool,
    #[arg(
        about = "Existing chat.deepseek.com conversation id to continue",
        default = ""
    )]
    conversation_id: String,
    #[arg(
        about = "Explicit CDP endpoint, e.g. http://127.0.0.1:9229",
        default = ""
    )]
    cdp: String,
    #[arg(
        about = "Optional exported cookies/localStorage JSON file (for headless server mode; auto-loads ~/.local/share/ldeepseek/session.json if present)",
        default = ""
    )]
    session_file: PathBuf,
    #[arg(
        about = "Attach local files (images/PDF/docs/code) to the prompt; repeatable, uploaded via the DeepSeek web composer before sending",
        default = ""
    )]
    file: Vec<String>,
}

fn run_ask(app: &Ask, ctx: &Context) -> Result<Value, AppError> {
    let start = Instant::now();
    let prompt = app.prompt.trim();
    if prompt.is_empty() {
        return Err(AppError::InvalidArg("prompt 不能为空".to_string()));
    }
    let files: Vec<PathBuf> = app.file.iter().map(PathBuf::from).collect();
    for f in &files {
        if !f.exists() {
            return Err(AppError::InvalidArg(format!("附件不存在: {}", f.display())));
        }
    }
    let cid = (!app.conversation_id.trim().is_empty()).then_some(app.conversation_id.trim());
    let sess = resolve_session_file(&app.session_file);
    let out = ask_web_with_files(
        prompt,
        app.deep_think,
        cid,
        &app.cdp,
        sess.as_deref(),
        &files,
        ctx,
        &mut |_| {},
    )?;
    if let Some(reasoning) = out["reasoning"].as_str() {
        if !reasoning.trim().is_empty() {
            ctx.log(LogLevel::Info, format!("思考过程：\n{reasoning}"));
        }
    }
    if let Some(txt) = out["text"].as_str() {
        ctx.log(LogLevel::Info, txt.to_string());
    }
    ctx.done(out.clone(), start.elapsed().as_millis() as u64);
    Ok(out)
}

pub fn resolve_session_file(explicit: &std::path::Path) -> Option<PathBuf> {
    if !explicit.as_os_str().is_empty() {
        return Some(explicit.to_path_buf());
    }
    let def = default_session_path();
    def.exists().then_some(def)
}

/// 驱动 `chat.deepseek.com` 页面完成一次问答，支持无头 Cookies 注入与流式增量回调。
/// 无附件入口（保持既有调用点不变）。
pub fn ask_web(
    prompt: &str,
    deep_think: bool,
    conversation_id: Option<&str>,
    explicit_cdp: &str,
    session_file: Option<&std::path::Path>,
    ctx: &Context,
    on_text: &mut dyn FnMut(&str),
) -> Result<Value, AppError> {
    ask_web_with_files(
        prompt,
        deep_think,
        conversation_id,
        explicit_cdp,
        session_file,
        &[],
        ctx,
        on_text,
    )
}

/// 带附件的问答入口：`files` 是本地文件路径列表（图片/文档），会在写文本前
/// 经 CDP 塞进 DeepSeek 页面的 `input[type=file]` 并等待上传完成。
pub fn ask_web_with_files(
    prompt: &str,
    deep_think: bool,
    conversation_id: Option<&str>,
    explicit_cdp: &str,
    session_file: Option<&std::path::Path>,
    files: &[std::path::PathBuf],
    ctx: &Context,
    on_text: &mut dyn FnMut(&str),
) -> Result<Value, AppError> {
    let started = Instant::now();
    let mut tried = Vec::new();
    for ep in cdp::candidate_endpoints(explicit_cdp, ENV_CDP) {
        if let Err(e) = cdp::probe(&ep) {
            tried.push(format!("  - {ep}: {e}"));
            continue;
        }
        let url = match conversation_id {
            Some(id) => format!("https://chat.deepseek.com/a/chat/s/{id}"),
            None => SITE_URL.to_string(),
        };
        // 用 ldeepseek 专用常驻标签页（对标 ego-browser space / lchatgpt 专用页）：
        // 跨请求复用、永不关闭——页面常驻就没有「新建后 React 监听未挂稳」的竞态，
        // 也不会每轮新建标签页堆积对话页；绝不碰用户自己开的 DeepSeek 页。
        let (target_id, ws_url) = cdp::dedicated_target(&ep, "ldeepseek", SITE_URL)?;
        let res = run_deepseek_tab(
            &ws_url,
            &url,
            prompt,
            deep_think,
            session_file,
            files,
            ctx,
            on_text,
        );
        // 专用页常驻，任何情况下都不关闭（关掉下次又要重新加载，退回竞态）
        let _ = target_id;
        let (conv_id, text, reasoning) = res?;
        return Ok(json!({
            "site": "deepseek",
            "deep_think": deep_think,
            "conversation_id": conv_id,
            "text": text,
            "reasoning": reasoning,
            "cdp": ep,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        }));
    }
    Err(AppError::InvalidInput(format!(
        "连不上可用的 Chromium CDP（请先启动 ego-browser 并登录 chat.deepseek.com）\n试过的端点：\n{}",
        tried.join("\n")
    )))
}

const READY_JS: &str = r#"(() => {
  const el = document.querySelector('textarea, div[contenteditable="true"]');
  return JSON.stringify({ ready: !!el, href: location.href });
})()"#;

fn set_input_js(prompt: &str) -> String {
    let encoded = serde_json::to_string(prompt).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        r#"(() => {{
  const ta = document.querySelector('textarea');
  if (ta) {{
    ta.focus();
    const setter = Object.getOwnPropertyDescriptor(window.HTMLTextAreaElement.prototype, 'value')?.set;
    if (setter) setter.call(ta, {encoded}); else ta.value = {encoded};
    ta.dispatchEvent(new Event('input', {{ bubbles: true }}));
    return JSON.stringify({{ ok: true, kind: 'textarea' }});
  }}
  const ce = document.querySelector('div[contenteditable="true"]');
  if (ce) {{
    ce.focus();
    ce.textContent = {encoded};
    ce.dispatchEvent(new InputEvent('input', {{ bubbles: true, inputType: 'insertText' }}));
    return JSON.stringify({{ ok: true, kind: 'contenteditable' }});
  }}
  return JSON.stringify({{ ok: false }});
}})()"#
    )
}

/// 找到 DeepSeek 输入框旁边的圆形主发送按钮（`[role="button"].ds-button--primary.ds-button--filled`）
const SEND_BTN_JS: &str = r#"(() => {
  const ta = document.querySelector('textarea, div[contenteditable="true"]');
  const root = ta ? (ta.closest('form') || ta.parentElement?.parentElement?.parentElement || document) : document;
  const primary = root.querySelector('[role="button"].ds-button--primary.ds-button--filled, button.ds-button--primary.ds-button--filled');
  const candidates = primary ? [primary] : Array.from(root.querySelectorAll('button, [role="button"]')).filter(b => {
    const r = b.getBoundingClientRect();
    return r.width >= 24 && r.height >= 24 && b.querySelector('svg');
  });
  const btn = candidates[candidates.length - 1];
  if (!btn) return JSON.stringify({ ok: false, why: 'send-button-missing' });
  const disabled = btn.disabled || btn.getAttribute('aria-disabled') === 'true' || (btn.className || '').toString().includes('disabled');
  const r = btn.getBoundingClientRect();
  return JSON.stringify({
    ok: !disabled && r.width > 0 && r.height > 0,
    disabled,
    x: r.x + r.width / 2,
    y: r.y + r.height / 2,
  });
})()"#;

/// 唤醒虚拟列表：DeepSeek 新版前端用虚拟列表渲染消息，**后台标签页里列表不挂载**
/// （实测 count 恒为 0，20 秒后误报「没有任何消息」），触发一次 resize + 滚动
/// 就会把可见消息节点渲染出来。每轮采样前先 nudge，代价可忽略。
const WAKE_LIST_JS: &str = r#"(() => {
  window.dispatchEvent(new Event('resize'));
  const sc = document.scrollingElement;
  if (sc) { sc.scrollTop = sc.scrollHeight; }
  const vl = document.querySelector('.ds-virtual-list');
  if (vl) vl.dispatchEvent(new Event('scroll', { bubbles: true }));
  return 'ok';
})()"#;

const SNAPSHOT_JS: &str = r#"(() => {
  const norm = s => (s || '').trim();
  const BLOCK = new Set(['P','DIV','LI','UL','OL','PRE','BLOCKQUOTE','TABLE','TR','SECTION','ARTICLE']);
  const extract = (root) => {
    if (!root) return '';
    const out = [];
    const push = s => { if (s) out.push(s); };
    const walk = (node) => {
      if (!node) return;
      if (node.nodeType === 3) { push(node.nodeValue); return; }
      if (node.nodeType !== 1) return;
      const el = node;
      const cls = typeof el.className === 'string' ? el.className : '';
      // KaTeX 同时存在 MathML 与视觉层；innerText 会把两层拼在一起。
      if (cls.includes('katex-mathml') || cls.includes('katex-html')) return;
      if (cls.split(/\s+/).includes('katex')) {
        const ann = el.querySelector('annotation[encoding="application/x-tex"]');
        if (ann && ann.textContent.trim()) {
          const tex = ann.textContent.trim();
          if (el.closest('.katex-display')) {
            push('\n$$' + tex + '$$\n');
          } else {
            push('$' + tex + '$');
          }
        } else {
          const html = el.querySelector('.katex-html');
          if (html) push(html.innerText.replace(/\s*\n\s*/g, ''));
        }
        return;
      }
      if (el.tagName === 'BR') { push('\n'); return; }
      if (el.tagName === 'PRE') {
        push('\n```\n' + el.innerText.trim() + '\n```\n');
        return;
      }
      if (/^H[1-6]$/.test(el.tagName)) {
        push('\n' + '#'.repeat(Number(el.tagName[1])) + ' ' + norm(el.innerText) + '\n');
        return;
      }
      if (el.tagName === 'LI') push('\n- ');
      const block = BLOCK.has(el.tagName);
      if (block && out.length && !out[out.length - 1].endsWith('\n')) push('\n');
      for (const child of el.childNodes) walk(child);
      if (block && out.length && !out[out.length - 1].endsWith('\n')) push('\n');
    };
    walk(root);
    return out.join('').replace(/[ \t]+\n/g, '\n').replace(/\n{3,}/g, '\n\n').trim();
  };

  const msgs = Array.from(document.querySelectorAll('.ds-message'));
  const lastMsg = msgs.length ? msgs[msgs.length - 1] : null;
  const bodyNode = lastMsg
    ? lastMsg.querySelector('.ds-assistant-message-main-content')
    : null;
  const fallback = Array.from(document.querySelectorAll('.ds-markdown'))
    .filter(e => !e.classList.contains('ds-think-content'));
  const text = extract(bodyNode || fallback[fallback.length - 1]);
  const thinkNode = lastMsg
    ? lastMsg.querySelector('.ds-think-content')
    : document.querySelector('.ds-think-content');
  const think = extract(thinkNode);
  const generating = !!document.querySelector(
    'button[aria-label*="Stop"], button[aria-label*="停止"], [role="button"][aria-label*="Stop"], [role="button"][aria-label*="停止"]'
  ) || (lastMsg ? !!lastMsg.querySelector('.ds-loading, [class*="loading"]') : false);
  const m = location.pathname.match(/\/a\/chat\/s\/([^/?#]+)/);
  const body = document.body ? document.body.innerText : '';
  const errLines = body.split('\n')
    .filter(l => /quota reached|usage limit|rate limit|额度已用完|额度不足|达到上限|请求过于频繁|服务器繁忙|请升级/i.test(l))
    .slice(0, 3);
  return JSON.stringify({
    count: msgs.length || fallback.length,
    text,
    think,
    generating,
    conversation_id: m ? m[1] : null,
    error: errLines.join(' | '),
  });
})()"#;

const SENT_JS: &str = r#"(() => {
  const ta = document.querySelector('textarea');
  const ce = document.querySelector('div[contenteditable="true"]');
  const empty = ta ? !(ta.value || '').trim() : (ce ? !(ce.innerText || '').trim() : true);
  const inChat = /\/a\/chat\/s\//.test(location.pathname);
  return JSON.stringify({
    empty,
    inChat,
    msgs: document.querySelectorAll('.ds-message').length,
  });
})()"#;

const INPUT_JS: &str = r#"(() => {
  const ta = document.querySelector('textarea');
  if (ta) return ta.value || '';
  const ce = document.querySelector('div[contenteditable="true"]');
  return ce ? (ce.innerText || '') : '';
})()"#;

const SEND_DOM_JS: &str = r#"(() => {
  const ta = document.querySelector('textarea, div[contenteditable="true"]');
  const root = ta ? (ta.closest('form') || ta.parentElement?.parentElement?.parentElement || document) : document;
  const btn = root.querySelector('[role="button"].ds-button--primary.ds-button--filled, button.ds-button--primary.ds-button--filled');
  if (!btn) return JSON.stringify({ ok: false });
  btn.click();
  return JSON.stringify({ ok: true });
})()"#;

fn run_deepseek_tab(
    ws_url: &str,
    target_url: &str,
    prompt: &str,
    deep_think: bool,
    session_file: Option<&std::path::Path>,
    files: &[std::path::PathBuf],
    ctx: &Context,
    on_text: &mut dyn FnMut(&str),
) -> Result<(Option<String>, String, String), AppError> {
    let started = Instant::now();
    let mut client = Client::connect(ws_url)?;
    if let Some(sf) = session_file {
        if sf.exists() {
            let n = client.import_cookies_and_storage(sf)?;
            ctx.log(
                LogLevel::Info,
                format!("已向浏览器注入 {} 条登录态 Cookies，刷新进入目标页", n),
            );
            client.navigate(target_url)?;
            std::thread::sleep(Duration::from_millis(1200));
        }
    }
    // 专用常驻页可能停在别的会话或首页：续接会话时导航过去；
    // 首页场景若已在 DeepSeek 站内则不动页面，避免打断正在输入的草稿。
    {
        let current = client
            .eval_js("location.href")
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();
        // 续接会话（target_url 带 /a/chat/s/）时导航过去；首页场景若已在
        // DeepSeek 站内则不动页面，避免打断正在输入的草稿。
        let is_chat = target_url.contains("/a/chat/s/");
        let need = if is_chat {
            !current.contains(target_url)
        } else {
            !current.contains("chat.deepseek.com")
        };
        if need {
            client.navigate(target_url)?;
            let deadline = Instant::now() + Duration::from_secs(15);
            while Instant::now() < deadline {
                let now = client
                    .eval_js("location.href")
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default();
                if now.contains("chat.deepseek.com") && now != "about:blank" {
                    break;
                }
                std::thread::sleep(Duration::from_millis(300));
            }
        }
    }
    let deadline = Instant::now() + COMPOSER_TIMEOUT;
    let mut ready = false;
    while Instant::now() < deadline {
        client.inject_control_badge("正在等待页面就绪");
        let p = client.eval_json(READY_JS).unwrap_or(Value::Null);
        if p.get("ready").and_then(Value::as_bool).unwrap_or(false) {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(600));
    }
    if !ready {
        return Err(AppError::Runtime(
            "等了 30 秒 chat.deepseek.com 输入框还没出来（请先运行 `ldeepseek login` 登录并导出 Cookies）".to_string(),
        ));
    }
    client.inject_control_badge("正在与 DeepSeek 对话");

    // 上传附件：DeepSeek 页面的 input[type=file] 常驻（accept 白名单覆盖图片/PDF/
    // Office/代码等）。CDP setFileInputFiles 直接塞文件，再触发 change 让 React
    // 完成上传，等待文件名出现在页面里才算就绪。
    if !files.is_empty() {
        let names: Vec<String> = files
            .iter()
            .map(|p| p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default())
            .collect();
        ctx.log(
            LogLevel::Info,
            format!("上传 {} 个附件：{}", files.len(), names.join("、")),
        );
        let n = client.set_file_input_files("input[type=file]", files)?;
        if n == 0 {
            return Err(AppError::Runtime(
                "DeepSeek 页面找不到文件上传控件（input[type=file]）".to_string(),
            ));
        }
        // 触发 change：setFileInputFiles 会派发 input/change，但有的 React 版本需要手动补发
        let _ = client.eval_js(
            "(() => { const el=document.querySelector('input[type=file]'); if(el){ el.dispatchEvent(new Event('change',{bubbles:true})); } return 'ok'; })()",
        );
        // 等上传完成：文件名出现在页面文本里（DeepSeek 会把附件名作为 chip 显示）
        let deadline = Instant::now() + Duration::from_secs(45);
        let mut uploaded = false;
        while Instant::now() < deadline {
            let body = client
                .eval_js("document.body.innerText || ''")
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_default();
            if names.iter().any(|n| !n.is_empty() && body.contains(n)) {
                uploaded = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        if !uploaded {
            ctx.log(
                LogLevel::Warn,
                "附件上传等待超时（未看到文件名 chip），仍继续发送文本".to_string(),
            );
        }
    }

    if deep_think {
        // 如果页面上有「深度思考 / DeepThink」开关且未激活，点一下开启
        let _ = client.eval_js(
            r#"(() => {
              const btn = Array.from(document.querySelectorAll('button, [role="button"]')).find(b => {
                const t = (b.innerText || '').trim();
                return t.includes('深度思考') || t.toLowerCase().includes('deepthink');
              });
              if (btn && btn.getAttribute('aria-pressed') !== 'true' && !btn.className.includes('selected')) {
                btn.click();
              }
            })()"#,
        );
        std::thread::sleep(Duration::from_millis(250));
    }

    let before = {
        let _ = client.eval_js(WAKE_LIST_JS);
        std::thread::sleep(Duration::from_millis(300));
        client.eval_json(SNAPSHOT_JS).unwrap_or(Value::Null)
    };
    let mut before_count = before.get("count").and_then(Value::as_u64).unwrap_or(0);
    let before_conv: Option<String> = before
        .get("conversation_id")
        .and_then(Value::as_str)
        .map(str::to_string);

    // 短提示走 CDP Input.insertText 触发最真实的 React 输入事件；长提示走 setter 避免卡顿
    if prompt.len() <= 2000 {
        let _ = client
            .eval_js("document.querySelector('textarea, div[contenteditable=\"true\"]')?.focus()");
        std::thread::sleep(Duration::from_millis(120));
        client.insert_text(prompt)?;
    } else {
        let set = client.eval_json(&set_input_js(prompt))?;
        if !set.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            return Err(AppError::Runtime("找不到 DeepSeek 输入框".to_string()));
        }
    }
    std::thread::sleep(Duration::from_millis(400));

    // 点真正的发送按钮（DeepSeek 网页上合成 Enter 不会触发发送）。
    // 注意：发送成功不一定会立刻清空输入框；页面跳转到 /a/chat/s/、消息数增加
    // 都算成功。旧逻辑 700ms 只看输入框，会把已发送误判成失败并重复点击。
    client.bring_to_front();
    std::thread::sleep(Duration::from_millis(250));
    let mut sent = false;
    for _attempt in 0..3 {
        let sb = client.eval_json(SEND_BTN_JS).unwrap_or(Value::Null);
        if !sb.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            std::thread::sleep(Duration::from_millis(400));
            continue;
        }
        let x = sb["x"].as_f64().unwrap_or(0.0);
        let y = sb["y"].as_f64().unwrap_or(0.0);
        client.click_point(x, y)?;
        std::thread::sleep(Duration::from_millis(1800));
        if let Ok(state) = client.eval_json(SENT_JS) {
            let empty = state.get("empty").and_then(Value::as_bool).unwrap_or(false);
            let in_chat = state
                .get("inChat")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let msgs = state.get("msgs").and_then(Value::as_u64).unwrap_or(0);
            if empty || in_chat || msgs > before_count {
                sent = true;
                break;
            }
        }
        // 坐标点击没触发时，回退 React 按钮的 DOM click
        let dom = client.eval_json(SEND_DOM_JS).unwrap_or(Value::Null);
        if dom.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            std::thread::sleep(Duration::from_millis(1800));
            if let Ok(state) = client.eval_json(SENT_JS) {
                let empty = state.get("empty").and_then(Value::as_bool).unwrap_or(false);
                let in_chat = state
                    .get("inChat")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let msgs = state.get("msgs").and_then(Value::as_u64).unwrap_or(0);
                if empty || in_chat || msgs > before_count {
                    sent = true;
                    break;
                }
            }
        }
        client.bring_to_front();
    }
    if sent {
        ctx.log(
            LogLevel::Info,
            "已写入 DeepSeek 输入框，点击发送按钮".to_string(),
        );
    }
    if !sent {
        return Err(AppError::Runtime(
            "DeepSeek 发送按钮点击后输入框仍有内容，未能发送（页面可能未就绪/后台标签页/额度限制）"
                .to_string(),
        ));
    }

    ctx.log(
        LogLevel::Info,
        if deep_think {
            "已发送，DeepSeek 正在深度思考（可能需要几十秒）…".to_string()
        } else {
            "已发送，等待 DeepSeek 回答…".to_string()
        },
    );
    let reply_deadline = Instant::now() + REPLY_TIMEOUT;
    let mut best = String::new();
    let mut conv_id: Option<String> = None;
    let mut stable_ticks = 0u8;
    let mut best_think = String::new();
    let mut empty_ticks = 0u8;
    let mut last_progress_tick = Instant::now();
    std::thread::sleep(Duration::from_millis(2000));

    let mut eval_failures = 0u32;
    while Instant::now() < reply_deadline {
        match client.eval_json(SNAPSHOT_JS) {
            Ok(mut snap) => {
                eval_failures = 0;
                if let Some(err) = snap.get("error").and_then(Value::as_str) {
                    if !err.trim().is_empty() {
                        return Err(AppError::Runtime(format!(
                            "DeepSeek 返回错误：{}（额度/限流/登录问题，稍后重试或换账号）",
                            err.trim()
                        )));
                    }
                }
                // 后台标签页里虚拟列表不渲染消息（count 恒 0）——先唤醒再采样，
                // 否则会把「已生成但没渲染」误报成 20 秒超时（2026-11-28 实测根因）。
                // 唤醒到 React 挂载节点之间有延迟，等 600ms 后再采，必要时多试几轮。
                let count0 = snap.get("count").and_then(Value::as_u64).unwrap_or(0);
                if count0 == 0 {
                    for _wake in 0..3 {
                        let _ = client.eval_js(WAKE_LIST_JS);
                        std::thread::sleep(Duration::from_millis(600));
                        if let Ok(resnap) = client.eval_json(SNAPSHOT_JS) {
                            let count2 = resnap.get("count").and_then(Value::as_u64).unwrap_or(0);
                            if count2 > 0 {
                                snap = resnap;
                                break;
                            }
                        }
                    }
                }
                if let Some(cid) = snap.get("conversation_id").and_then(Value::as_str) {
                    // 专用常驻页复用后残留上一轮会话的消息：新请求会跳到新会话页，
                    // conv 一变就重置基线，否则 count==before_count 恒成立、
                    // 新回答永远不满足 count > before_count 而被忽略（误报根因之二）。
                    let new_conv = before_conv.as_deref().map(|b| b != cid).unwrap_or(false);
                    if new_conv && conv_id.as_deref() != Some(cid) {
                        before_count = 0;
                    }
                    conv_id = Some(cid.to_string());
                }
                let count = snap.get("count").and_then(Value::as_u64).unwrap_or(0);
                let txt = snap.get("text").and_then(Value::as_str).unwrap_or("");
                let think = snap.get("think").and_then(Value::as_str).unwrap_or("");
                let generating = snap
                    .get("generating")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                // 接受条件：文本非空即为回答。专用常驻页里 before_count 会残留上一轮
                // 会话消息条数，新会话的 count 常常相同，不能再卡 count > before_count；
                // 发送按钮已点、会话 id 已出现，文本就是本次回答（content 里是 assistant
                // 节点提取，天然不含侧栏/用户提问）。
                let has_answer = !txt.trim().is_empty();
                if has_answer {
                    if think.chars().count() > best_think.chars().count() {
                        best_think = think.to_string();
                    }
                    if txt != best {
                        best = txt.to_string();
                        stable_ticks = 0;
                        on_text(&best);
                    } else if !generating {
                        stable_ticks += 1;
                        if stable_ticks >= 3 {
                            // 生成结束瞬间 DeepSeek 可能刚从分段节点重排成完整节点，返回前再抓一次
                            if let Ok(final_snap) = client.eval_json(SNAPSHOT_JS) {
                                if let Some(final_txt) =
                                    final_snap.get("text").and_then(Value::as_str)
                                {
                                    if final_txt.chars().count() >= best.chars().count() {
                                        best = final_txt.to_string();
                                    }
                                }
                                if let Some(final_think) =
                                    final_snap.get("think").and_then(Value::as_str)
                                {
                                    if final_think.chars().count() > best_think.chars().count() {
                                        best_think = final_think.to_string();
                                    }
                                }
                            }
                            ctx.log(
                                LogLevel::Info,
                                format!("DeepSeek 回答完成（{} 字）", best.chars().count()),
                            );
                            return Ok((conv_id, best, best_think));
                        }
                    }
                }
                // 页面已进入会话页却迟迟没有任何消息：DeepSeek 侧可能限流/审核/丢弃了请求。
                // 这种情况不能空等 240 秒，给用户一个可行动的错误。
                if count == 0 && conv_id.is_some() {
                    empty_ticks += 1;
                    // 专用页首次加载时前端资源/虚拟列表初始化可能拖到 20 秒以上，
                    // 给足 40 秒（32 tick）再判失败，避免把「慢启动」误报成限流。
                    if empty_ticks >= 32 {
                        return Err(AppError::Runtime(
                            "DeepSeek 会话已创建但约 40 秒内没有任何消息（可能被限流/审核/页面异常）；请稍后重试或换账号".to_string()
                        ));
                    }
                } else {
                    empty_ticks = 0;
                }
                if last_progress_tick.elapsed() >= Duration::from_secs(5) {
                    let phase = if txt.is_empty() && !think.is_empty() {
                        "深度思考中"
                    } else {
                        "生成中"
                    };
                    ctx.log(
                        LogLevel::Info,
                        format!(
                            "DeepSeek {phase}…（已 {} 秒，已收 {} 字）",
                            started.elapsed().as_secs(),
                            best.chars().count()
                        ),
                    );
                    last_progress_tick = Instant::now();
                }
            }
            Err(e) => {
                // 页面导航/重载会导致 per-target WebSocket 被重置；同一 target 的 ws_url 通常
                // 仍可重连。先重连一次，不要立刻把连接重置当成回答失败。
                if let Ok(fresh) = Client::connect(ws_url) {
                    client = fresh;
                    eval_failures = 0;
                    ctx.log(LogLevel::Warn, format!("CDP 连接被重置，已重连（{e}）"));
                    std::thread::sleep(Duration::from_millis(1200));
                    continue;
                }
                eval_failures += 1;
                ctx.log(
                    LogLevel::Warn,
                    format!("读取 DeepSeek 页面失败（{eval_failures}/3）：{e}"),
                );
                if eval_failures >= 3 {
                    return Err(AppError::Runtime(format!(
                        "DeepSeek 页面连续 {} 次无响应：{e}。请检查浏览器登录态/网络/配额，或重新运行 `ldeepseek login`",
                        eval_failures
                    )));
                }
            }
        }
        std::thread::sleep(Duration::from_millis(1200));
    }

    if !best.is_empty() {
        Ok((conv_id, best, best_think))
    } else {
        Err(AppError::Runtime(format!(
            "等了 {} 秒 DeepSeek 还没返回回答",
            REPLY_TIMEOUT.as_secs()
        )))
    }
}

pub fn build_registry(policy: Arc<dyn SafetyPolicy>) -> Registry {
    let mut reg = Registry::new().with_policy(policy);
    #[allow(unused_mut)]
    let mut cmds = vec![
        RegisteredCommand::from_app::<Check>(),
        RegisteredCommand::from_app::<Login>(),
        RegisteredCommand::from_app::<Ask>(),
    ];
    #[cfg(feature = "server")]
    cmds.push(RegisteredCommand::from_app::<serve::Serve>());
    for c in cmds {
        let name = c.schema.name.clone();
        reg.register(c)
            .unwrap_or_else(|e| panic!("注册命令 `{name}` 失败: {e}"));
    }
    reg
}

fn policy_for(backend: lilyco::Backend) -> Arc<dyn SafetyPolicy> {
    match backend {
        lilyco::Backend::Mcp => Arc::new(DenyElevated),
        #[allow(unreachable_patterns)]
        _ => Arc::new(Interactive),
    }
}

fn main() {
    let backend = lilyco::detect_registry_backend();
    let reg = build_registry(policy_for(backend));
    lilyco::run_registry_with("ldeepseek", reg, backend);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_contains_expected_commands() {
        let reg = build_registry(Arc::new(Interactive));
        let names: Vec<&str> = reg.visible().map(|c| c.name.as_str()).collect();
        assert!(names.contains(&"check"));
        assert!(names.contains(&"ask"));
        #[cfg(feature = "server")]
        assert!(names.contains(&"serve"));
    }
}
