# SpaceView

一个磁盘空间分析桌面工具，定位类似 SpaceSniffer / WizTree：并行扫描磁盘、边扫边实时展示进度，再用大文件列表、类型统计和 Treemap 矩形树三种视角，帮你找出真正占空间的「元凶」。

跨平台（Windows / macOS / Linux），基于 Tauri 2 + Vue 3 + Rust，安装包轻量、扫描引擎跑在原生侧。

## 功能特性

**扫描**

- **元数据扫描**：并行枚举目录，只读枚举结果自带的大小 / 类型，不逐文件 `stat`。实测 `C:\Program Files`（27 万文件 / 94 GB）约 3.4 秒扫完，比逐文件查询快 5～9 倍
- **边扫边看**：扫描过程中按节拍推送增量结果，三个视图实时长大，不必等全盘结束
- **暂停 / 继续 / 取消**：暂停时耗时、速度等统计数字冻结不动，恢复后从断点继续
- **受限目录容错**：无权限目录自动跳过并汇总列出，不中断整次扫描
- **实时进度**：目录数 / 文件数 / 累计大小 / 当前路径 / 扫描速度

**视图**

- **Treemap 矩形树**：下钻式空间占比图，块形变与淡入过渡，悬停显示路径、大小、占比
- **大文件 TopN**：按大小 / 名称排序，支持 ↑↓ 光标、空格勾选、Ctrl/Cmd+A 全选、Shift 范围选择
- **目录树**：左侧递归树，可切换为过滤态扁平列表
- **按类型统计**：按扩展名聚合大小与数量
- **联动导航**：点击目录树定位 Treemap；双击文件打开所在目录；Backspace / 面包屑返回上一级
- **过滤**：名称搜索 + 大小阈值，同时作用于文件列表与目录树

**操作与体验**

- **删除到回收站**：勾选后经确认移入回收站（可恢复）；失败项自动回到勾选集
- **深色 / 浅色主题**、**中 / 英双语**、**减少动画**：一键切换并持久化
- **自动更新**：启动后静默检查 GitHub Release，发现新版本弹窗提示；支持手动检查、下载进度与安装后自动重启

## 技术栈

| 层 | 选型 |
| --- | --- |
| 桌面框架 | Tauri 2（Rust 后端 + 系统 WebView，Windows 为 WebView2） |
| 界面 | Vue 3 + TypeScript + [shadcn-vue](https://www.shadcn-vue.com/) |
| 样式 | Tailwind CSS v4（工具类）+ Less（主题变量 / 动画 / 全局样式） |
| 扫描引擎 | Rust：`metawalk.rs` 并行元数据枚举 + `scanner.rs` 建树聚合 |
| 目录模型 / 删除 | Rust：Arena 目录树、`trash` 后台删除 |
| Treemap 布局 | 纯 TS 实现（`src/lib/treemap.ts`，Squarify） |
| 前后端通信 | Tauri commands + `scan://*` / `delete://*` 事件流 |
| 偏好持久化 | `localStorage` |
| 自动更新 | `tauri-plugin-updater` + GitHub Release 签名清单 |

## 架构

**Rust 侧只负责数据与算法，前端只负责渲染与交互**：`src-tauri/src/engine/` 不含任何 UI / Tauri 代码，可独立做单元测试；组件不直接碰引擎，行为统一在 `src/App.vue` 编排。

扫描的并发模型：worker 线程只做「把目录读成一批元数据」，目录节点分配、父子挂接、TopN 与扩展名统计留在消费线程，树结构单写不加锁；结果通道有界，消费端跟不上时自动形成背压。快照的序列化与 IPC 也在独立线程，不与遍历抢时间。

## 目录结构

```
src/                              # Web 前端
├── App.vue                       # 状态机编排:扫描阶段、过滤/排序/下钻/勾选/偏好
├── api.ts                        # Tauri commands 与事件订阅封装
├── types.ts                      # 与 Rust DTO 一一对应的类型
├── i18n.ts                       # 中 / 英双语字典
├── composables/
│   └── useUpdater.ts             # 自动更新的检查/下载/安装状态机
├── style.css                     # Tailwind v4 入口 + @theme inline 映射
├── styles/
│   ├── theme.less                # 浅色 / 深色主题 tokens(Less 变量)
│   └── app.less                  # 全局布局、质感、滚动条、Treemap 动画
├── lib/
│   ├── format.ts                 # humanSize / 路径 / 截断等展示工具
│   └── treemap.ts                # Squarify 布局算法 + 块收集 + 配色
└── components/
    ├── ui/                       # shadcn-vue 生成的组件(Button/Select/Tabs/Dialog…)
    ├── Toolbar.vue               # 盘符选择、开始/取消/暂停、主题/动效/语言
    ├── UpdateChecker.vue         # 更新入口、提示弹窗与下载进度
    ├── FilterBar.vue             # 名称搜索 + 大小阈值
    ├── DirectoryTree.vue         # 左侧目录树(递归 / 过滤态扁平列表)
    ├── TopFiles.vue              # 大文件 TopN(排序、多选、键盘导航)
    ├── ExtensionStats.vue        # 按扩展名占用统计
    ├── TreemapView.vue           # 下钻式矩形树(悬停详情、块形变过渡)
    ├── StatusBar.vue             # 进度 / 速度 / 完成摘要 / 删除进度
    ├── RowContextMenu.vue        # 复制路径 / 打开所在目录 / 删除到回收站
    ├── ConfirmDelete.vue         # 删除确认对话框
    └── Toast.vue                 # 操作反馈气泡

src-tauri/                        # Rust 后端
├── src/
│   ├── lib.rs                    # Tauri Builder、插件、commands 注册
│   ├── commands.rs               # 前端唯一入口 + 后台线程 + 事件推送
│   ├── state.rs                  # 共享状态(取消/暂停标志、扫描结果、epoch)
│   └── engine/
│       ├── mod.rs
│       ├── scanner.rs            # 扫描编排:建树、聚合、快照、TopN/扩展名统计
│       ├── metawalk.rs           # 元数据遍历:并行枚举目录，只读枚举自带的大小/类型
│       ├── tree.rs               # 目录 Arena、聚合、删除后模型同步
│       ├── deleter.rs            # trash 后台删除
│       └── dto.rs                # 内存结构 → 前端 DTO(camelCase)
├── tests/engine.rs               # 引擎单元测试(10 项)
├── capabilities/default.json     # 插件权限
└── tauri.conf.json

.github/workflows/tauri.yml       # CI:非 tag 推送 / PR 跑测试,推送 tag 构建三平台安装包
```

## 前后端通信协议

**Commands（前端 → Rust）**

| command | 说明 |
| --- | --- |
| `list_drives` | 枚举盘符 / 挂载点 |
| `start_scan(root)` | 启动后台并行扫描 |
| `cancel_scan` | 请求取消当前扫描 |
| `set_paused(bool)` | 暂停 / 继续（耗时与速度在暂停时冻结） |
| `delete_paths(paths)` | 勾选路径批量移到回收站 |
| `cancel_delete` | 跳过尚未开始的删除项 |

**Events（Rust → 前端）**

| event | payload |
| --- | --- |
| `scan://tick` | 目录数 / 文件数 / 字节数 / 当前路径 |
| `scan://snapshot` | 扫描中的部分结果（按节拍推送，边扫边看） |
| `scan://done` | 扫描完成结果 |
| `scan://updated` | 删除后由 Rust 同步好的新结果模型 |
| `scan://cancelled` / `scan://failed` | 空 / 错误信息 |
| `delete://started` / `delete://item` / `delete://done` | 删除逐项进度与汇总 |

## 开发

环境：Node.js 20+、Rust 1.85+（edition 2024）、Tauri 2 的系统依赖（Windows 需 WebView2；Linux 需 `libwebkit2gtk-4.1-dev` 等）。

```bash
npm install
npm run tauri dev          # 启动 Vite + Tauri 调试窗口
```

单独跑前端（浏览器里没有 Tauri API，仅用于样式开发）：

```bash
npm run dev
```

## 构建与校验

```bash
npm run build              # vue-tsc --noEmit && vite build
npm run tauri build        # 打包桌面应用

cd src-tauri && cargo test # 引擎单元测试(聚合 / TopN / 扩展名 / 删除模型同步 / 取消)
```

CI 规则：推送到任意分支或提交 PR 时只跑「测试 + 类型检查 + 前端构建」；只有推送 `v*` tag 才会打包三平台安装包并发布 Release。

若某个平台在 `npm ci` 阶段报 `EIDLETIMEOUT` 或 `Invalid response body while trying to fetch ...`，是 runner 访问 registry.npmjs.org 的超时抖动，与 CPU 架构无关（同轮其他平台通常正常）。工作流已内置三次间隔重试与更长的 fetch 超时；仍失败时用 `gh run rerun <run-id> --failed` 单独重跑该任务即可。

## 自动更新与发布

更新链路：`tauri-plugin-updater` 读取 GitHub Release 的 `latest.json` → 校验 `.sig` 签名 → 下载安装包 → 安装并重启。

**一次性配置（仓库维护者）**

1. 签名密钥已生成在 `.tauri-keys/`（该目录已被 `.gitignore` 忽略）：
   - `spaceview`：**私钥**，绝不提交、不外传；丢失后将无法为已安装用户发布更新。
   - `spaceview.pub`：公钥，内容已写入 `src-tauri/tauri.conf.json` 的 `plugins.updater.pubkey`。
2. 把私钥写入 GitHub 仓库 Secrets（Settings → Secrets and variables → Actions → New repository secret）：
   - 名称：`TAURI_SIGNING_PRIVATE_KEY`，值：`spaceview` 文件的完整内容（单行 base64）。
   - 名称：`TAURI_SIGNING_PRIVATE_KEY_PASSWORD`，值：生成密钥时输入的密码。
     - 若密钥是用空密码生成的，**不要创建**这个 Secret（不是填一个空格）。
     - 当前这份密钥是**带密码**的，必须设置，否则签名会报 `Wrong password for that key`。
   - 也可用 GitHub CLI 在仓库根目录执行：
     ```bash
     gh secret set TAURI_SIGNING_PRIVATE_KEY < .tauri-keys/spaceview
     gh secret set TAURI_SIGNING_PRIVATE_KEY_PASSWORD   # 交互式输入密码
     ```
3. 确认五处版本号一致：`package.json`、`package-lock.json`、`src-tauri/Cargo.toml`、`src-tauri/Cargo.lock`、`src-tauri/tauri.conf.json`。

**发布流程**

```bash
git tag v1.1.2
git push origin v1.1.2
```

推送 `v*` tag 后，CI 会为 Windows / macOS（Apple Silicon）/ Linux 构建安装包，签名后连同 `latest.json` 一起上传到同名 GitHub Release。macOS 只发布 arm64 版本，未构建 Intel x86_64 版。请勿把该 Release 改为草稿或删除，否则 `releases/latest/download/latest.json` 将失效，客户端将检查不到更新。

客户端行为：启动约 1.5 秒后静默检查一次；顶栏刷新图标可手动检查。发现新版本时弹窗展示版本号和更新说明，点击「下载并安装」后实时显示进度，完成后自动重启。浏览器 `npm run dev` 预览下没有原生 IPC，会自动跳过更新检查。

**常见报错**

| 报错 | 原因与处理 |
| --- | --- |
| `incorrect updater private key password: Missing comment in secret key` | `TAURI_SIGNING_PRIVATE_KEY` 实际取到的是空值：Secret 没建在当前仓库、名称拼错，或建成了 Environment secret。用 `gh secret list` 确认名称存在，再用 `gh secret set TAURI_SIGNING_PRIVATE_KEY < .tauri-keys/spaceview` 重设 |
| `Missing encoded key in secret key` | 把已经是 base64 的私钥又编码了一次。直接粘贴 `spaceview` 文件的原文（单行 base64）即可 |
| `failed to decode base64 secret key` | Secret 里带了换行或空格（例如 `base64 -w0` 之后又手工折行）。必须是单行、无空白 |
| `incorrect updater private key password: Wrong password for that key` | `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` 与实际密码不匹配：常见于是「留空」时敲了一个空格，或密钥换过但 Secret 没更新。确认密码与生成密钥时输入的一致；空密码密钥则删除该 Secret |

工作流在打包前会先判空私钥、检查是否含空白，并用真实私钥跑一次签名自检（约几秒）。密钥与密码不匹配会在这一步直接失败并输出原因，不必白等一轮三平台构建。

## 许可

MIT © 2026 shuishenhuole
