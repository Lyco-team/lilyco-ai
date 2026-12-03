# 网页 AI 附件上传（lchatgpt / ldeepseek / lwebchat-core）

## Goal

让 CLI 与对外 OpenAI 兼容接口都能携带**本轮提问的附件**（图片 / 文件），
由 `lilyco-webchat-core` 统一解析、落盘、交给 CDP 驱动上传到网页 composer，
请求结束（含流式、含早退）后自动清理临时文件。

覆盖的三个面：
- `lchatgpt ask --file <path>`（可重复）
- `ldeepseek ask --files ...`
- `POST /v1/chat/completions` 的 `messages[].content[]` 支持 `image_url`(data URI / 裸 base64) 与 `input_file`/`file`(base64)

## Design & Why

### 1. 只解析最后一条 user 消息
`attachments::extract()` 只取 `messages` 中最后一条 `role=user` 的 content 数组。
理由：历史轮次的图片早已随会话保存在网页侧，重复上传既浪费额度，也会在 composer 里堆出
一串重复缩略图，干扰模型对「本轮附了什么」的判断。

### 2. 拒绝 http(s) 远程 URL
`decode_image_url` 只接受 `data:` URI 与裸 base64，遇到 `http(s)://` 直接报错。
理由：代下载远程 URL 会把网关变成 SSRF 跳板，也绕开了调用方的额度边界；
需要远程图片请调用方自己取回后按 data URI 传入。

### 3. 临时文件命名与清理时机
落盘文件名带 `.attach-<pid>` 前缀，`cleanup()` 统一删除。
- **lchatgpt**：附件路径随 `Job::Chat { files }` 进排队的 job，`run_job` 在
  `run_job_inner` 返回后（成功或失败都）清理。**不能在 handler 里提前删**——
  job 是异步入队执行的，提前删会让 worker 拿到失效路径。
- **ldeepseek**：`AttachmentGuard(Vec<PathBuf>)` 用 `Drop` 做 RAII，
  覆盖提前 return 与流式结束两条路径。

### 4. 带附件的请求不走增量续聊分支
`lchatgpt` 的续聊快路径条件加了 `&& files.is_empty()`：带附件时必须走完整 composer
上传流程，不能拿「增量 delta 直接续聊」的捷径，否则附件根本不会被上传。

## 已知边界

- 仅支持「本轮」附件；多轮历史附件不重放。
- 未内置单文件大小/数量上限（遵循网页端 composer 自身限制）；如需硬限制应在
  TOML 配置外置后由 `extract()` 校验。
- 上传等待靠 `wait_for_attachment_chips` 轮询 composer 缩略图出现，
  网页 DOM 改版时需要同步调整该选择器。

## 验证

```bash
cargo test -p lilyco-webchat-core        # 17 passed（含 attachments 7 项）
cargo test -p lilyco-deepseek -p lilyco-chatgpt
cargo check -p lilyco-chatgpt -p lilyco-deepseek -p lilyco-webchat-core --tests
```
