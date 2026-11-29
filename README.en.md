<div align="center">

<img src="docs/assets/logo.svg" width="76" height="76" alt="AlexPDF Logo" />

# AlexPDF

**High-Fidelity Office-to-PDF Engine for Windows · LAN Compute Mesh & Cross-Host HTTP API Gateway**

Powered by Rust + Tauri 2 driving native WPS Office / Microsoft Office COM layout engines with zero external runtime dependencies.<br/>
Use it as a sleek standalone desktop converter, or pool idle Windows PCs into a shared PDF rendering cluster accessible to any backend service or script.

[![Windows build status](https://img.shields.io/github/actions/workflow/status/EvanClub-Agent/alex-pdf/windows.yml?branch=main&style=flat-square&labelColor=101116&color=0F7B3E&label=Windows%20CI)](https://github.com/EvanClub-Agent/alex-pdf/actions/workflows/windows.yml)
[![Platform](https://img.shields.io/badge/Platform-Windows%2010%20%2F%2011%20x64-475BFF?style=flat-square&labelColor=101116)](#requirements--quick-start)
[![Stack](https://img.shields.io/badge/Core-Rust%20%C2%B7%20Tauri%202%20%C2%B7%20COM-2537D6?style=flat-square&labelColor=101116)](#highlights)
[![Gateway & Mesh](https://img.shields.io/badge/Mesh-API%20Gateway%20%26%20Zero--Port%20Worker-475BFF?style=flat-square&labelColor=101116)](#three-plane-architecture--lan-mesh)
[![MIT license](https://img.shields.io/badge/License-MIT-101116?style=flat-square&labelColor=101116&color=45474F)](LICENSE)

[简体中文](README.md) · **English**

**[⬇ Download Windows x64 Installer](https://github.com/EvanClub-Agent/alex-pdf/releases/latest/download/AlexPDF-Windows-x64-setup.exe)** · [Release Notes](https://github.com/EvanClub-Agent/alex-pdf/releases/latest) · [Service Integration](#service--script-integration) · [HTTP API](#http-api-reference) · [Development](#development--releases) · [Contributing](CONTRIBUTING.md)

<br/>

[![AlexPDF Desktop Workbench showing local batch conversion, direct URL fetch, and batch URL queue](docs/assets/alexpdf-workbench.png)](docs/assets/alexpdf-workbench.png)

</div>

---

## Highlights

| Capability | Engineering Details |
| :--- | :--- |
| **Native 1:1 Layout Fidelity** | Exports directly through installed **WPS Office** or **Microsoft Word / Excel** COM interfaces—preserving complex tables, seals, headers, and formulas in a ~6 MB installer with no Node.js, Python, or LibreOffice required. |
| **Universal HTTP API Gateway** | Opt-in network API plane (default `0.0.0.0:24570`) protected by a `>= 16`-char Bearer token. Any backend service, microservice, or script can stream binary PDFs synchronously (`?response=file`) or poll async queues with read-once cleanup (`?cleanup=true`). |
| **Firewall-Free Compute Pooling** | Office workstations can enable **Outbound Worker Pull Mode** (`0` inbound ports) to maintain a persistent outbound connection to a Gateway—traversing Windows Firewall inbound blocks and cross-VLAN subnets effortlessly. |
| **Smart Routing & Safe Isolation** | EWMA latency-aware load balancing, Scatter-Gather parallel batch sharding, and mid-flight heartbeat failover. COM automation runs inside isolated worker subprocesses reaped strictly by `Hwnd` ownership—**never killing the user's open Office/WPS windows**. |
| **Multi-Source Input & Watchers** | Drag-and-drop local batches, single/batch remote HTTP URL queues, and automated hot-folder watchers. |
| **Observability & OpenAPI** | Persistent SQLite task history, CSV report export, system-tray background operation, embedded Web Console (`127.0.0.1:24568/`), and interactive Swagger / OpenAPI 3.0 docs (`/api/docs`). |

---

## Three-Plane Architecture & LAN Mesh

AlexPDF enforces strict separation between the **Local Control Plane**, **LAN API Gateway Plane**, and **Compute Mesh Plane**:

```mermaid
flowchart LR
  subgraph Caller["Any External Caller (Linux / Docker / Microservices / Scripts)"]
    APP["Web Backend / Business App / CI Script"]
  end

  subgraph GatewayHost["Gateway Host (Any PC running AlexPDF)"]
    GW["LAN API Gateway<br/>0.0.0.0:24570 · Bearer Token"]
    CTRL["Local Control Plane<br/>127.0.0.1:24568 · Loopback Only"]
    ROUTER["Cluster Router<br/>EWMA Score · Sharding · Failover"]
    SPOOL["Sandboxed Spool<br/>gateway-spool · Auto TTL Sweep"]
    GW --> ROUTER
    CTRL --> ROUTER
    GW --- SPOOL
  end

  subgraph Pool["Idle Windows Workstation Pool"]
    W1["Workstation A (Strict Firewall / Cross-VLAN)<br/>Outbound Pull · 0 Inbound Ports"]
    W2["Workstation B (Strict Firewall / Cross-VLAN)<br/>Outbound Pull · 0 Inbound Ports"]
    P1["Same-Subnet Peer C (Optional)<br/>Direct P2P :24569"]
  end

  APP -- "POST /api/convert?response=file" --> GW
  W1 -- "Outbound Long-Poll + Mutual HMAC" --> GW
  W2 -- "Outbound Long-Poll + Mutual HMAC" --> GW
  ROUTER -- "Same-LAN Delegation" --> P1
```

### Deployment Topologies

| Topology | Direction & Ports | Firewall Requirement | Authentication | Best For |
| :--- | :--- | :--- | :--- | :--- |
| **Standalone Desktop** | `127.0.0.1:24568` | Zero inbound ports | Optional local token | Personal document batches & local automation scripts |
| **Gateway + Outbound Workers (Recommended)** | Gateway binds `:24570`<br/>Workers connect outbound | Only Gateway opens `:24570`<br/>**Workers: 0 inbound ports** | Gateway: `>=16`-char Bearer token<br/>Workers: Mutual HMAC secret | Pooling idle Windows PCs behind one unified HTTP endpoint for external services |
| **Same-Subnet P2P** | UDP discovery + TCP `:24569` | Peers open TCP `:24569` | Optional Mutual HMAC secret | Small single-subnet peer-to-peer overflow sharing |

<div align="center">
<img src="docs/assets/alexpdf-cluster.png" width="880" alt="AlexPDF Cluster & API Gateway Console showing 4-tile KPI strip and live peer matrix" />
</div>

---

## Requirements & Quick Start

### Requirements
- **OS**: Windows 10 / Windows 11 (64-bit)
- **Engine**: Installed COM-capable **WPS Office** or **Microsoft Word / Excel** (a dedicated Gateway dispatcher with automatic routing enabled can delegate 100% of jobs to online worker nodes even without local Office installed)

### Quick Start
1. **Install & Verify**: Download and run the [Windows x64 installer](https://github.com/EvanClub-Agent/alex-pdf/releases/latest/download/AlexPDF-Windows-x64-setup.exe), then check **Diagnostics** (`系统诊断`) to verify Word/Excel COM readiness.
2. **Convert Locally or via URLs**: Drop `.doc` / `.docx` / `.xls` / `.xlsx` files into the Workbench (submit Word and Excel as separate batches), or switch to URL / Batch Queue mode for remote links.
3. **Deploy an API Gateway & Compute Pool (Optional)**:
   - **On the Gateway PC**: Open **Cluster & Gateway → API Gateway Service**, generate a strong Bearer token, set a shared Cluster Secret, enable the Gateway, and turn on **Overload & Failover Routing**.
   - **On Worker PCs**: Open **Cluster & Gateway → Contribute Compute**, enter the Gateway `IP:24570` and the same Cluster Secret, and toggle **Outbound Gateway Connection**—online immediately with zero firewall changes.

---

## Service & Script Integration

Any language or runtime (Python, Java, Go, Node.js, Rust, Shell, etc.) can call AlexPDF over standard HTTP:

### Option 1: Synchronous Binary PDF Stream (`?response=file`)

Stream the converted `%PDF` directly back in a single HTTP call—no shared network drive required:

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

### Option 2: Async Batch Queue + Read-Once Cleanup

Submit multi-file batches with `?async=true`, poll `/api/status/{task_id}`, and fetch each generated PDF via `/api/tasks/{id}/result?index=N&cleanup=true`:

```bash
# 1. Submit async batch
curl -X POST "http://192.168.10.10:24570/api/convert-batch?async=true" \
  -H "Authorization: Bearer <YOUR_GATEWAY_API_TOKEN>" \
  -F "files=@doc_01.docx" \
  -F "files=@doc_02.docx"

# 2. Poll progress
curl -H "Authorization: Bearer <YOUR_GATEWAY_API_TOKEN>" \
  "http://192.168.10.10:24570/api/status/<TASK_ID>"

# 3. Download result #0 and immediately purge the staged file
curl -H "Authorization: Bearer <YOUR_GATEWAY_API_TOKEN>" \
  "http://192.168.10.10:24570/api/tasks/<TASK_ID>/result?index=0&cleanup=true" \
  -o doc_01.pdf
```

---

## HTTP API Reference

The local control plane listens on `http://127.0.0.1:24568`:
- **Embedded Web Console & Multi-Language Snippets (Python / Java / JS / TS / Go / Rust)**: `http://127.0.0.1:24568/`
- **Interactive Swagger UI**: `http://127.0.0.1:24568/api/docs` (OpenAPI Schema: `/api/openapi.json`)

### Endpoint Summary

| Plane | Method & Path | Description |
| :--- | :--- | :--- |
| Local + Gateway | `GET /health` | Liveness & version check (host engine ProgIDs are redacted on the Gateway plane) |
| Local + Gateway | `POST /api/convert` | Convert a single Word/Excel upload (`?async=true`, `?response=file`, `?engine=auto\|wps\|office`) |
| Local + Gateway | `POST /api/convert-batch` | Batch-convert homogeneous Word or Excel uploads (supports parallel sharding) |
| Local + Gateway | `POST /api/convert/from-url` | Fetch a remote document URL and convert to PDF |
| Local + Gateway | `POST /api/convert-batch/from-urls` | Batch-fetch and convert multiple remote document URLs |
| Local + Gateway | `GET /api/status/{task_id}` | Poll progress, per-file latency, and executing node (`executed_by`) |
| Local + Gateway | `GET /api/tasks/{id}/result` | Stream generated PDF by `?index=0`, with optional `?cleanup=true` read-once deletion |
| Local + Gateway | `GET /api/tasks` · `POST /api/tasks/{id}/cancel` | Scoped task history, cancellation, and `/api/tasks/{id}/report.csv` export |
| Local Only | `GET /api/check-wps` · `GET /api/diagnostics` | Local COM engine probes, version lookup, free disk space, and recent failures |
| Local Only | `GET/PUT /api/settings` | Timeout, collision policy (`auto_number` / `overwrite` / `skip`), and hot-folder watchers |
| Local Only | `GET/PUT /api/cluster/*` · `/api/gateway/*` | Cluster config, capability self-check, inbound firewall reachability (`/api/cluster/reachability`), and Gateway controls |

> **Skip Collision Policy (`409 Conflict`)**: When the collision strategy is set to **Skip** and the target PDF already exists, synchronous single-file upload and URL conversions (including `response=file`) return `HTTP 409 Conflict` with JSON (`success=false`, `error_code="skipped_existing"`, `output_file=null`). For async requests, the final task status is `failed` and the item status is `skipped`.

---

## Development & Releases

Install Node.js `22.12+`, stable Rust (`msvc` toolchain), Visual Studio C++ Build Tools, and WebView2 (see [Tauri Windows prerequisites](https://v2.tauri.app/start/prerequisites/#windows)).

```bash
npm ci

# Run in desktop dev mode
npm run tauri dev

# Pre-commit verification
npm run build
cargo test --locked --manifest-path src-tauri/Cargo.toml

# Build Windows NSIS installer (src-tauri/target/release/bundle/nsis/*.exe)
npm run tauri build

# Sync version across package.json, Cargo.toml, tauri.conf.json, and lockfiles
npm run bump 1.2.0
```

Test scripts are available at `scripts/test_api.ps1` (PowerShell) and `scripts/test_api.sh` (Bash). For self-hosted update manifests (`PDF_CONVERTER_UPDATE_URL`) with SHA-256 verification, see the [update server guide](update-server/README.md).

---

## Notes & Limits

- Batch results retain submission order, starting at index 0 for uploads and URLs. Duplicate names, skipped files and failed conversions retain their own positions.
- Invalid gateway settings or an occupied replacement port leave the current listener online. Spool cleanup preserves running tasks. A reverse-only worker closes its UDP discovery listener. A null callback result means the port is disabled or has yet to be verified.
- For a remote CLI endpoint, pass `--token` or set `PDF_CONVERTER_API_TOKEN`. Automatic desktop token lookup is limited to loopback connections. Conversion failures return a nonzero exit code and `--json` prints the service response.
- When a watch folder deletes successfully converted inputs, it claims each source before converting it. After failure it tries to restore the original. If another file has taken its name, the original stays under `.alexpdf-watch-*` in the watch folder and the task history gives its recovery path.

- **Loopback Control Plane**: `127.0.0.1:24568` validates `Host` and `Origin` headers against DNS rebinding. Jobs run locally by default; outbound peer delegation requires explicitly enabling automatic routing (re-confirm once after upgrading from earlier routing versions).
- **Gateway Isolation & Task Scoping**: The opt-in LAN API Gateway (`0.0.0.0:24570`) requires an API Bearer token of `>= 16` characters (constant-time comparison), physically omits administrative routes (`/api/settings`, `/api/cluster/*`, `/api/update/*`, `/api/preview`), ignores client-supplied `output_folder`, and sandboxes outputs inside an auto-expiring `gateway-spool/<task_id>/` directory. Gateway callers can list, inspect, cancel, and download **only** gateway-submitted tasks (persisted in SQLite across restarts; pre-upgrade unattributed tasks remain local-only).
- **Mutual Worker Auth & Self-Check Gate**: Both direct P2P sharing (`:24569`) and Outbound Worker Pull (`0` inbound ports) require passing a real `%PDF-` export self-check before accepting jobs. Outbound Worker Pull requires configuring the **same non-empty Cluster Secret** (mutual HMAC-SHA256 + replay-protected nonces) on both the Gateway and Worker; external service clients calling conversion endpoints only need the API Bearer token.
- **Format & Size Limits**: Supports `.doc`, `.docx`, `.xls`, `.xlsx`; default max file size is `50 MB` (`120 MB` max request payload); batch requests cannot mix Word and Excel files in the same call; some free consumer editions of WPS may omit COM automation support.

---

## Community & License

Contributions are welcome—please review the [Contributing Guide](CONTRIBUTING.md), [Repository Sync Rules](AGENTS.md), [Label Guide](docs/repository-labels.md), [Changelog](CHANGELOG.md), and [Code of Conduct](CODE_OF_CONDUCT.md). Report security vulnerabilities privately via [SECURITY.md](SECURITY.md).

Copyright (c) 2026 量子跃动. AlexPDF is distributed under the [MIT License](LICENSE). WPS Office and Microsoft Office are installed separately under their respective licenses.
