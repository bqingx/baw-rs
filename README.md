# baw-rs

轻量、极速的本地常驻多钱包 HTTP 网关（单二进制 `baw-rs`，Rust + Tokio + Axum + Reqwest HTTP/2），原生互通官方币安 Agentic Wallet (`baw 1.13.1`) 会话格式，并内置 OKX Web3 V6 DEX 聚合器与多钱包并发齐射。

## 核心特性
- **零热路径开销**：启动时一次性派生 PBKDF2 密钥并解密 `BAW_PROFILES_DIR` 下全部钱包 `session.json` 进内存，异步预缓存各链地址；热路径零读盘、零重复解密、无额外 `status`/`settings`/`tx-lock` 往返。
- **每钱包独立 HTTP/2 连接池**：独立 `reqwest::Client`（`tcp_nodelay(true)`）+ 独立 OKX 客户端，多钱包真并发、无全局大锁；连接不设空闲超时，每 30 秒发 HTTP/2 PING 保温，长时间等待后的首个触发请求也免 TCP + TLS 握手。
- **上游耗时统计**：按接口（如 `binance/contract-call/execute`、`okx/swap`）滚动记录最近 256 次上游往返的 p50 / p95 / max 与错误数，供热路径调优。
- **自动会话轮换、失效落盘清理与 12h 业务保活**：响应含 `Set-Cookie: agentSessionId=...` 时经 CAS 校验后串行持久化至 `0600` `session.json`（杜绝并发乱序覆盖或登出后复活）；会话过期（`100001005` / `UNCONNECTED`）自动同步清空内存与磁盘 `sessionId`；内置保活心跳（默认 `43200` 秒，先触达 `settings/query` 再核验 `login/query`）顺延 48 小时不活跃登出；可选开发者模式续期（`BAW_DEVMODE_RENEW_SECS`）：临近 7 天无外部签名活动自动关闭时，对固定的惰性 EIP-712 消息（无 `verifyingContract`、不授权任何东西）只做一次 `sign-message/preview`，从不 `execute`、不产生签名、不耗 Gas 与额度，即可把到期时间重置为 7 天后；已关闭的开发者模式只能在币安 App 内重新开启，不会触碰。
- **OKX V6 极速 3 跳直打**：`skip_approve: true` 时严格仅 3 次上游 HTTP（OKX `/swap` → 币安 `contract-call/preview` → `contract-call/execute`），默认交由币安后端动态估算 Gas（避免 OKX `tx.gas` 点估计撞顶），并在 `execute` 前自动拦截非空 `signatureData`、ERC-20 异常非零 `tx.value`、零滑点下限与 `preview` 模拟失败，且对风控 `PENDING_CONFIRMATION` / `SUBMIT_FAIL` 自动报错防止 `/batch` 假成功；`skip_approve: false` 时先经币安 `approve-detail` 查现有额度，已足额则跳过授权，否则发授权并轮询 `tx-status`（100 ms 起步、逐步放宽至 1 s）等其上链确认后再发起兑换。
- **同钱包写入排队**：币安不允许同一钱包同时有两笔交易处于 `preview → execute` 之间（错误 `351716`），网关为每个钱包设一把写锁，转账、兑换、合约调用、撤销授权与交易替换按到达顺序排队执行，不同钱包之间仍完全并发；单独的 `contract-call/preview` 不占锁，可提前上膛。
- **最小安全底线**：强制仅允许 loopback 监听（默认 `127.0.0.1:3788`）与 loopback `Host` 头白名单，拦截携带浏览器 `Origin` / `Sec-Fetch-Site` 头的跨站 CSRF 与 DNS Rebinding 请求，限制请求体（`256 KiB`）与上游响应体（`2 MiB`）上限；日志与错误输出强制脱敏 `agentSessionId` 与 OKX 凭据。

## 环境变量

| 变量 | 默认值 | 说明 |
|---|---|---|
| `BAW_BIND` | `127.0.0.1:3788` | 仅允许 loopback 地址（`127.0.0.1` / `::1`） |
| `BAW_URL` | `http://127.0.0.1:3788` | CLI 子命令访问的网关地址 |
| `BAW_PROFILES_DIR` | `$HOME/.baw-profiles` | 多钱包配置根目录（子目录如 `w1`/`w2` 内含 `session.json`） |
| `BINANCE_INSTANCE_ID` | 自动探测 MAC/用户名 | 覆盖官方 `baw 1.13.1` 加密实例标识 |
| `BAW_KEEPALIVE_SECS` | `43200` | 业务保活心跳间隔秒数（`0` 关闭） |
| `BAW_DEVMODE_RENEW_SECS` | `0`（关闭） | 开发者模式距 7 天到期不足该秒数时，在保活心跳中自动续期（建议 `259200`，须大于心跳间隔） |
| `OKX_API_KEY` | 可选 | OKX Web3 V6 API Key（缺失不阻塞启动） |
| `OKX_SECRET_KEY` | 可选 | OKX Web3 V6 Secret Key |
| `OKX_PASSPHRASE` | 可选 | OKX Web3 V6 Passphrase |
| `OKX_PROJECT_ID` | 可选 | OKX Web3 V6 Project ID（`OK-ACCESS-PROJECT`） |

## 构建、测试与启动

```bash
cargo build --release --locked      # 产物 target/release/baw-rs
cargo test --locked
target/release/baw-rs serve         # 常驻网关；其余子命令经 BAW_URL 调用它
```

常驻运行时只需该二进制、钱包目录（`BAW_PROFILES_DIR`，需可写以持久化轮换的会话）和可选的 OKX 环境变量（见 `.env.example`）。建议由进程管理器以只读文件系统加钱包目录写权限的方式运行。

## HTTP JSON 接口速查

### 服务与多钱包管理
- `GET /health` — 存活状态、uptime、已加载/在线钱包数、OKX 配置状态
- `GET /wallets` — 列出所有钱包名称、在线状态、缓存地址、上次保活及过期时间，以及开发者模式状态 `devMode`（`enabled` / `expiresAt` / `remainingHours`，取自启动预热与每次 `settings/query`，不额外请求上游）
- `POST /wallets/reload` — 重扫 `BAW_PROFILES_DIR` 热加载/刷新会话（保留进行中的扫码登录态）
- `POST /warmup` — 并行预热在线钱包与 OKX HTTP/2 连接（可选 `{"wallets": ["w1"], "okx": true}`）
- `GET /stats` — 各上游接口最近 256 次耗时的 `count` / `errors` / `last_ms` / `p50_ms` / `p95_ms` / `max_ms`（自启动或上次重置起）
- `POST /stats/reset` — 清空耗时统计，便于单独测一轮
- `POST /keepalive` — 立即对全部在线钱包执行一次业务保活与状态核验（启用续期时每项附 `devMode`：`renewed` / `expiresAt` / `error`）
- `POST /batch` — 多钱包并发齐射（单批上限 `64` 条；同一钱包的写操作按顺序排队）：`{"requests": [{"wallet": "w1", "action": "balance", "params": {"binanceChainId": "56"}}]}`

### 登录管理
- `POST /wallets/:name/auth/signin` — 发起 PKCE 扫码登录，返回 `qrCodeId` / `qrCodeUrl` 与可直接展示的二维码 `qrCodeSvg`（独立 SVG 文本，供网页/聊天界面渲染后用币安 App 扫码）
- `POST /wallets/:name/auth/verify` — 提交确认/配对码（`{"pairingCode": "AB12CD"}`），成功后原子写入 `0600` `session.json`
- `POST /wallets/:name/auth/signout` — 登出并清空 `sessionId`（保留 `clientId`）

### 只读查询
- `GET /wallets/:name/status` — 登录与钱包状态（更新过期元数据）
- `GET /wallets/:name/address` — 钱包链地址映射（默认读缓存，`?refresh=true` 强刷）
- `GET /wallets/:name/balance` — 余额列表（可选 `?binanceChainId=56`）
- `GET /wallets/:name/agent-id` — Agent ID 认领状态
- `GET /wallets/:name/settings` — 并发查询设置与交易限额
- `GET /wallets/:name/gas-price?binanceChainId=56` — 链上 Gas 报价
- `GET /wallets/:name/tx-history?type=confirmed|pending|all|status&binanceChainId=56` — 交易历史/状态（`type=status` 支持 `tx` 或 `txHash`）
- `GET /wallets/:name/tx-lock?binanceChainId=56` — 交易锁状态
- `GET /wallets/:name/approvals` — 授权列表（传 `binanceChainId`+`tokenContract`+`spender` 查详情）
- `POST /wallets/:name/approvals/detail` — 授权详情

### 转账、币安原生兑换、OKX V6 与并行比价
- `POST /wallets/:name/transfer` — 转账（`binanceChainId`, `recipientAddress`, `amount`/`isMax`, `tokenAddress`, `feeLevel`）
- `POST /wallets/:name/binance/quote` — 币安原生报价（`slippage` 支持百分比字符串/数字如 `"1"` / `1` 或 `"auto"`；Solana `CT_501` 原生 `SOL` 自动映射 `So111...11`）
- `POST /wallets/:name/binance/swap` — 1 跳直下 `place-order`（可选 `quoteId` / `mevProtection` / `gasLevel` / `slippage`，返回 `order`/`order_ms`/`total_ms`，自动拦截内层业务失败码）
- `GET /wallets/:name/binance/orders` — 市场订单查询（可选 `orderId` / `binanceChainId` / `status`）
- `POST /wallets/:name/okx/quote` — OKX V6 报价（传 `fromTokenDecimals` 时 `amount` 按人类可读数量换算；未传 `fromTokenDecimals` 时 `amount` 按最小单位正整数处理）
- `POST /wallets/:name/okx/swap` — OKX V6 EVM 兑换（`skip_approve: true` 时严格 3 次上游 HTTP；`skip_approve: false` 时额度不足才授权并等待确认，已足额时 `approve` 为 `{"skipped": true, ...}`，返回 `okx_ms`/`preview_ms`/`execute_ms`/`total_ms`/`txHash`）
- `POST /wallets/:name/best-quote` — `tokio::join!` 并行查币安原生与 OKX V6 报价（原生币自动识别 EVM 18 位 / Solana 9 位精度，代币需传 `fromTokenDecimals` 或 `okxAmount`）

### 合约调用、消息签名、撤销授权与交易替换
- `POST /wallets/:name/contract-call/preview` — 合约调用预览（省略 `from` 自动取内存缓存地址）
- `POST /wallets/:name/contract-call/execute` — 按 `requestId` 执行已上膛的预览
- `POST /wallets/:name/contract-call/fire` — 内存紧贴连打 `preview → execute`（默认拦截模拟失败与 `PENDING_CONFIRMATION`，交互式确认可传 `allowPendingConfirmation: true`；返回的 `queue_ms` 为等待同钱包前一笔写入的时间）
- `POST /wallets/:name/sign-message/preview` — 消息签名预览（`EIP712`）
- `POST /wallets/:name/sign-message/execute` — 执行消息签名
- `POST /wallets/:name/sign-message/fire` — 一步直签（直签已完成时直接返回 `signature`；需 App 确认时可传 `waitResult: true`）
- `GET /wallets/:name/sign-message/result?orderId=...` — 查询签名结果
- `POST /wallets/:name/approvals/revoke` — 撤销授权（`type: "permit2"` 自动补齐 `permit2ContractAddress`）
- `POST /wallets/:name/tx/speedup` — Pending 交易加速
- `POST /wallets/:name/tx/cancel` — Pending 交易取消

### 写路径速度对比（BSC 实测参考）
两条写路径并存，按场景选用。下表为靠近币安边缘节点的主机上的小额实测，样本少，BSC 出块间隔本身会带来数百毫秒抖动，仅作量级参考：

| 路径 | 上游往返 | 接口返回 | 触发 → 区块时间戳 | 适用 |
|---|---|---|---|---|
| `binance/swap`（`place-order`） | 1 次 | 约 450–500 ms | 约 0.8–1.0 s | 币安 DEX 能路由的币对兑换（含卖出） |
| `contract-call/fire`（`preview → execute`） | 2 次 | 约 900 ms（约 375 + 535） | 约 1.3 s | 任意合约调用（自定义合约、铸造、刚开池尚未可路由的币） |

- `binance/swap` 返回时订单仅「已提交」，尚未广播：`txHash` 需经 `GET /wallets/:name/binance/orders?orderId=...` 的 `rows[0].orderTxId` 获取（单次约 50 ms）。
- `binance/swap` 可用 `gasLevel`（`LOW` / `MEDIUM` / `HIGH`）与 `mevProtection`；关闭防夹单样本约快 0.2 s，但在薄池中更易被夹。`contract-call` 不能指定 Gas 档位。
- `contract-call/fire` 的 `preview` 为币安强制的模拟与风控步骤；不依赖时点的交易可提前 `preview`（结果约 5 分钟有效），触发时只 `execute`。

## CLI 薄壳示例

```bash
baw-rs health
baw-rs wallets
baw-rs warmup
baw-rs keepalive
baw-rs balance w1 --chain 56
baw-rs best-quote w1 --chain 56 --from-token 0x... --to-token 0x... --amount 1 --decimals 18 --slippage 1
baw-rs okx-swap w1 --chain 56 --from-token 0x... --to-token 0x... --amount 1 --decimals 18 --slippage 1 --skip-approve
baw-rs batch --json '{"requests":[{"wallet":"w1","action":"status"},{"wallet":"w2","action":"status"}]}'
```
