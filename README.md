> Native deployment update: [PostgreSQL migration and configuration](POSTGRES_DEPLOYMENT.md).

# Atrium

Atrium 是一个 Rust + SQLite 的原生评论后端，当前 `master` 面向 Railway 部署。对外接口以原 Cloudflare Worker 版本的 native website/page/comment API 为准，旧的 GitHub Issues / utterances 兼容接口不再作为 `master` 的公开契约。

## 功能特性

- 原生站点、页面、评论模型：`websites` / `pages` / `comments`
- SQLite 持久化，启动时自动创建数据库目录并执行迁移
- Railway 友好：自动读取 `PORT`，默认监听 `0.0.0.0:$PORT`
- HttpOnly Cookie + Bearer JWT 双模式认证
- Account Center cookie introspection 登录桥接
- 站点管理员、超级管理员、封禁、评论删除/编辑权限
- 评论 reaction、快速 Referer 页面识别、发现配置查询

## 本地运行

```bash
export ATRIUM_JWT_SECRET="change-me-to-at-least-16-bytes"
export ATRIUM_DATABASE_URL="sqlite:///tmp/atrium.db"
cargo run --features server --bin atrium-server
```

访问 `http://localhost:3000/` 可看到服务入口说明。

## Railway 部署

Railway 可以直接使用仓库里的 `Dockerfile` 构建服务。建议挂载一个 volume 到 `/data`，并使用 SQLite 文件路径作为数据库地址。

必填环境变量：

- `ATRIUM_JWT_SECRET`：至少 16 字节；可以是普通字符串、标准 base64 或 URL-safe base64
- `ATRIUM_DATABASE_URL`：建议 `sqlite:///data/atrium.db`

常用环境变量：

- `ATRIUM_BASE_URL`：服务公网地址，例如 `https://atrium.example.com`
- `ATRIUM_CORS_ORIGIN`：允许携带 cookie 的前端 origin
- `ACCOUNT_BASE_URL` 或 `ACCOUNT_ISSUER`：Account Center 地址
- `ACCOUNT_AUDIENCE`：调用 Account Center introspection 时使用的 audience
- `ACCOUNT_INTERNAL_SECRET`：调用 Account Center introspection 的内部密钥
- `ATRIUM_SUPER_ADMIN_ACCOUNT_IDS`：逗号分隔的超级管理员账号标识、邮箱或登录名
- `ATRIUM_DISCOVERY_PUBLIC_JWK`：发现协议返回的公开 JWK JSON
- `ATRIUM_DISCOVERY_KEY_ID`：发现协议 key id

Railway 会提供 `PORT`，无需手动设置 `ATRIUM_LISTEN`。如果本地或其他平台需要固定监听地址，可设置：

```bash
ATRIUM_LISTEN=0.0.0.0:3000
```

## 可选博客内容后端

默认只启动评论服务，既有评论接口和数据不会因为博客模块而改变。将
`ATRIUM_BLOG_ENABLED=true` 后，Atrium 会在同一个进程中启用单博客的
Notion 同步、SQLite 快照、Webhook inbox、同步任务和缓存失效 outbox。
公开请求只读取已提交的快照，绝不会把 Notion token 或上游响应直接暴露出去。

启用时需要：

- `ATRIUM_BLOG_DATABASE_URL`：内容库路径，默认 `sqlite:///data/blog.db`。
- `NOTION_INTEGRATION_TOKEN` 和 `NOTION_DATA_SOURCE_ID`：只读 Notion integration 与唯一数据源。
- `BLOG_REVALIDATE_URL` 和 `BLOG_REVALIDATE_TOKEN`：固定 Somnium
  `/api/cache/revalidate` 回调地址及专用 Bearer 密钥。
- `BLOG_ADMIN_SYNC_TOKEN`：仅用于 `/api/v1/blog/admin/*` 的 scoped Bearer token。

常用可选项：

- `NOTION_API_VERSION`：默认 `2025-09-03`。
- `NOTION_WEBHOOK_VERIFICATION_TOKEN`：正式 Webhook HMAC token；配置后优先于任何
  数据库 enrollment token，且不会被 Webhook 覆盖。
- `NOTION_API_BASE_URL`：默认 `https://api.notion.com/v1`。仅用于本地/集成测试时可改为
  fake Notion 的 `/v1` 基址；`ATRIUM_NOTION_API_BASE_URL` 仍兼容为临时别名。
- `BLOG_SORT_BY_DATE`：`true` 时按日期倒序；默认保留数据源顺序。
- `BLOG_TIMEZONE`：默认 `Asia/Shanghai`，也接受固定 `+HH:MM` 偏移。
- `BLOG_SYNC_INTERVAL_SECONDS`：巡检间隔，默认 300 秒。
- `BLOG_DOCUMENT_REFRESH_SECONDS`：未编辑正文和 Notion 文件 URL 的最长复用期，默认 900 秒。
- `BLOG_CALLBACK_TIMEOUT_SECONDS`：缓存回调超时，默认 10 秒。

启用的公开接口位于 `/api/v1/blog`：`GET /posts`、`/posts/by-slug`、
`/posts/{pageId}/document`、`/posts/{pageId}/og`、`/tags` 和 `/search`。成功读取统一返回
`{data, meta}`，其中 `meta` 包含快照 revision；首次同步尚未成功时返回明确的 503。
管理员可提交 `POST /api/v1/blog/admin/sync`（`{"mode":"full"}` 或
`{"mode":"page","pageId":"..."}`）并以 `GET /api/v1/blog/admin/sync/{jobId}` 查询状态，两个接口都要求
`Authorization: Bearer $BLOG_ADMIN_SYNC_TOKEN`。

### 首次 Notion Webhook enrollment

建议直接配置 `NOTION_WEBHOOK_VERIFICATION_TOKEN`。如果创建 Notion subscription 前还拿不到它，
可由管理员完成一次受控 enrollment：

1. 以 `BLOG_ADMIN_SYNC_TOKEN` 调用
   `POST /api/v1/blog/admin/webhook-enrollment`，正文 `{"mode":"begin"}`。这会打开 15 分钟窗口。
2. 在窗口内让 Notion 向 `/api/v1/blog/webhooks/notion` 发出首次 verification 请求。服务只将 token
   记录为 pending，不会启用它，也不会记录到日志。
3. 以管理员身份 `GET /api/v1/blog/admin/webhook-enrollment` 读取 pending token，并先在 Notion
   控制台输入它、完成该 subscription 的验证。
4. 仅在 Notion 控制台验证成功后，管理员调用相同端点并提交
   `{"mode":"confirm","token":"<pending token>"}`。此时 token 才成为 active，窗口会关闭。

enrollment 管理响应都带 `Cache-Control: no-store`。未认证的请求只能在打开窗口内存入一个 pending
token，不能读取、覆盖 active token 或自动确认它。正式事件使用原始 body 的
`X-Notion-Signature` HMAC-SHA256 校验，先落 durable inbox，再由后台任务同步。回调失败和 Notion
429 都会按持久化任务重试；单页 callback 数据超过 200 条或含 Somnium 不接受的旧 slug 时会安全降级为
`scope: "site"` 的空 changes 通知。

## 主要接口

认证：

- `POST /api/v1/auth/account`
- `GET /api/v1/auth/account/authorize`
- `GET /api/v1/auth/account/callback`
- `POST /api/v1/auth/refresh`
- `DELETE /api/v1/auth/session`
- `GET /api/v1/auth/me`

站点与页面：

- `POST /api/v1/websites`
- `GET /api/v1/websites`
- `GET /api/v1/websites/{websiteKey}`
- `PATCH /api/v1/websites/{websiteKey}`
- `GET /api/v1/websites/{websiteKey}/admins`
- `POST /api/v1/websites/{websiteKey}/admins`
- `DELETE /api/v1/websites/{websiteKey}/admins/{userId}`
- `PUT /api/v1/websites/{websiteKey}/pages/{pageKey}`
- `GET /api/v1/websites/{websiteKey}/pages`
- `GET /api/v1/websites/{websiteKey}/pages/{pageKey}`

评论：

- `GET /api/v1/websites/{websiteKey}/pages/{pageKey}/comments`
- `POST /api/v1/websites/{websiteKey}/pages/{pageKey}/comments`
- `PATCH /api/v1/websites/{websiteKey}/comments/{commentId}`
- `DELETE /api/v1/websites/{websiteKey}/comments/{commentId}`
- `PUT /api/v1/websites/{websiteKey}/comments/{commentId}/reactions/{content}`
- `DELETE /api/v1/websites/{websiteKey}/comments/{commentId}/reactions/{content}`
- `GET /api/v1/comments/current`
- `POST /api/v1/comments/current`

管理与发现：

- `GET /api/v1/websites/{websiteKey}/admin/comments`
- `GET /api/v1/websites/{websiteKey}/bans`
- `POST /api/v1/websites/{websiteKey}/bans`
- `DELETE /api/v1/websites/{websiteKey}/bans/{userId}`
- `GET /api/v1/discovery/public-key`
- `GET /docs/discovery`

## 测试

默认测试目标是 Rust server + SQLite：

```bash
python3 scripts/test.py
```

等价于：

```bash
cargo test --features "server,test-utils" --no-fail-fast
```

## 许可证

本项目使用 `Apache-2.0`，许可证全文见 `LICENSE`。
