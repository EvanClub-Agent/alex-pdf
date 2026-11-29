# AGENTS.md — AlexPDF 仓库开发与文档同步规范

本文件为仓库根级持久生效规则，所有在此仓库工作的智能体与开发者在新增功能、调整接口或修改默认行为时必须严格遵守。

## 1. 强制文档同步规则（Documentation Sync Mandate）

**任何新增功能、新增/修改 HTTP 接口、请求/响应字段调整、端口/鉴权/安全边界变更，或配置项变更，必须在同一次提交/改动中同步更新以下文档，严禁只改代码不改文档：**

1. **内置 Web 控制台与接口文档**：`src-tauri/src/web/index.html`
   - 同步更新 `#panel-docs` 中的接口列表、Query/Body 参数表、JSON 响应示例与错误说明。
   - 若新增核心外部调用接口，需在 `API_EXAMPLES` 中补充多语言调用示例（Python / Java / JavaScript / TypeScript / Rust / Go），并在对应调试面板提供可用的交互控件（自动携带 `getAuthHeaders()`）。
2. **OpenAPI / Swagger 契约**：`src-tauri/src/openapi.rs` 及各 Handler 上的 `#[utoipa::path]`、`#[derive(ToSchema)]`
   - 确保 `/api/docs` 与 `/api/openapi.json` 包含所有公开控制面与网关接口及其最新 Schema。
3. **中英文项目主页文档**：`README.md` 与 `README.en.md`
   - 同步更新功能亮点、调用示例、配置说明及「安全与限制 / Notes & Limits」章节。
4. **发版变更记录**：发布新版本时同步执行 `npm run bump -- <version>` 并更新 `CHANGELOG.md`。

## 2. 三平面网络与安全架构约束

AlexPDF 采用严格分离的三平面架构，修改路由或鉴权时不得破坏以下边界：

1. **本机桌面控制面（`127.0.0.1:24568`，`src-tauri/src/http_server.rs`）**
   - 仅绑定回环地址，校验 `Host` 与 `Origin` 防 DNS 重绑定，注入 `CallerScope::LocalControl`。
2. **局域网业务 API 网关面（默认 `0.0.0.0:24570`，`src-tauri/src/gateway.rs`）**
   - 默认关闭，开启前必须已配置 `>= 16` 位的 `api_token`（常量时间比对）。
   - 物理隔离管理路由（不挂载 `/api/settings`、`/api/cluster/*`、`/api/update/*`、`/api/preview`），拒绝携带浏览器 `Origin` 头的请求。
   - 注入 `CallerScope::LanGateway`：任务查询/取消/下载与 SQLite 历史严格按 `CallerScope` 隔离，忽略客户端 `output_folder`，强制写入带 TTL 清理的 `gateway-spool/<task_id>/`。
3. **局域网算力协同面（`src-tauri/src/cluster/`）**
   - 同网段 P2P 直连（`:24569`）与跨网段/免防火墙反向长连接 Worker（`/api/gateway/worker/*`）。
   - 开启广播或反向连接前必须通过真实 `%PDF-` 导出自检。
   - 反向连接 Worker 必须要求网关与员工端均配置非空 `cluster_secret` 并完成双向 HMAC-SHA256 + Nonce 防重放校验。
   - 本地 Windows COM 导出统一运行在独立子进程（`--alexpdf-com-worker`）中，宿主回收仅允许终止经 `Hwnd` 确认归属的进程，严禁按同名进程快照误杀用户的 Office/WPS。

## 3. 提交与交付前必跑检查

- Rust 编译与全量测试（保持锁文件一致）：
  `cargo test --locked --manifest-path src-tauri/Cargo.toml`
- 前端类型检查与生产构建：
  `npm run build`
