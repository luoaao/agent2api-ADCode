# ADCode（agent2api-wasm-adcode）

接入 ADCode（`https://adcode.bluethenics.com`，Bluethenics 的免费 AI 编辑器）的 agent2api 提供商插件。

## 登录

- **邮箱密码登录 / 注册**（窗口内交互完成，不跳网页）：填 Firebase 账号的邮箱和密码；账号不存在自动
  `accounts:signUp` 注册；新账号需打开邮箱里的 ADCode 验证链接（发件人 `adcode@bluethenics.com`，标题
  `Verify your email for ADCode`，常进垃圾邮件/Junk）；`login.poll` 每几秒自动查验证状态。
- **粘贴 idToken**（+ 可选 Firebase refreshToken）：只填 idToken 约 1 小时后需重新登录；带 refreshToken
  可自动续期（refreshToken 会轮换，插件用 `account.update` CAS 写回）。
- 出口：部分网络直连 Firebase 域名（`identitytoolkit.googleapis.com` / `securetoken.googleapis.com`）会超时，
  此时给账号配网关代理即可（登录窗口左侧「网络」里选一个可用代理，账号后续沿用）；`adcode.bluethenics.com` 直连可用。
  0.1.2 起登录提交前会 `probe_firebase()` 预检：不通时 5 秒内提示「在登录窗口左侧「网络」里选代理」
  （不再等 30 秒超时报「上游单请求总期限已到」）；分组 `provider_category: agent`。
- Cloudflare 会拦无 User-Agent 请求（403 error code 1010），插件统一带 `User-Agent: agent2api-adcode/0.1.5`。

## 对话

`POST /v1/ai/tagflow/chat/completions`（Bearer idToken，OpenAI 兼容 SSE，原生 function tools）。
请求体按上游 `chatBody` 严格白名单清洗（只留 model/messages/tools/tool_choice/stream/stream_options/
max_tokens/max_completion_tokens/reasoning_effort）；`developer` 角色转 `system`、纯 text parts 合并成字符串、
图片 part 返回 400（`images-not-supported`）；强制 `stream:true` + `stream_options.include_usage:true`；
请求头带桌面端那套 `x-adcode-ai-source: agent` / `x-adcode-paid-credits: 1` / `x-adcode-ai-persona: coding-assistant`；
chunk 的 `model` 改回请求名。

`reasoning_effort` 按模型映射：`tagflow-code-flash-1` 只接受 `none/low/high/max`（`medium/xhigh/minimal`
会被上游以 `stream-interrupted` 中断），其余模型透传标准档位。

## 模型

`GET /v1/ai/tagflow/config`（免鉴权）：过滤掉 `billing:"wallet"` 的美元钱包模型（免费账号余额 0 必然 402）。
上架的 5 个：`tagflow-code-flash-1`、`tagflow-code-27b`（免费，creditRate 0）、`gpt-6-luna`、
`xpl-deepseek-v4.1-flash`、`xpl-deepseek-v4.1-flash-1017`（走每日免费积分/token）。

## 用量

`GET /v1/ai/tagflow/usage`：5 小时积分窗口（2200）、每周积分窗口（22000）、付费模型每周免费 token（1,540,000）、
当日请求/token 读数、美元钱包余额（有余额才显示）。

实测记录见仓库内 `README` 与上游开源实现（`github.com/bluethenics/adcode`，服务端在 `website/main` 分支）。

## 版本更新

- 0.1.5（2026-12-31）：区分上游临时限流（`upstream-rate-limit` / `rate-limit`）与账号周期额度窗口：临时限流走 `rate_limit`（按 `retry-after` 短冷却，默认 60s）并明确提示非账号额度耗尽；美元钱包/积分余额不足保留 HTTP 402 与 `balance` 分类；非 flash-1 模型的 `minimal` 推理档位映射为 `low`（上游不接受 `minimal`）；目录跳过 `enabled:false` 模型。
