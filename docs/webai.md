# lwebai — 四个网页 AI 的 CLI 调用与 OpenAI 兼容端点

## Goal

把 `lilyco-webai` 从「只会登录/多账号」补齐成与 `lchatgpt` / `ldeepseek` 同构的三件套：

| 命令 | 作用 | 安全级 |
|---|---|---|
| `lwebai login` | CDP 驱动真实登录页，保存 cookies + localStorage | T1 |
| `lwebai accounts/use/remove/status` | 多账号管理 | T0 / T1 |
| `lwebai ask -p <site> "问题"` | 走已登录的浏览器发一句，打印最终回复 | T1 |
| `lwebai probe -p <site>` | 现场探测 composer / 发送按钮 / 回复容器的候选选择器 | T0 |
| `lwebai serve` | 对外 OpenAI 兼容端点（默认 `127.0.0.1:8792/v1`） | T1 |

覆盖站点：豆包 `doubao`、千问 `qianwen`、Kimi `kimi`、ZCode `zcode`。

## Design & Why

### 1. 选择器外置到 TOML
网页改版只改配置不打补丁：`~/.config/lwebai/sites.toml`（或 `$LWEBAI_SITES`）整份覆盖内置默认值：

```toml
[[site]]
id = "doubao"
url = "https://www.doubao.com/chat/"
input = "textarea, div[contenteditable=\"true\"]"
send  = "button[aria-label*=\"发送\"], [data-testid=\"send-button\"]"
reply = "[data-testid=\"message_text_content\"], [class*=\"markdown\"]"
```

`lwebai probe` 打印当前页面实测到的候选选择器，用来校准这份文件。

### 2. 回显不是答案（本轮实测踩到的坑）
未登录时发一句 `hello-from-test`，页面把提问原样渲染在「最后一个 markdown 节点」里，
裸选择器会把这段回显当成模型回答返回（200 + `content: "hello-from-test"`）。
现在 `wait_reply` 带**发送前快照**：

- 只有「回复节点数增加」或「最后节点文本变化」才算候选；
- 若最终文本 trim 后等于提问，直接报 `只回显了提问（页面大概率未登录或选择器失效）`；
- 实测：同一请求由「200 假答案」变成 `502 + 结构化错误`，耗时 2.5s。

### 3. 与 serve 的契约
- `GET /v1/models` → 四个 `lwebai:<site>` 模型
- `POST /v1/chat/completions` → 取最后一条 `user` 消息作为 prompt，串行队列（`SerialQueue`）执行，
  可选 `Bearer` 鉴权（`--api-key` 或 `LWEBAI_SERVE_API_KEY`）
- `stream: true` 走 SSE（`data:` 增量 + `[DONE]`）
- 失败返回 OpenAI 形状的 `{"error":{"message","type","code"}}`，不返回 200 假数据

## 已知边界

- 四个站点的默认选择器是「通用共识」（composer + 最后一个 markdown 块），首次使用请 `probe` 校准。
- 未登录时 `ask` 会明确失败；`to_login_button` 出现在页面即视为未登录。
- `serve` 不做会话续接（每次都是新提问），多轮上下文靠调用方自己拼进 prompt。

## 验证

```bash
cargo test -p lilyco-webai            # 13 passed
cargo build -p lilyco-webai
./target/debug/lwebai serve --port 8792
curl -s localhost:8792/health         # {"ok":true,...}
curl -s localhost:8792/v1/models      # 4 个 lwebai:* 模型
curl -s -XPOST localhost:8792/v1/chat/completions \
  -d '{"model":"lwebai:doubao","messages":[{"role":"user","content":"hi"}]}'
# 未登录时: 502 {"error":{"message":"...只回显了提问..."}}
```
