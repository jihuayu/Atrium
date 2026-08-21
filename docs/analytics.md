# Atrium 访问统计设计（PV / UV / 在线人数 / 地区 / 设备）

面向「博客部署在 Vercel、评论后端是 Atrium」的场景，把访问统计做进 Atrium，复用已有的
`websites` / `pages` 模型、origin 归属与 discovery 协议，不引入第三方统计服务。

- 目标指标：页面 PV、站点 PV、访客数（UV）、会话数、实时在线人数、地区分布、设备/系统/浏览器分布、来源分布。
- 约束：SQLite（Railway）与 D1（Worker）双后端共用一套 SQL；无常驻内存、无 Redis、无 WebSocket。
- 原则：只写聚合，不留原始日志；不落库 IP；写放大可控（单次 PV ≈ 4 次去重判定 + 1 次批量 upsert）。

---

## 1. 为什么统计要放在 Atrium，而不是 Vercel 侧

博客本身是 Vercel 上的静态/SSR 站点，Atrium 是它已经在调用的评论后端。这决定了几件事：

1. **Atrium 看不到博客的页面请求。** 后端中间件里加埋点没有意义——它只能看到自己的 API 调用。
   页面级 PV 必须由浏览器主动上报。
2. **站点归属信息已经有了。** `website_origins` + discovery 已经能把一个 `Referer`
   映射到 `website`，`page_key_from_url()` 已经能把 URL 归一化成稳定的页面键。统计直接复用，
   不需要用户额外配置 `website_key`。
3. **数据和评论在同一个库。** 「这篇文章 120 次阅读 / 3 条评论」可以一次查出来，
   后台也只需要一套鉴权（`website_admins` / super admin）。

所以方案是：**浏览器埋点上报 → Atrium 归一化 + 聚合 → 公开读页面计数、管理端读明细。**

---

## 2. 数据模型

迁移文件：`migrations/0010_analytics.sql`。7 张表，分三层。

### 2.1 会话层（唯一的"半明细"表）

`analytics_sessions` —— 每个浏览器标签页的一次会话一行。它同时承担四件事，
避免为在线人数单独引入存储：

| 用途 | 依据 |
| --- | --- |
| 在线人数 | `is_active = 1 AND last_seen_at >= now - 5min` |
| 实时分布 | 同上，按 `country` / `device_type` / `last_page_key` 分组 |
| 会话指标 | `pageviews`（跳出判定）、`engaged_seconds`（停留时长） |
| 维度快照 | 地区/设备/系统/浏览器/来源在会话首次写入时定格，后续 PV 直接复用 |

行数量级 = 会话数 × 保留天数（默认 90 天），个人博客通常几万行以内。

### 2.2 汇总层（读路径只碰这些表）

| 表 | 主键 | 内容 |
| --- | --- | --- |
| `analytics_site_daily` | `(website_id, day)` | 站点日 PV / UV / 会话数 / 爬虫 PV |
| `analytics_page_daily` | `(website_id, page_key, day)` | 页面日 PV / UV |
| `analytics_page_totals` | `(website_id, page_key)` | 页面累计 PV / UV + URL / 标题 |
| `analytics_site_totals` | `website_id` | 站点累计 PV / UV / 会话数 |
| `analytics_dimension_daily` | `(website_id, day, dimension, value)` | 维度日 PV / 会话数 |

`analytics_dimension_daily` 用一张宽表承载全部维度（`country` / `region` / `city` /
`device` / `os` / `browser` / `referrer` / `language`），新增维度不需要改 schema。

这里有一个刻意的语义选择：维度表记的是 **PV 和会话数，不是 UV**。
因为地区/设备是会话级快照（同一访客换设备就是另一条会话），会话数是这个粒度上
唯一既精确又免去重开销的口径。UV 只在站点级和页面级提供。

### 2.3 去重层

`analytics_unique_marks(website_id, scope, scope_key, period, visitor_key)` —— 复合主键即去重键。

- `scope` = `site`（`scope_key` 为空）或 `page`（`scope_key` = `page_key`）
- `period` = `d:YYYY-MM-DD`（当日）或 `all`（累计）

写入用 `INSERT ... ON CONFLICT DO NOTHING RETURNING 1`：**返回行说明这是该 scope+period 内的新访客**，
于是把对应汇总表的 `visitors` 加一。这样 UV 是精确值而不是估算，且不需要在读路径做 `COUNT(DISTINCT)`。

`period` 用 `d:` 前缀而不是裸日期，是为了让区间查询天然排除 `all`
（`'a' < 'd'`，所以 `period BETWEEN 'd:2026-01-01' AND 'd:2026-08-21'` 不会误命中累计标记）。

顺带得到一个好处：**任意时间区间的精确 UV** 可以直接查

```sql
SELECT COUNT(DISTINCT visitor_key) FROM analytics_unique_marks
WHERE website_id = ?1 AND scope = 'site' AND scope_key = ''
  AND period >= 'd:2026-08-01' AND period <= 'd:2026-08-21'
```

而不用担心"日 UV 相加会重复计算"的老问题。

### 2.4 `analytics_meta`

`key -> value` 的小状态表，目前只存 `gc_last_run_at`，用于给清理任务限流（见 §6）。

---

## 3. 访客识别

UV 的准确度取决于 `visitor_key` 怎么来。分两级：

1. **客户端 ID（首选）。** 追踪脚本在 `localStorage['atrium.vid']` 存一个 16 字节随机值
   （base64url）。脚本跑在博客自己的 origin 上，所以这是**第一方存储**，不受第三方
   Cookie 限制影响。服务端只校验格式 `^[A-Za-z0-9_-]{8,64}$`。
2. **服务端派生（兜底）。** 客户端没给或格式非法时：

   ```
   visitor_key = base64url(HMAC-SHA256(salt, "atrium-analytics-v1|" + website_key + "|" + ip + "|" + ua + "|" + accept_language))[..22]
   ```

   `salt` 取 `ATRIUM_ANALYTICS_SALT`，未配置则退化为 `ATRIUM_JWT_SECRET`。
   **IP 只参与哈希，不入库、不出现在任何响应里。**

会话 ID 同理：优先用客户端 `sessionStorage['atrium.sid']`，否则由
`HMAC(salt, visitor_key + "|" + 30分钟时间桶)` 派生，保证兜底路径下同一访客的连续
请求仍然归到一个会话。

已登录用户会把 `user_id` 记到会话行上，但 UV 口径仍走 `visitor_key`，避免登录/未登录
状态切换导致同一个人被算两次。

**权衡：** 客户端 ID 可以被伪造来刷 UV。对个人博客可接受；真要防，就把
`ATRIUM_ANALYTICS_TRUST_CLIENT_ID=false` 关掉，全部走服务端派生（代价是同一 IP + UA
下的多人会被合并）。

---

## 4. 地区与设备

### 4.1 地区（按优先级取第一个命中）

| 优先级 | 来源 | 前置条件 |
| --- | --- | --- |
| 1 | `x-atrium-geo-country` / `-region` / `-city` | 请求头 `x-atrium-ingest-token` 与 `ATRIUM_ANALYTICS_INGEST_TOKEN` 相符 |
| 2 | `cf-ipcountry` / `cf-region` / `cf-ipcity` | Atrium 挂在 Cloudflare 后面，或部署为 Worker |
| 3 | `x-vercel-ip-country` / `-country-region` / `-city` | 请求经 Vercel 转发 |
| 4 | 客户端上报时区 → 国家映射表 | 总是可用 |
| 5 | `XX`（未知） | — |

第 4 级是关键的兜底：**Railway 上的 Atrium 拿不到任何 GeoIP 头**，而浏览器的
`Intl.DateTimeFormat().resolvedOptions().timeZone` 总能给出 `Asia/Shanghai` 这样的
IANA 时区，映射到国家的准确度对博客场景足够，且完全不依赖 IP。
响应里会带 `geo_source` 说明这条数据是哪一级来的。

第 1 级存在的意义见 §7 的 Vercel 代理方案——那是既拿到精确地区又不暴露后端的路子。

**注意：** 第 2、3 级的头在 Atrium 没有真的部署在 CF / Vercel 后面时是可以被客户端伪造的。
这是所有基于 header 的 GeoIP 方案的共同前提，文档在此明示；要严格就用第 1 级的 token 门禁。

### 4.2 设备

手写 UA 分类器（`src/services/analytics/client.rs`），不引第三方 crate——WASM 目标下
依赖越少越省心，而且我们只需要固定的小词表：

- `device_type`：`desktop` / `mobile` / `tablet` / `bot`
- `os`：Windows / macOS / iOS / iPadOS / Android / Linux / ChromeOS / HarmonyOS / Other
- `browser`：Chrome / Safari / Firefox / Edge / Opera / Samsung Internet / UC / QQ / WeChat / Other

可用时优先采信 Client Hints（`sec-ch-ua-mobile`、`sec-ch-ua-platform`），因为它们比
UA 字符串可靠。

### 4.3 爬虫

UA 命中爬虫词表（`bot` / `crawler` / `spider` / `googlebot` / `curl` / `python-requests` /
`headlesschrome` / …）时：只累加 `analytics_site_daily.bot_pageviews`，**不建会话、不计 UV、
不进维度表**。爬虫流量可见但不污染指标。

---

## 5. API

### 5.1 采集

```
POST /api/v1/analytics/collect
```

无需认证。接受 `application/json` 与 `text/plain`（`navigator.sendBeacon` 的默认
Content-Type），字段短名以压缩 body：

```json
{ "e": "pageview", "u": "https://blog.example.com/posts/hello", "r": "https://www.google.com/",
  "vid": "xxxx", "sid": "yyyy", "tz": "Asia/Shanghai", "lang": "zh-CN",
  "sw": 1920, "sh": 1080, "t": "文章标题", "d": 42 }
```

- `e`：`pageview` | `heartbeat` | `leave`
- `u`：页面 URL，缺省时回落到 `Referer`
- `d`：`leave` 时上报的本页停留秒数

响应直接带上要展示的数字，页面加载时**一次请求既上报又取数**：

```json
{ "ok": true, "visitor_id": "...", "session_id": "...", "counted": true,
  "page": { "key": "url-...", "pageviews": 120, "visitors": 88 },
  "site": { "pageviews": 5031, "visitors": 1204, "online": 3 },
  "geo_source": "timezone" }
```

同一会话在 2 秒内重复上报同一页面会被折叠成心跳（`counted: false`），防止
SPA 路由抖动或双次触发把 PV 打高。

### 5.2 公开读

```
GET /api/v1/analytics/current      # Referer 驱动，返回当前页 PV/UV + 站点 PV/UV + 在线人数
```

与 `/api/v1/comments/current` 同一套 Referer 归属逻辑，博客前端不需要知道 `website_key`。
公开暴露的只有页面计数、站点计数和在线人数——这些本来就要显示在页面上。

### 5.3 管理端读（`website_admins` 或 super admin）

```
GET /api/v1/websites/{websiteKey}/analytics/overview?range=7d
GET /api/v1/websites/{websiteKey}/analytics/timeseries?range=30d&interval=day|month
GET /api/v1/websites/{websiteKey}/analytics/breakdown?dimension=country&range=30d&limit=20
GET /api/v1/websites/{websiteKey}/analytics/realtime?window=300
```

区间参数：`range=today|7d|30d|90d|365d|all`，或显式 `from=YYYY-MM-DD&to=YYYY-MM-DD`。
`dimension` 取 `country` / `region` / `city` / `device` / `os` / `browser` / `referrer` /
`language` / `page`（`page` 走 `analytics_page_daily`）。

`overview` 一次返回总量、区间时序、Top 页面、地区、设备、系统、浏览器、来源和实时在线，
够直接渲染一个后台面板。

### 5.4 追踪脚本

```
GET /a.js
```

返回埋点脚本本体（`Cache-Control: public, max-age=3600`）。

---

## 6. 清理与保留

没有 cron，所以用**机会式清理**：每次 `collect` 结束后尝试推进一次维护，
通过 `analytics_meta.gc_last_run_at` 的条件更新抢锁，默认最多每小时一次：

```sql
INSERT INTO analytics_meta (key, value) VALUES ('gc_last_run_at', ?1)
ON CONFLICT(key) DO UPDATE SET value = excluded.value
WHERE analytics_meta.value < ?2
RETURNING value
```

抢到锁的那个请求删两类过期数据：

- `analytics_sessions`：`last_seen_at` 早于保留期（默认 90 天）
- `analytics_unique_marks`：`period` 形如 `d:%` 且早于保留期（默认 400 天）；`all` 标记永不删除

汇总表不做清理——它们是最终产物，体积随天数线性增长（每站点每天 1 行 + 每页 1 行 + 每维度值 1 行）。

清理失败不影响采集：错误被吞掉，只是下个周期重试。

---

## 7. 博客侧接入（Vercel）

三种方式，按精度和折腾程度递增。

### 方案 A：直接引脚本（最省事）

```html
<script defer src="https://atrium.example.com/a.js"></script>
```

站点已经通过 `.well-known/atrium.json` 或 origin 配置接入了 Atrium 评论，
统计不需要额外配置。**地区靠时区兜底。**

在文章页放占位元素，脚本会自动填数：

```html
阅读 <span data-atrium-metric="page-pv">–</span> 次 ·
<span data-atrium-metric="page-uv">–</span> 人看过 ·
当前在线 <span data-atrium-metric="online">–</span> 人
```

### 方案 B：Vercel Route Handler 代理（推荐）

在博客仓库加一个转发路由，把 Vercel 的 GeoIP 头翻译成 Atrium 信任的头：

```ts
// app/api/atrium/collect/route.ts
import type { NextRequest } from "next/server";

export const runtime = "edge";

export async function POST(req: NextRequest) {
  const body = await req.text();
  const upstream = await fetch(`${process.env.ATRIUM_BASE_URL}/api/v1/analytics/collect`, {
    method: "POST",
    headers: {
      "content-type": "application/json",
      // 让 Atrium 能按 Referer 归属站点
      referer: req.headers.get("referer") ?? req.nextUrl.origin,
      "user-agent": req.headers.get("user-agent") ?? "",
      "accept-language": req.headers.get("accept-language") ?? "",
      "sec-ch-ua-mobile": req.headers.get("sec-ch-ua-mobile") ?? "",
      "sec-ch-ua-platform": req.headers.get("sec-ch-ua-platform") ?? "",
      // Vercel 注入的地区信息 -> Atrium 的受信头
      "x-atrium-ingest-token": process.env.ATRIUM_INGEST_TOKEN!,
      "x-atrium-geo-country": req.headers.get("x-vercel-ip-country") ?? "",
      "x-atrium-geo-region": req.headers.get("x-vercel-ip-country-region") ?? "",
      "x-atrium-geo-city": decodeURIComponent(req.headers.get("x-vercel-ip-city") ?? ""),
    },
    body,
  });
  return new Response(await upstream.text(), {
    status: upstream.status,
    headers: { "content-type": "application/json" },
  });
}
```

然后把脚本的采集地址指到这个代理：

```html
<script defer src="https://atrium.example.com/a.js" data-endpoint="/api/atrium/collect"></script>
```

Atrium 侧配置 `ATRIUM_ANALYTICS_INGEST_TOKEN`，与 `ATRIUM_INGEST_TOKEN` 一致。

收益：地区精确到城市、同源请求（免 CORS、不易被拦截器干掉）、后端地址不外露。

### 方案 C：Atrium 挂 Cloudflare 代理

把 Atrium 的域名开橙云，`cf-ipcountry` / `cf-region` / `cf-ipcity` 自动到位，
博客侧仍用方案 A 的一行 script。适合不想改博客仓库的情况。

---

## 8. 配置项

| 环境变量 | 默认 | 说明 |
| --- | --- | --- |
| `ATRIUM_ANALYTICS_ENABLED` | `true` | 关掉后采集端点返回 404 |
| `ATRIUM_ANALYTICS_SALT` | 回落到 JWT secret | 服务端派生 `visitor_key` 的 HMAC 盐 |
| `ATRIUM_ANALYTICS_INGEST_TOKEN` | 无 | 配置后才信任 `x-atrium-geo-*` |
| `ATRIUM_ANALYTICS_TRUST_CLIENT_ID` | `true` | 关掉则强制服务端派生访客标识 |
| `ATRIUM_ANALYTICS_PRESENCE_WINDOW` | `300` | 在线判定窗口（秒） |
| `ATRIUM_ANALYTICS_SESSION_RETENTION_DAYS` | `90` | 会话行保留天数 |
| `ATRIUM_ANALYTICS_MARK_RETENTION_DAYS` | `400` | 日去重标记保留天数 |
| `ATRIUM_ANALYTICS_GC_INTERVAL` | `3600` | 清理最小间隔（秒） |

---

## 9. 已知取舍

- **UV 的语义是"去重后的浏览器"**，不是自然人。跨设备、清缓存、隐私模式都会算成新访客。
- **维度维度只有 PV 和会话数**，没有 UV。理由见 §2.2。
- **区间 UV 依赖去重标记的保留期。** 超过 `MARK_RETENTION_DAYS` 的历史区间只能拿到 PV
  和"累计 UV"，拿不到那段时间的独立 UV。
- **跳出率和平均停留时长依赖会话表保留期**（默认 90 天），更早的区间不返回这两项。
- **在线人数是"最近 5 分钟有心跳的访客数"**，不是长连接精确值。心跳 60 秒一次，
  所以离开后最多 5 分钟才会掉出在线集合（`pagehide` 能正常发出时会立即置为非活跃）。
- **Worker 运行时未接线。** 共享层的 SQL 和逻辑对 D1 兼容，但 `platform/worker` 目前的
  `AppContext` 构造已落后于 server（缺 discovery / account 等字段），本次不修。
  统计功能在 `--features server` 路径上完整可用。
