<div align="center">

<img src="docs/assets/logo.svg" width="76" height="76" alt="AlexPDF Logo" />

# AlexPDF

**高精度 Windows Office 转 PDF 引擎 · 局域网闲置算力池与跨机 HTTP API 网关**

基于 Rust + Tauri 2 调用本机原生 WPS Office / Microsoft Office COM 排版内核，零外部运行时依赖。<br/>
既可作为开箱即用的桌面批量转换工具，也能将内网闲置 Windows 电脑汇聚成供任意后端服务调用的 PDF 渲染集群。

[![Windows 构建状态](https://img.shields.io/github/actions/workflow/status/EvanClub-Agent/alex-pdf/windows.yml?branch=main&style=flat-square&labelColor=101116&color=0F7B3E&label=Windows%20CI)](https://github.com/EvanClub-Agent/alex-pdf/actions/workflows/windows.yml)
[![系统支持](https://img.shields.io/badge/Platform-Windows%2010%20%2F%2011%20x64-475BFF?style=flat-square&labelColor=101116)](#系统要求与快速上手)
[![技术栈](https://img.shields.io/badge/Core-Rust%20%C2%B7%20Tauri%202%20%C2%B7%20COM-2537D6?style=flat-square&labelColor=101116)](#核心特性)
[![网关与集群](https://img.shields.io/badge/Mesh-API%20Gateway%20%26%20Zero--Port%20Worker-475BFF?style=flat-square&labelColor=101116)](#三平面架构与算力协同)
[![MIT 许可证](https://img.shields.io/badge/License-MIT-101116?style=flat-square&labelColor=101116&color=45474F)](LICENSE)

**简体中文** · [English](README.en.md)

**[⬇ 下载 Windows x64 安装包](https://github.com/EvanClub-Agent/alex-pdf/releases/latest/download/AlexPDF-Windows-x64-setup.exe)** · [发布说明](https://github.com/EvanClub-Agent/alex-pdf/releases/latest) · [服务端跨机接入](#外部服务与脚本接入示例) · [API 速查表](#http-api-参考) · [开发与发版](#开发与发版流程) · [参与贡献](CONTRIBUTING.md)

<br/>

[![AlexPDF 桌面工作台：支持本地文档批量导出、单条直链拉取与批量链接异步队列](docs/assets/alexpdf-workbench.png)](docs/assets/alexpdf-workbench.png)

</div>

---

## 核心特性

| 能力维度 | 工程特性说明 |
| :--- | :--- |
| **原生 1:1 排版精度** | 直接驱动本机已安装的 **金山 WPS** 或 **Microsoft Word / Excel** COM 接口导出 PDF，复杂表格、印章批注、跨页表头与公式图表零走样；安装包仅约 6 MB，无需 Node.js、Python 或 LibreOffice。 |
| **通用跨机 API 网关** | 内置独立 API 网关面（默认 `0.0.0.0:24570`），强制 `>= 16` 位 Bearer 强令牌鉴权；任何后端服务、微服务或自动化脚本均可通过标准 HTTP 同步直取 PDF 流（`?response=file`）或异步轮询拉取产物（支持 `?cleanup=true` 阅后即焚）。 |
| **免防火墙算力池化** | 办公网闲置电脑开启 **反向长连接网关模式** 后，以 **0 本地入站端口** 主动向中心网关领单执行，天然穿透 Windows 防火墙入站拦截与跨网段隔离，低成本构建横向扩展的渲染算力池。 |
| **智能分流与进程隔离** | 基于实时队列负载与 EWMA 耗时自动分流，支持批量任务跨机并行分片（Scatter-Gather）与断电脉搏探活重路由；COM 导出运行于独立子进程并仅按 `Hwnd` 窗口句柄精准回收，**绝不误杀用户正在打开编辑的文档**。 |
| **多源输入与目录监听** | 支持桌面拖拽批量转换、HTTP 直链单条/批量异步队列，以及可配置的多组热文件夹自动监听落盘转换。 |
| **可观测性与标准契约** | SQLite 持久化任务历史、CSV 明细报告下载、系统托盘静默常驻，内置 Web 联调控制台（`127.0.0.1:24568/`）与 Swagger OpenAPI 3.0 文档（`/api/docs`）。 |

---

## 三平面架构与算力协同

AlexPDF 在网络与权限层面将 **本机桌面控制面**、**局域网 API 网关面** 与 **协同算力面** 物理隔离，兼顾外部服务集成便利性与最小权限安全边界：

```mermaid
flowchart LR
  subgraph Caller["任意外部调用方 (Linux / Docker / 微服务 / 脚本)"]
    APP["Web 后端 / 业务系统 / CI 脚本"]
  end

  subgraph GatewayHost["中心网关节点 (任意一台装有 AlexPDF 的电脑)"]
    GW["局域网 API 网关面<br/>0.0.0.0:24570 · Bearer 强令牌"]
    CTRL["本机桌面控制面<br/>127.0.0.1:24568 · 仅回环访问"]
    ROUTER["智能调度器<br/>EWMA 评分 · 分片 · 故障自愈"]
    SPOOL["沙箱暂存目录<br/>gateway-spool · TTL 自动清理"]
    GW --> ROUTER
    CTRL --> ROUTER
    GW --- SPOOL
  end

  subgraph Pool["闲置 Windows 算力池"]
    W1["办公电脑 A (跨子网/严苛防火墙)<br/>反向长连接 · 0 本地入站端口"]
    W2["办公电脑 B (跨子网/严苛防火墙)<br/>反向长连接 · 0 本地入站端口"]
    P1["同子网节点 C (可选)<br/>P2P 直连 :24569"]
  end

  APP -- "POST /api/convert?response=file" --> GW
  W1 -- "主动出站长连接 + 双向 HMAC" --> GW
  W2 -- "主动出站长连接 + 双向 HMAC" --> GW
  ROUTER -- "同网段转发" --> P1
```

### 三种部署形态对比

| 部署形态 | 监听 / 连接方向 | 防火墙入站要求 | 鉴权要求 | 适用场景 |
| :--- | :--- | :--- | :--- | :--- |
| **单机桌面与脚本** | `127.0.0.1:24568` | 无需放行任何端口 | 可选本地 Token | 个人日常办公批量转换、本机自动化脚本调用 |
| **中心网关 + 反向节点（推荐）** | 网关监听 `:24570`<br/>算力机主动出站连网关 | 仅网关机放行 `:24570`<br/>**算力机 0 入站端口** | 网关：`>=16` 位 API 令牌<br/>节点：双向 HMAC 集群口令 | 供 Linux / 容器后端统一调用，将多台闲置 Windows 汇聚为共享转换服务池 |
| **同子网无中心 P2P** | UDP 广播发现 + TCP `:24569` | 共享节点需放行 `:24569` | 可选双向 HMAC 集群口令 | 小型同网段多台桌面端对等互助分流 |

<div align="center">
<img src="docs/assets/alexpdf-cluster.png" width="880" alt="AlexPDF 算力集群与网关管理界面：顶部四栏实时指标带与在线节点负载矩阵" />
</div>

---

## 系统要求与快速上手

### 系统要求
- **操作系统**：Windows 10 / Windows 11 (64 位)
- **排版引擎**：已安装提供 COM 接口的 **金山 WPS Office** 或 **Microsoft Office (Word / Excel)**（若某台网关机仅负责任务分发并开启自动分流，可完全委托在线算力节点完成导出）

### 三步快速上手
1. **安装启动**：下载并运行 [AlexPDF Windows x64 安装包](https://github.com/EvanClub-Agent/alex-pdf/releases/latest/download/AlexPDF-Windows-x64-setup.exe)，在「系统诊断」确认本机 Word / Excel 引擎状态。
2. **本地与直链转换**：在主工作台拖入 `.doc` / `.docx` / `.xls` / `.xlsx` 文档（批量提交时请保持同批次同为 Word 或同为 Excel），或切换至「单条链接 / 批量链接队列」粘贴远程下载地址，点击 **开始转换**。
3. **部署跨机网关与算力池（可选）**：
   - **在网关机**：进入「局域网算力与网关 → API 网关服务」，一键生成强令牌、设置集群共享口令并打开网关开关，同时在「协同节点与调度」打开 **过载溢出与自动故障转移**。
   - **在算力机**：进入「局域网算力与网关 → 贡献本机算力」，填入中心网关 `IP:24570` 与相同的集群口令，打开 **反向长连接** 开关即可零端口上线接单。

---

## 外部服务与脚本接入示例

任何语言或平台（Python、Java、Go、Node.js、Rust、Shell 等）均可通过标准 HTTP 接口接入本机或网关：

### 方式一：单文件同步直出 PDF 二进制流（最简推荐，无需共享目录）

调用 `/api/convert?response=file`（或 `/api/convert/from-url?response=file`），转换完成后响应体直接返回 `application/pdf` 字节流：

```bash
curl -X POST "http://192.168.10.10:24570/api/convert?response=file" \
  -H "Authorization: Bearer <YOUR_GATEWAY_API_TOKEN>" \
  -F "file=@document.docx" \
  -o document.pdf
```

```python
import requests

resp = requests.post(
    "http://192.168.10.10:24570/api/convert",
    params={"response": "file"},
    headers={"Authorization": "Bearer <YOUR_GATEWAY_API_TOKEN>"},
    files={"file": ("report.xlsx", open("report.xlsx", "rb"))},
    timeout=120,
)
resp.raise_for_status()
with open("report.pdf", "wb") as f:
    f.write(resp.content)
```

### 方式二：大批量异步队列 + 按索引拉取与阅后即焚

多文件批次可携带 `?async=true` 立即拿到 `task_id`，轮询完成后通过 `/api/tasks/{id}/result?index=N&cleanup=true` 逐份取回 PDF 并即时清理网关暂存文件：

```bash
# 1. 异步提交批量任务
curl -X POST "http://192.168.10.10:24570/api/convert-batch?async=true" \
  -H "Authorization: Bearer <YOUR_GATEWAY_API_TOKEN>" \
  -F "files=@doc_01.docx" \
  -F "files=@doc_02.docx"

# 2. 轮询任务进度
curl -H "Authorization: Bearer <YOUR_GATEWAY_API_TOKEN>" \
  "http://192.168.10.10:24570/api/status/<TASK_ID>"

# 3. 下载第 0 个转换产物并在下载后自动清理暂存文件
curl -H "Authorization: Bearer <YOUR_GATEWAY_API_TOKEN>" \
  "http://192.168.10.10:24570/api/tasks/<TASK_ID>/result?index=0&cleanup=true" \
  -o doc_01.pdf
```

---

## HTTP API 参考

本机控制面默认监听 `http://127.0.0.1:24568`：
- **内置 Web 联调控制台与多语言示例（Python / Java / JS / TS / Go / Rust）**：浏览器访问 `http://127.0.0.1:24568/`
- **Swagger UI 交互文档**：`http://127.0.0.1:24568/api/docs`（OpenAPI JSON：`/api/openapi.json`）

### 核心路由总览

| 暴露平面 | 方法与路径 | 说明 |
| :--- | :--- | :--- |
| 本机 + 网关 | `GET /health` | 服务存活状态、版本号（网关面上脱敏隐藏本机组件细节） |
| 本机 + 网关 | `POST /api/convert` | 上传单个 Word / Excel 转换，支持 `?async=true`、`?response=file`、`?engine=auto\|wps\|office` |
| 本机 + 网关 | `POST /api/convert-batch` | 上传多个同类型文档批量转换（支持跨节点并行分片） |
| 本机 + 网关 | `POST /api/convert/from-url` | 从远程 HTTP/HTTPS 直链拉取单个文档并转为 PDF |
| 本机 + 网关 | `POST /api/convert-batch/from-urls` | 从多条远程直链批量拉取并转换 |
| 本机 + 网关 | `GET /api/status/{task_id}` | 查询任务实时进度、单文件耗时与实际执行节点（`executed_by`） |
| 本机 + 网关 | `GET /api/tasks/{id}/result` | 按 `?index=0` 下载已生成的 PDF 二进制流，支持 `?cleanup=true` 阅后即焚 |
| 本机 + 网关 | `GET /api/tasks` · `POST /api/tasks/{id}/cancel` | 历史任务列表、取消排队/执行中任务、导出 `/api/tasks/{id}/report.csv`（按调用平面严格隔离） |
| 仅本机控制面 | `GET /api/check-wps` · `GET /api/diagnostics` | 探测本机 WPS / Office COM 可用性、版本号、磁盘余量与近期异常 |
| 仅本机控制面 | `GET/PUT /api/settings` | 转换超时、同名冲突策略（`auto_number` / `overwrite` / `skip`）与热文件夹监听规则 |
| 仅本机控制面 | `GET/PUT /api/cluster/*` · `/api/gateway/*` | 集群拓扑、能力自检、防火墙入站可达性诊断（`/api/cluster/reachability`）与网关配置管理 |

<details>
<summary><strong>展开查看详细 JSON 响应结构与状态码说明</strong></summary>

#### 1) 健康检查 `GET /health`

```json
{
  "status": "ok",
  "version": "1.2.0",
  "wps_available": true,
  "wps_prog_id": "KWPS.Application"
}
```

#### 2) 单文件转换 `POST /api/convert`（JSON 模式默认响应）

```json
{
  "success": true,
  "task_id": "550e8400-e29b-41d4-a716-446655440000",
  "input_file": "document.docx",
  "output_file": "C:\\Users\\Public\\Documents\\PDFConverter\\document.pdf",
  "file_size": 1024576,
  "duration_ms": 920,
  "executed_by": "办公区-渲染节点01",
  "message": "转换成功",
  "error": null
}
```

> **同名跳过策略（`skip`）说明**：当同名策略设为「跳过」且目标 PDF 已存在时，单文件上传与单条 URL 同步请求（含 `response=file`）均返回 `HTTP 409 Conflict` 与 JSON（`success=false`、`error_code="skipped_existing"`、`output_file=null`）；异步请求可通过 `task_id` 查询，终态为 `failed`，文件项状态为 `skipped`。

#### 3) 批量转换 `POST /api/convert-batch`

```json
{
  "success": true,
  "task_id": "550e8400-e29b-41d4-a716-446655440000",
  "total": 2,
  "succeeded": 2,
  "failed": 0,
  "duration_ms": 1140,
  "results": [
    {
      "file": "doc1.docx",
      "status": "success",
      "output": "C:\\output\\doc1.pdf",
      "size": 512000,
      "duration_ms": 610,
      "executed_by": "本机",
      "error": null
    }
  ],
  "message": "转换完成"
}
```

#### 4) 异步进度轮询 `GET /api/status/{task_id}`

```json
{
  "task_id": "550e8400-e29b-41d4-a716-446655440000",
  "status": "processing",
  "progress": 60,
  "current_file": "doc3.docx",
  "total_files": 5,
  "completed_files": 3,
  "results": null,
  "error": null,
  "started_at": "2026-11-29T09:30:00+08:00"
}
```

</details>

---

## 开发与发版流程

### 本地开发与测试

需准备 Node.js `22.12+`、Rust `stable`（Windows MSVC 工具链）、Visual Studio C++ 生成工具及 WebView2（详见 [Tauri Windows 环境指南](https://v2.tauri.app/start/prerequisites/#windows)）。

```bash
# 安装前端依赖
npm ci

# 启动桌面开发模式
npm run tauri dev

# 提交前必跑检查：前端构建 + Rust 全量测试
npm run build
cargo test --locked --manifest-path src-tauri/Cargo.toml

# 生产打包（输出位于 src-tauri/target/release/bundle/nsis/*.exe）
npm run tauri build
```

联调脚本：`scripts/test_api.ps1`（PowerShell）与 `scripts/test_api.sh`（Bash）。

### 版本号同步与发布

桌面版本号同步维护在 `package.json`、`src-tauri/Cargo.toml` 与 `src-tauri/tauri.conf.json` 中，通过内置脚本一键对齐（含锁文件）：

```bash
# 指定版本或按语义化递增 (patch | minor | major)
npm run bump 1.2.0

# 一键递增补丁号并打包
npm run release
```

自托管自动更新清单与 SHA-256 校验配置详见 [更新服务说明](update-server/README.md)（通过环境变量 `PDF_CONVERTER_UPDATE_URL` 指定 HTTPS 清单地址；留空时纯离线运行，不发起任何外网更新请求）。

---

## 安全与限制

- 批量结果按提交顺序返回。上传文件和 URL 的第一个结果下标均为 0，同名、跳过和失败的文件各自保留位置。
- 网关配置无效或新端口被占用时，原监听继续服务。暂存清理会保留运行中的任务。仅使用反向 Worker 时，员工端停止 UDP 发现监听。入站诊断返回 `null` 表示尚未验证或该服务未开启。
- CLI 连接远程服务时使用 `--token` 或 `PDF_CONVERTER_API_TOKEN`。仅回环连接会自动读取桌面令牌。转换失败时 CLI 返回非零退出码，`--json` 可读取服务响应。
- 监控目录启用成功后删除源文件时，转换先认领源文件。转换失败时会尝试还原，若同名文件已到达，原稿保存在监控目录下的 `.alexpdf-watch-*` 子目录，历史记录中显示取回路径。

- **本机控制面隔离**：`127.0.0.1:24568` 仅绑定本机回环并校验 `Host` / `Origin` 防止 DNS 重绑定；默认仅在本机执行转换，开启「过载溢出与自动故障转移」后才允许将源文档发送至已信任的局域网协同节点（旧版升级后需手动确认开启一次）。
- **网关平面最小权限与任务隔离**：局域网网关（默认 `0.0.0.0:24570`）默认关闭，开启前强制校验不少于 16 位的 `Bearer Token`（常量时间比对），物理不挂载 `/api/settings`、`/api/cluster/*`、`/api/update/*` 等管理路由，忽略外部传入的 `output_folder` 并强制将产物写入自动过期清理的 `gateway-spool/<task_id>/` 沙箱。网关仅可列出、查询、取消和下载由网关提交的任务（SQLite 持久化来源作用域，升级前无来源记录的历史任务仅本机可见）。
- **算力节点双向认证与能力门禁**：开启 P2P 算力共享（`:24569`）或免防火墙反向连接网关（`0` 入站端口）前，节点必须通过真实 `%PDF-` 头部与尾部导出自检。反向连接模式强制要求网关与算力端配置相同的非空集群口令（双向 HMAC-SHA256 + Nonce 防重放校验）；外部业务客户端调用转换接口只需持有 API Bearer 令牌。
- **格式与体积约束**：支持 `.doc`、`.docx`、`.xls`、`.xlsx`；单文件默认上限 `50 MB`（总请求体上限 `120 MB`）；批量接口单次请求请保持同为 Word 或同为 Excel 类型；部分个人精简版 WPS 可能未注册完整 COM 接口。

---

## 项目结构与社区

```text
src/                React + TypeScript 桌面前端（建筑感工程设计体系）
src-tauri/          Rust 核心后端：COM 隔离进程池、三平面 HTTP 路由、局域网算力集群与网关
scripts/            版本同步与 API 自动化联调脚本
update-server/      可选自托管客户端更新分发服务
```

欢迎提交 Issue 或 PR！参与开发前请阅读 [贡献指南](CONTRIBUTING.md)、[开发与文档同步规范](AGENTS.md) 与 [行为准则](CODE_OF_CONDUCT.md)。版本演进见 [变更记录](CHANGELOG.md)，安全漏洞请按 [安全策略](SECURITY.md) 私下报告。

## 许可证

Copyright (c) 2026 量子跃动。AlexPDF 源码基于 [MIT 许可证](LICENSE) 开源分发。WPS Office 与 Microsoft Office 由用户自行安装并遵循各自软件许可条款。
