# lchatgpt 生图稳定性测试报告

测试日期：2026-11-29
测试对象：`lchatgpt serve` 的 `POST /v1/images/generations`（dsh 等 OpenAI 兼容客户端实际调用路径）
源码：`/home/lilyco/code/lilyco-ai`（生效二进制 `/home/lilyco/.local/bin/lchatgpt` → `~/.cache/lilyco-build/target/debug/lchatgpt`）

## 测试环境

- 账号：lilyco42ovo@gmail.com（plus，KR/Seoul），凭据来自 `~/.local/share/lchatgpt/auth.json`
- 额度：`image_gen` 剩 120（每日 18:30 重置）；生图走 **chat 额度**（网页模型 gpt-6-2-thinking），不依赖已耗尽的 codex 额度
- serve：`127.0.0.1:8790`，`--max-queue 16 --rate-limit-per-hour 30`
- 浏览器：CDP `127.0.0.1:9229`（ego-lite chromium，登录态 chatgpt.com）

## 测试结果

| 测试项 | 结果 | 说明 |
|---|---|---|
| 冒烟（1 次真实生图） | PASS | 200，PNG 1254×1254，1.32 MB，耗时 31s |
| 连续 5 次不同 prompt | PASS 5/5 | 全部 200 + PNG 有效，耗时 29–43s，5 张 md5 全不同（不串图） |
| 错误路径：空/缺 prompt | PASS | 400 `prompt 不能为空` |
| 错误路径：`response_format=url` | PASS | 400（该端只回 b64_json，签名 URL 客户端打不开） |
| 并发 2 请求 | PASS 2/2 | 单许可 `chat_gate` 串行化生效：请求 1 31s、请求 2 57s（含排队 26s），墙钟 57s≈最慢请求，无抢焦点崩溃，两图 md5 不同 |
| health 端点 | PASS | 200，queue_depth 正常归零，images_this_hour 计数准确 |
| 核心单元测试 | PASS | `cargo test -p lilyco-chatgpt`：94 passed / 0 failed |

## 发现的问题

1. **生图前置依赖 CDP 登录态，chromium 会自行退出**：测试开始时 9229 的 chromium 已完全退出（进程消失、端口不监听），导致 serve 返回 400「连不上 CDP / 没有登录的 chromium」。用原 profile 重启即恢复：
   ```
   /usr/lib/chromium/chromium --user-data-dir=/home/lilyco/.local/share/ego-lite/profile-chrome \
     --remote-debugging-port=9229 --remote-debugging-address=127.0.0.1 \
     --no-first-run --no-default-browser-check
   ```
   这是环境前置问题，非生图代码缺陷；正常生图链路（写 prompt→点发送→REST 读回→download_file 取字节→base64）验证稳定。

2. **测试命令中 cargo 需用绝对路径 `/usr/bin/cargo`**：回放/非登录 shell 的 PATH 未必包含 cargo，否则退出码 127。

## 结论

lchatgpt 生图功能本身**稳定**：连续 + 并发均 100% 成功，图片有效、无串图、错误路径清晰、无回归。唯一脆弱点是外部 CDP 浏览器登录态的存活，属运维前置条件；建议 serve 侧在未来增加「CDP 断连时自动拉起/明确提示」以降低维护成本。本次未改动代码（纯测试）。
