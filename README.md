---
name: "EverSync README"
description: "项目介绍：目标、使用方式与快速上手"
---

# EverSync

## 项目简介

EverSync 是 macOS 优先的常驻后台多任务目录同步与加密备份应用：把本机目录持续备份到本地目录（含 OneDrive / iCloud 等云客户端同步目录）或 S3 兼容对象存储；加密按任务可选，未持有口令或密钥文件时存储方无法还原内容、文件名与目录结构；换机后可仅凭应用、凭据与备份数据完成恢复。

## 目标

- G1 可靠：不丢文件；同步过程崩溃可恢复；恢复结果可校验。
- G2 私密：加密任务下，存储方拿不到内容、文件名与目录结构。
- G3 可恢复：任意机器、任意保留版本、离线副本都能恢复。
- G4 可观测：进度、历史、失败原因透明可见，不静默失败。
- G5 多任务：多个源到目的地并行，配置、索引、队列相互隔离。

非目标（v1/v2 均不承诺）：双向同步、Windows 版本、云客户端上传状态保证、恢复码 / 托管密钥找回、多机并发协调。完整定义见 `_pm/charter.md`。

## 核心功能

- 单向备份：多任务把本机目录持续同步到目的地，未变化文件跳过，增量与幂等。
- 目的地：本地目录（含云客户端同步目录）；S3 兼容对象存储（S3 / OSS / COS / OBS）。
- 任务级可选加密：内容 + 文件名 + 目录结构全加密；口令与密钥文件双凭据任一可解锁；口令变更不重加密。
- 快照与时间点恢复：保留策略可配；恢复向导支持离线副本与换机导入，恢复后逐文件哈希校验；已删除文件可按时间点找回。
- 可观测：任务状态四态（含待解锁）、文件级进度与速率、失败清单、同步历史、诊断日志导出。
- 交付形态：Tauri 2 桌面应用（菜单栏常驻 + 主窗口），无 CLI。

## 当前状态

v1 开发完成（2026-10-25 收口）：全工作区 169 项测试；checklist 48 项 47 通过（其中 2 项原「不适用」已备注；1 项未通过：S3 真实端点）。剩余仅外部条件：S3 / OSS / COS / OBS 真实端点实测（需凭证）、Apple 签名与公证（需开发者凭证）。`dist/EverSync_0.1.0_universal.dmg` 为双架构未签名包。

## 快速上手

```sh
# 环境要求：Rust 1.99.1（rustup）、Node.js 22.11.0 基线
cd src
export PATH="$HOME/.cargo/bin:$PATH"
cargo test     # 全工作区 169 项测试
cargo build

# 桌面应用开发与打包
cd src/app/ui
npm ci
npm run tauri dev                      # 开发模式
npm run tauri build -- --bundles app   # 本机架构打包；universal 流程见 docs/packaging.md
```

代码组织（Rust workspace，见 `_pm/design.md` 第 3 节）：

```
src/
  core/        # eversync-core：平台无关引擎（chunker / crypto / block / store / index / engine / import）
  app/         # eversync-app：Tauri 2 桌面应用（ui/ 为 Vite + React + TS 前端）
  platform/    # 平台能力封装（Keychain / FS 事件）
```

## 使用方式

- 需求与范围：`_pm/requirements.md`（FR-01~FR-50、决策记录 D-01~D-12）。
- 架构与设计：`_pm/design.md`（加密方案、块格式与存储布局、存储后端抽象）。
- 进度与任务：`_pm/track.md`（进度总览、WBS F-01~F-21、检查清单）。
- 验收与打包：`docs/acceptance-mvp.md`、`docs/acceptance-v1.md`、`docs/packaging.md`。
- 迁移记录：`docs/迁移对照.md`（本轮）、`docs/迁移对照-261024.md` 与 `docs/迁移报告-261024.md`（上一轮）。
- 历史底本：`archive/EverSync-20261212.zip`（冻结只读）。
