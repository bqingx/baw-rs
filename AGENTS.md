# baw-rs（开源仓库）

币安 Agentic Wallet（官方 `baw 1.13.1` 协议互通）与 OKX Web3 V6 DEX 聚合器的轻量常驻本地多钱包网关。

## 项目边界
- **代码与资源**：保持精简、清晰、可读的单二进制核心架构，不设死板行数上限，目标常驻内存 10–20 MB。
- **监听地址**：强制仅允许 loopback（默认 `BAW_BIND=127.0.0.1:3788`），禁止绑定 `0.0.0.0` 或公网地址。
- **凭据与会话**：
  - 钱包目录 `BAW_PROFILES_DIR`（默认 `$HOME/.baw-profiles`），启动时一次性解密进内存，热路径零读盘、零重复 PBKDF2；轮换后的会话以 `0600` 原子写回。
  - OKX 凭据只经环境变量 `OKX_API_KEY` / `OKX_SECRET_KEY` / `OKX_PASSPHRASE` / `OKX_PROJECT_ID` 注入（见 `.env.example`），缺失不阻塞启动。
  - 日志与错误严禁输出 `agentSessionId` Cookie 或任何 OKX 密钥明文。
  - 开发与测试只用临时目录中的伪造会话，不读写真实钱包目录。
- **验证**：`cargo test --locked`；构建 `cargo build --release --locked`。
