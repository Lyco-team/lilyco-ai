//! `lwebai serve` —— 把豆包 / 千问 / Kimi / ZCode 的网页对话暴露成 OpenAI 兼容端点。
//!
//! 默认 `127.0.0.1:8792/v1`，与 `lchatgpt`(8790) / `ldeepseek`(8791) 并列，
//! 同一个 `/v1/chat/completions` 契约，模型名形如 `lwebai:doubao`。

use std::convert::Infallible;
use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use lilyco::prelude::*;
use lilyco_webchat_core::guard::{verify_bearer, SerialQueue};
use lilyco_webchat_core::session::{estimated_usage, message_text};
use serde_json::{json, Value};

use crate::chat::ask_site;
use crate::sites::{self, Site};

const DEFAULT_HOST: &str = "127.0.0.1";
const DEFAULT_PORT: u16 = 8792;

#[derive(App)]
#[app(
    name = "serve",
    run = "run_serve",
    safety = "t1",
    about = "Expose the selected web AI sites (doubao / qianwen / kimi / zcode) as a local OpenAI-compatible endpoint (127.0.0.1:8792/v1) with a serial queue and optional Bearer auth. Safety T1: drives a logged-in browser session."
)]
pub struct Serve {
    #[arg(about = "Port to listen on (0 means 8792)", default = 0)]
    pub port: u16,
    #[arg(about = "Bind host (empty means 127.0.0.1)", default = "")]
    pub host: String,
    #[arg(about = "CDP endpoint, e.g. http://127.0.0.1:9229", default = "")]
    pub cdp: String,
    #[arg(about = "Optional Bearer API key (also reads LWEBAI_SERVE_API_KEY)", default = "")]
    pub api_key: String,
    #[arg(about = "Max queued requests (0 means 16)", default = 0)]
    pub max_queue: u16,
}

struct Config {
    cdp: String,
    api_key: Option<String>,
    queue: SerialQueue,
    sites: Vec<Site>,
}

fn api_error(status: StatusCode, msg: impl Into<String>) -> Response {
    (
        status,
        Json(json!({
            "error": {
                "message": msg.into(),
                "type": "invalid_request_error",
                "code": null
            }
        })),
    )
        .into_response()
}

fn authorized(cfg: &Config, headers: &HeaderMap) -> Result<(), Response> {
    let raw = headers.get("authorization").and_then(|v| v.to_str().ok());
    if verify_bearer(raw, cfg.api_key.as_deref()) {
        Ok(())
    } else {
        Err(api_error(
            StatusCode::UNAUTHORIZED,
            "缺少或错误的 Bearer API Key",
        ))
    }
}

fn pick_site(cfg: &Config, model: &str) -> Result<Site, String> {
    let raw = model.trim();
    if raw.is_empty() {
        return cfg
            .sites
            .first()
            .cloned()
            .ok_or_else(|| "服务端没有配置任何站点".to_string());
    }
    let id = raw.split_once(':').map(|(_, r)| r).unwrap_or(raw);
    sites::get(&cfg.sites, id).map_err(|e| format!("{e}"))
}

fn last_user_text(messages: &[Value]) -> String {
    messages
        .iter()
        .rev()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        .map(message_text)
        .unwrap_or_default()
}

async fn health() -> Json<Value> {
    Json(json!({"ok": true, "service": "lwebai", "version": env!("CARGO_PKG_VERSION")}))
}

async fn models(State(cfg): State<Arc<Config>>, headers: HeaderMap) -> Response {
    if let Err(r) = authorized(&cfg, &headers) {
        return r;
    }
    let data: Vec<Value> = cfg
        .sites
        .iter()
        .map(|s| {
            json!({
                "id": sites::model_name(s),
                "object": "model",
                "owned_by": "lilyco-webai",
                "site": s.id,
            })
        })
        .collect();
    Json(json!({"object": "list", "data": data})).into_response()
}

async fn chat_completions(
    State(cfg): State<Arc<Config>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Err(r) = authorized(&cfg, &headers) {
        return r;
    }
    let Ok(req) = serde_json::from_str::<Value>(&body) else {
        return api_error(StatusCode::BAD_REQUEST, "请求体不是合法 JSON");
    };
    let messages = req
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if messages.is_empty() {
        return api_error(StatusCode::BAD_REQUEST, "messages 不能为空");
    }
    let prompt = last_user_text(&messages);
    if prompt.trim().is_empty() {
        return api_error(StatusCode::BAD_REQUEST, "最后一条 user 消息没有文本内容");
    }
    let site = match pick_site(&cfg, req.get("model").and_then(Value::as_str).unwrap_or("")) {
        Ok(s) => s,
        Err(e) => return api_error(StatusCode::BAD_REQUEST, e),
    };
    let stream = req.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let model = sites::model_name(&site);

    let Some(_permit) = cfg.queue.acquire().await else {
        return api_error(StatusCode::TOO_MANY_REQUESTS, "队列已满，稍后再试");
    };
    let cdp = cfg.cdp.clone();
    let job = tokio::task::spawn_blocking(move || {
        let r = ask_site(&site, &prompt, &cdp);
        (r, prompt, model)
    });
    let (result, prompt, model) = match job.await {
        Ok(v) => v,
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, format!("任务调度失败: {e}")),
    };
    let (text, cdp_used) = match result {
        Ok(v) => (
            v.get("text").and_then(Value::as_str).unwrap_or("").to_string(),
            v.get("cdp").and_then(Value::as_str).unwrap_or("").to_string(),
        ),
        Err(e) => return api_error(StatusCode::BAD_GATEWAY, format!("{e}")),
    };
    let id = format!("lwebai-{}", std::process::id());
    if !stream {
        return Json(json!({
            "id": id,
            "object": "chat.completion",
            "created": std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            "model": model,
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": text},
                "finish_reason": "stop"
            }],
            "usage": estimated_usage(&prompt, &text),
            "lilyco": {"site": model, "cdp": cdp_used}
        }))
        .into_response();
    }

    let head = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": null}]
    });
    let tail = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
    });
    let stream = async_stream::stream! {
        yield Ok::<_, Infallible>(Event::default().data(head.to_string()));
        yield Ok(Event::default().data(tail.to_string()));
        yield Ok(Event::default().data("[DONE]"));
    };
    Sse::new(stream).keep_alive(KeepAlive::default()).into_response()
}

pub fn run_serve(app: &Serve, ctx: &Context) -> Result<Value, AppError> {
    let host = if app.host.trim().is_empty() { DEFAULT_HOST } else { app.host.trim() };
    let port = if app.port == 0 { DEFAULT_PORT } else { app.port };
    let api_key = if !app.api_key.trim().is_empty() {
        Some(app.api_key.trim().to_string())
    } else {
        std::env::var("LWEBAI_SERVE_API_KEY").ok().filter(|s| !s.trim().is_empty())
    };
    let sites = sites::load()?;
    let cfg = Arc::new(Config {
        cdp: app.cdp.clone(),
        api_key: api_key.clone(),
        queue: SerialQueue::new(if app.max_queue == 0 { 16 } else { app.max_queue as usize }),
        sites,
    });
    let app_router = Router::new()
        .route("/health", get(health))
        .route("/v1/models", get(models))
        .route("/v1/chat/completions", post(chat_completions))
        .with_state(cfg);
    let bind = format!("{host}:{port}");
    ctx.log(LogLevel::Info, format!("lwebai serve 监听 http://{bind}/v1"));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| AppError::Runtime(format!("tokio runtime 启动失败: {e}")))?;
    let bind_for_log = bind.clone();
    runtime
        .block_on(async move {
            // 必须在 tokio 运行时内绑定：std 的阻塞 socket 不允许注册到 runtime
            let listener = tokio::net::TcpListener::bind(&bind)
                .await
                .map_err(|e| AppError::Runtime(format!("绑定 {bind} 失败: {e}")))?;
            axum::serve(listener, app_router)
                .with_graceful_shutdown(async {
                    let _ = tokio::signal::ctrl_c().await;
                })
                .await
                .map_err(|e| AppError::Runtime(format!("serve 退出: {e}")))
        })?;
    let bind = bind_for_log;
    Ok(json!({"ok": true, "bind": bind}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        Config {
            cdp: String::new(),
            api_key: None,
            queue: SerialQueue::new(4),
            sites: sites::defaults(),
        }
    }

    #[test]
    fn model_prefix_selects_the_site() {
        let c = cfg();
        assert_eq!(pick_site(&c, "lwebai:kimi").map(|s| s.id).unwrap_or_default(), "kimi");
        assert_eq!(pick_site(&c, "zcode").map(|s| s.id).unwrap_or_default(), "zcode");
        assert!(pick_site(&c, "gpt-5").is_err());
    }

    #[test]
    fn only_the_last_user_message_becomes_the_prompt() {
        let msgs = vec![
            json!({"role": "user", "content": "第一问"}),
            json!({"role": "assistant", "content": "答"}),
            json!({"role": "user", "content": "第二问"}),
        ];
        assert_eq!(last_user_text(&msgs), "第二问");
    }
}
