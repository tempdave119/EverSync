# macOS 打包与发布指引（FR-48）

面向 EverSync 的 universal 二进制构建、签名与公证。**发布（对外分发）属红线操作，必须项目负责人确认后再执行**；本文档描述流程，不代替授权。

## 1. 前置

- macOS + Xcode Command Line Tools（`xcode-select --install`）。
- Rust 双 target：

  ```bash
  rustup target add x86_64-apple-darwin aarch64-apple-darwin
  ```

- 前端依赖已安装：`cd src/app/ui && npm ci`（或 `npm install`）。
- 打包图标：**`src/app/icons/icon.svg` 是唯一设计源（矢量）**；派生文件由脚本生成：

  ```bash
  cd src/app/icons && bash make-icons.sh
  # icon.svg → icon.png(1024) + icon.icns（16~1024 多尺寸）+ tray.png(44)
  ```

  依赖均为 macOS 自带（`qlmanage` 渲染 SVG、`sips`、`iconutil`、`swift` 去白底）；中间产物 `icon.iconset/` 与 `.render/` 不入库。

- 菜单栏图标是**模板图标**：`tray.svg`（单色剪影、无底座）→ 44px PNG → CoreGraphics 去白底（qlmanage 缩略图会垫不透明白底）→ Tauri `icon_as_template(true)`，系统按菜单栏明暗自动反色。

## 1.5 开发期运行方式（避免白屏）

- **开发调试**：`cd src/app && ui/node_modules/.bin/tauri dev`（自动启动 Vite 5173，热更新）
- **嵌入版（不依赖 5173）**：`cd src/app && ui/node_modules/.bin/tauri build --debug --bundles app`，产物 `src/target/debug/bundle/macos/EverSync.app`
- **不要**直接 `cargo build` 后单跑 debug 二进制：Tauri 开发模式会加载 `build.devUrl`（localhost:5173），dev server 未启动或为旧会话时会白屏/报旧代码错误。

## 2. Universal 构建（未签名）

```bash
cd src/app
ui/node_modules/.bin/tauri build --target universal-apple-darwin
```

- 内部对 `x86_64-apple-darwin` 与 `aarch64-apple-darwin` 各做一次 release 编译，再 lipo 合并。
- 首次构建耗时长（依赖全量编译两次）；后续增量较快。
- 产物：
  - `src/target/universal-apple-darwin/release/bundle/macos/EverSync.app`
  - `src/target/universal-apple-darwin/release/bundle/dmg/EverSync_<version>_<arch>.dmg`

**校验**：

```bash
lipo -archs src/target/universal-apple-darwin/release/bundle/macos/EverSync.app/Contents/MacOS/EverSync
# 期望：x86_64 arm64
```

**已知问题：dmg 阶段 Finder AppleEvent 失败**（-1712 超时 / -1743 未获授权）。`bundle_dmg.sh` 依赖 Finder 自动化调整窗口布局，在无 GUI 会话 / 未授权自动化时失败，但 `.app` 已完整生成。可绕过 Finder 手工打包：

```bash
cd src/target/universal-apple-darwin/release/bundle/macos
hdiutil create -volname EverSync -srcfolder EverSync.app -ov -format UDZO ../dmg/EverSync_<version>_universal.dmg
hdiutil verify ../dmg/EverSync_<version>_universal.dmg
```

`rw.*.dmg`（失败中间镜像）可手工删除。

未签名产物在当前机器可直接运行；分发到其他机器会被 Gatekeeper 拦截（需「仍要打开」或右键打开），因此对外分发必须先完成签名与公证。

## 3. 签名与公证（需要 Apple 开发者账号）

所需材料（**不进入仓库，不写入任何配置文件**）：

| 材料 | 用途 |
| --- | --- |
| Developer ID Application 证书（.p12 + 口令） | 应用签名 |
| Apple ID + 应用专用密码，或 App Store Connect API Key | `notarytool` 公证 |
| Team ID | 签名与公证归属 |

设置方式（环境变量或本地 shell，**不要提交**）：

```bash
export APPLE_SIGNING_IDENTITY="Developer ID Application: <NAME> (<TEAM_ID>)"
export APPLE_ID="<apple-id>"
export APPLE_PASSWORD="<app-specific-password>"
export APPLE_TEAM_ID="<TEAM_ID>"
```

构建（Tauri 在 `APPLE_SIGNING_IDENTITY` 存在时签名，并按上述凭证自动公证）：

```bash
cd src/app
ui/node_modules/.bin/tauri build --target universal-apple-darwin
```

若需手动分步：

```bash
APP=src/target/universal-apple-darwin/release/bundle/macos/EverSync.app
codesign --deep --force --options runtime --sign "$APPLE_SIGNING_IDENTITY" "$APP"
ditto -c -k --keepParent "$APP" /tmp/EverSync.zip
xcrun notarytool submit /tmp/EverSync.zip --apple-id "$APPLE_ID" --password "$APPLE_PASSWORD" --team-id "$APPLE_TEAM_ID" --wait
xcrun stapler staple "$APP"
```

## 4. 发布前校验清单

- [ ] `lipo -archs` 输出 `x86_64 arm64`。
- [ ] `codesign -dv --verbose=4 <app>` 显示 Developer ID 与 hardened runtime。
- [ ] `spctl -a -vv <app>` 输出 `accepted`（公证已装订）。
- [ ] `xcrun stapler validate <app>` 通过。
- [ ] 在干净机器（或新建用户账户）双击 .dmg 安装并启动，无 Gatekeeper 拦截。
- [ ] 冒烟：创建任务 → 同步 → 恢复 → 校验一致（见 `docs/acceptance-mvp.md`）。
- [ ] 版本号与 CHANGELOG 一致（`src/app/tauri.conf.json` 的 `version`）。

## 5. 说明

- 最低系统版本 macOS 13（`src/.cargo/config.toml` 与 `bundle.macOS.minimumSystemVersion` 一致）。
- CI 已接入 GitHub Actions（见第 6 节）：main 推送自动打包并更新预发布 `latest-main`，`v*` 标签自动发布正式 Release；签名公证仍待证书 Secrets。
- 未签名产物仅用于本地验证，不得对外分发。
- bundle identifier 为 `com.eversync.app`，Tauri 构建会警告其以 `.app` 结尾（与 macOS 包扩展名冲突）。修改 identifier 会改变应用数据目录（`~/Library/Application Support/<identifier>`）与 Keychain item 归属，现有任务会「消失」—— 需同时提供数据迁移，故当前不改。

## 6. CI 发布（GitHub Actions）

工作流：`.github/workflows/macos.yml`。

| 事件 | 行为 |
| --- | --- |
| push `main` | 测试 → universal 打包 → 更新预发布 `latest-main`（固定资产名 `EverSync_main_universal.dmg`） |
| push `v*` 标签 | 测试 → universal 打包 → 发布正式 Release（资产 `EverSync_<tag>_universal.dmg` + `SHA256SUMS.txt`） |
| Pull Request | 仅测试（前端构建 + core/app 测试 + 全量构建） |
| 手动 workflow_dispatch | 仅测试，不发布 |

- Runner：`macos-15`（arm64）交叉编译 `x86_64-apple-darwin`；发布作业在 `ubuntu-latest` 执行（下载产物 + 创建 Release）。
- dmg 用 `hdiutil` 生成与校验（CI 无 Finder 自动化权限，不走 Tauri 内建 dmg）；可执行名从 `Info.plist` 的 `CFBundleExecutable` 读取。
- 测试范围：`cargo test -p eversync-core -p eversync-app`（platform 的 Keychain 用例依赖本机登录钥匙串，无头 CI 上不稳定，跳过；本地可跑全量）。
- 发版流程：改版本号（`src/app/tauri.conf.json` 的 `version` 与相关 Cargo 版本）→ 提交推送 → 打标签并推送：

  ```bash
  git tag vX.Y.Z
  git push origin vX.Y.Z     # Codeup 镜像同样推送标签
  ```

- 签名与公证接入（待 Apple 凭证）：在仓库 Secrets 配置证书与公证凭据，并在 bundle 步骤传入 `APPLE_SIGNING_IDENTITY` 等环境变量（字段见第 3 节）。当前未配置，产物为未签名包。
- 已知限制：macOS arm64 runner 可能排队；未签名产物需在「系统设置 → 隐私与安全性」中放行。