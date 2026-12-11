# maclean-nightly（Cloudflare Worker）

GitHub 仓库维度的 `schedule` 事件在本仓不投递（全仓 `event=schedule` run 数为 0，
已排除分支、workflow 状态、cron 语法、平台事故）。本 Worker 从外部定时触发
`windows-ci.yml`，并在失败时回推飞书告警。

## 架构

```
Cloudflare Cron Trigger (0 18 * * 1,3,5 UTC = 02:00 CST，每周二/四/六)
# 注：Cron 按 UTC 计时，CST 二/四/六 02:00 对应 UTC 一/三/五 18:00（星期 -1）。
        │  POST /repos/.../actions/workflows/windows-ci.yml/dispatches
        ▼
GitHub Actions（inputs.include_ignored=true，等价原夜间路径）
        │  workflow_run 事件 completed
        ▼
POST /hooks/gh  ── 校验签名 ── 结论 ∈ {failure, cancelled, timed_out}
        │
        ▼
飞书群机器人 Webhook（成功 / 跳过 / 待审批不打扰）
```

**不轮询 run 状态**：一次 CI 要 4~5 分钟，Worker 单请求等不起；结论由 GitHub
主动回推。Worker 只做触发和转发，不存状态。

## 文件

| 文件 | 作用 |
|---|---|
| `wrangler.toml` | Worker 名、账号 ID、cron、非敏感 vars |
| `src/index.js` | `scheduled` 触发 dispatch；`fetch` 提供健康检查、手动补跑、Webhook 回调 |

## 需要准备的凭据

### 1. GitHub 细粒度 PAT（dispatch 用）

创建页：`https://github.com/settings/personal-access-tokens/new`

- **Repository access**：Only select repositories → `maclean`
- **Permissions**：
  - `Actions` → **Read and write**（必须）
  - `Metadata` → Read-only（自动带上）
  - `Administration` → Read and write：**仅当要让 Worker 自动建 Webhook 时**才给；不给则 Webhook 手动建（见下）
- **Expiration**：一年。PAT 到期前需要换新，这是本方案唯一的长期维护点。

### 2. 飞书群机器人 Webhook（可选，强烈建议）

群设置 → 机器人 → 添加自定义机器人，拿到 `https://open.feishu.cn/.../bot/v2/hook/...`。
不配置时 Worker 只把告警记到日志，不推消息。

### 3. Webhook 签名密钥

随机串一串（32 位以上即可），同时填到 GitHub Webhook 的 Secret 和 Worker secret，
用来校验回调确实来自 GitHub。

## Secrets 注入

以下值都通过 `wrangler secret put` 注入，**不要写进代码或 `wrangler.toml`**：

| Secret | 说明 |
|---|---|
| `GITHUB_TOKEN` | 第 1 项的细粒度 PAT（`github_pat_...`） |
| `GH_WEBHOOK_SECRET` | 第 3 项随机串，用于校验 Webhook 签名 |
| `LARK_WEBHOOK` | 第 2 项飞书机器人地址；留空则不推消息 |
| `MANUAL_SECRET` | 可选。配了之后 `POST /dispatch` 必须带 `x-manual-secret` 头；不配则该入口仅本地调试用 |

```bash
cd ops/cloudflare-nightly
npx wrangler@latest secret put GITHUB_TOKEN
npx wrangler@latest secret put GH_WEBHOOK_SECRET
npx wrangler@latest secret put LARK_WEBHOOK
# 可选
npx wrangler@latest secret put MANUAL_SECRET
```

## 本地开发

```bash
npx wrangler@latest dev
```

- 健康检查：`curl http://localhost:8787/`
- 手动补跑（本地未配 `MANUAL_SECRET` 时可直接调）：

```bash
curl -X POST http://localhost:8787/dispatch
```

> 本地 `wrangler dev` 不会自动跑 Cron Trigger；要验证夜间路径就用上面的手动入口。

## 部署

```bash
cd ops/cloudflare-nightly
CLOUDFLARE_API_TOKEN=<cf token> npx wrangler@latest deploy
```

部署完成后 Worker 地址形如 `https://maclean-nightly.<子域>.workers.dev`。

## 仓库 Webhook 配置（手动建时）

仓库 → Settings → Webhooks → Add webhook：

| 字段 | 值 |
|---|---|
| Payload URL | `https://maclean-nightly.<子域>.workers.dev/hooks/gh` |
| Content type | `application/json`（不要选 form-urlencoded，签名对不上） |
| Secret | 与 `GH_WEBHOOK_SECRET` 相同的随机串 |
| Events | Let me select individual events → 只勾 **Workflow runs** |

保存后 GitHub 会立刻发一个 `ping`；Worker 日志里返回 200 即链路通。

## 告警口径

只在 `conclusion` 属于 `failure` / `cancelled` / `timed_out` 时推飞书；
`success`、`skipped`、`action_required` 不打扰。消息含工作流名、run 号、分支、
触发事件和 run 链接。

## 轮换与排查

- **PAT 过期**：dispatch 会返回 401/403，Worker 日志可见；重建 PAT 后
  `wrangler secret put GITHUB_TOKEN` 覆盖即可。
- **Webhook 403**：签名对不上，先核对两侧 Secret 是否一致、Content type 是否为 JSON。
- **收不到失败告警**：先在 GitHub Actions 页确认 run 真的结束了；再看 Worker
  日志里 `/hooks/gh` 命中的是哪条过滤（other workflow / not completed / ok）。
- **CF token 本身**：部署用的 API Token 与运行时无关，Worker 跑起来后不再需要它。
