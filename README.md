# PCL 战团版 · Rust 重写

> 用 Rust 重写 [WWL221/PCL-Warband](https://github.com/WWL221/PCL-Warband)：保留原来的「《骑马与砍杀：战团》+ WSE2」功能，把 VB.NET / WPF 的 PCL2 二次创作换成一个**单文件、无 .NET 依赖**的 Windows 桌面启动器。
>
> 界面用 eframe / egui 重画；Warband 相关的逻辑逐项对照原版移植，并补充了测试。

![战团页](docs/screenshot-warband.png)

![下载页](docs/screenshot-download.png)

![1257AD 主菜单](docs/screenshot-1257ad-menu.png)

<sub>战团页 / 下载页截图来自本机真实安装（《骑马与砍杀：战团》1.174 + WSE2 1.1.4.8 + 1257AD 工作副本，共 7 个模块）。`E:\骑马与砍杀\骑砍mod` 只是 mod 库，不是游戏目录；演示时把 1257AD 复制进游戏 `Modules` 并用 `--warband-launch` 实测进入 1257AD 主菜单（见第三张图）。</sub>

## 这是什么

原版 PCL-Warband 是建立在 [PCL2](https://github.com/Hex-Dragon/PCL2) 上的第三方修改版，用 PCL2 的界面给《骑马与砍杀：战团》和 WSE2 做了一个启动器。
这次重写只保留了与 Warband 有关的部分，原来的 PCL2 框架（Minecraft、登录、更新器、各种主题等）没有移植。

| | |
|---|---|
| 上游 | [WWL221/PCL-Warband](https://github.com/WWL221/PCL-Warband) |
| 技术栈 | Rust（edition 2024）+ eframe 0.38 / egui 0.38，单 exe，GNU 工具链即可编 |
| 平台 | Windows 10 / 11 x64 |
| 许可 | MIT（本重写代码）；PCL 相关声明见 [LICENCE](LICENCE) |

## 功能

- **游戏目录**：读 Steam 注册表 → `libraryfolders.vdf` → 固定盘符兜底自动定位 `steamapps\common\MountBlade Warband`，也可以「浏览…」手动选。
- **模块扫描**：遍历 `Modules\*`，解析 `module.ini` 的 `module_name` / 兼容版本，统计 `Resource` 体积；支持模块预览图（`preview / module_preview / art / logo / main`）并允许「更换图片 / 清除」自定义图片。
- **WSE2 启动**：与 WSE2 官方启动器一致的命令行；`--module` 放最后、模块名不加引号（WSE2 的解析器不剥引号）。工作目录为游戏根目录，附加参数按原样追加。界面提供 x86 / x64 两档，和旧版一致。
- **启动前体检**：核对游戏目录、exe、`steam_appid.txt`（48700）、WSE2 运行库（含 Lua / VC / FMOD / Steam / `core_physics_materials`）、模块 `module.ini`、32 位 2GB 内存风险、≥512MB 的异常 `.brf`、WSE2 配置是否存在等。
- **崩溃速诊**：读 `rgl_log.txt` 末尾 400 行，按内存耗尽 / 缺网格 / 物理碰撞 / 版本不匹配等已知特征给出结论。
- **WSE2 配置中心**：16 个关键项（纹理、MSAA、阴影、尸体数量、物理线程、FXAA、声音……）+ 低配 / 均衡 / 高画质三套预设；写前自动备份（保留最近 10 份），临时文件原子替换。
- **内置 WSE2 载荷**：`assets/wse2-payload.zip` 是 WSE2 1.1.4.8 运行库（4 个 exe、Lua / VC / FMOD / Steam DLL、FXAA / postFX、`steam_appid.txt`、`CommonRes/core_physics_materials.brf`，共 15 项）；「一键安装 WSE2」释放到游戏目录，已有同名文件备份为 `*.bak_pwl_<时间戳>`。也支持从本地 zip 安装（只按白名单文件名取文件、写到固定相对路径，不信任 zip 自带的路径）。
- **下载器**：HTTP/HTTPS 直链多线程分片（最多 16 线程）、`Range` 探测、`.pwl.json` 元数据、原地断点续传（退出启动器后仍可继续）；支持暂停 / 继续 / 取消 / 打开位置，完成后可选解压 zip。支持网盘分享页识别与提示。
- **命令行**：沿用原版的 `--warband-*` 开关（见下）。
- **设置兼容**：直接读写原版的 `%APPDATA%\PCL Warband\warband.txt`，旧设置可以继续用。

## 构建

环境（实测）：Windows x64、Rust `1.100.1`（`stable-x86_64-pc-windows-gnu`）、MSYS2 mingw-w64 binutils 2.47。

> 为什么还要 MinGW binutils？Rust 的 `windows-gnu` 目标现在用 raw-dylib；rustc 会调用 dlltool 生成导入库，而 dlltool 又需要同目录或 PATH 里的 `as.exe`。`rust-mingw` 自带的 dlltool 只有一半，所以用 GNU 工具链编 Windows GUI 前需要完整 binutils。

```powershell
# 本机 Rust 放在 E:\ai\rust（见 E:\ai\rust\README.md）
. E:\ai\rust\env.ps1

# 首次：把 MSYS2 的 mingw-w64 binutils 及运行 DLL 下到 .toolchain\（已做过可跳过）
.\scripts\fetch-mingw-binutils.ps1

# 每个新 PowerShell 会话：加载 Rust 环境 + 把 binutils 加进 PATH
. .\scripts\dev-env.ps1
cargo build --release
# 产物：target\release\pcl-warband.exe（已内嵌 WSE2 载荷与图标）
```

`fetch-mingw-binutils.ps1` 从 `repo.msys2.org/mingw/mingw64/` 下载 binutils 2.47 及 zlib / zstd / gettext-runtime / libiconv 的 DLL，并解到 `.toolchain\`（这些文件体积较大，已在 `.gitignore` 里，不随仓库提交）。需要 Python 3 + `zstandard` 模块来解 `.tar.zst`。已经装好 MSYS2 的话，也可以直接把 `C:\msys64\mingw64\bin` 加到 PATH。

`cargo build` 和 `cargo test` 都需要这套 binutils（`cargo check` 不需要）。

## 使用

1. 打开 `pcl-warband.exe` → 「战团」页（默认）。
2. 填 / 自动检测游戏目录，点「加载」。
3. 选模块、选运行目标（x64 推荐）、按需改附加参数，点「启动游戏」。
4. 「启动前体检」里可看体检结果；「崩溃速诊」读日志尾部并给结论。
5. 「WSE2 性能配置」展开后修改数值、点预设或「保存配置」。
6. 顶部「下载」页：粘贴直链、选保存目录、线程数后「开始下载」；断点元数据在目标文件旁的 `.pwl.json`。
7. 顶部「下载」可切换回「战团」；窗口有滚动条，较小的屏幕上往下滚即可看到体检、诊断和配置。

### 路径

| 内容 | 路径 |
|---|---|
| 启动器设置（与旧版共用） | `%APPDATA%\PCL Warband\warband.txt` |
| 自定义模块预览图 | `%APPDATA%\PCL Warband\previews\` |
| WSE2 配置 | `文档\Mount&Blade Warband WSE2\rgl_config.ini` |
| 配置备份 | 同目录 `rgl_config.ini.bak_yyyyMMdd_HHmmss` |
| 日志 | `<游戏目录>\rgl_log.txt` |

### 命令行（无界面）

```text
pcl-warband.exe --warband-launch                 按 warband.txt 里的设置启动一次
pcl-warband.exe --warband-download <url> [目录]  下载到指定目录（默认 <游戏目录>\Modules）
pcl-warband.exe --warband-install-wse2 [目录]    安装内置 WSE2（默认用设置里的游戏目录）
pcl-warband.exe --version
pcl-warband.exe --help
```

退出码：`0` 成功，`1` 执行失败，`2` 参数错误。发布版是 Windows GUI 子系统；从终端调用时会附着到父控制台打印输出。

还有两个给测试/便携模式用的环境变量：`PCL_WARBAND_DATA_DIR` 重定向数据目录，`PCL_WARBAND_CONFIG_DIR` 重定向 WSE2 配置目录。

## 测试

```powershell
. .\scripts\dev-env.ps1
cargo test --lib
cargo test --test download_engine
```

测试覆盖：设置读写、Steam `libraryfolders.vdf` 解析、`module.ini` 解析、WSE2 参数拼装、体检 / 诊断、配置读写与备份、预制预设、WSE2 载荷安装与备份、预览图查找、MOD 库、下载元数据、Range 分片、暂停恢复、取消清理、zip-slip 防护等。

## 与原版的关系

- 本仓库的 `rust-rewrite` 分支是 `WWL221/PCL-Warband` 的 **Rust 重写**：父提交是原版 `master`，并在此之上用 Rust 工程替换了原 VB.NET 文件；原版实现仍可从 `master` 查看，没有逐行翻译 WPF 代码。
- 设置文件名、`warband.txt` 格式、`.pwl.json` 分片元数据、`rgl_config.ini` 备份命名、WSE2 命令行 / 载荷文件清单等均按原版保留；旧版已有的下载进度元数据也可接着用。
- 相对原版顺手修掉的几个问题：预设不再被旧输入框值覆盖；非 206 的 Range 响应不再被误写入分片；合并前核对总大小；解压前做 zip-slip 校验；WSE2 zip 只按白名单文件名安装；内置 WSE2 载荷补全原版缺失的 Lua / VC / FMOD / Steam 运行库与 `core_physics_materials.brf`，干净游戏目录也能直接启动。
- [LICENSE](LICENSE) 是原仓库的 MIT 许可；[LICENCE](LICENCE) 是原仓库保留的 PCL 分发 / 合理使用声明。界面与「PCL 战团版」名字来自原项目，本作与 PCL 官方、TaleWorlds、WSE2 作者均无关联。

## 源码结构

| 文件 | 作用 |
|---|---|
| `src/app.rs` | eframe / egui 界面：战团页、下载页、状态机 |
| `src/theme.rs` | 蓝白配色、中文字体加载、卡片样式 |
| `src/warband.rs` | 游戏定位、模块扫描、参数拼装、启动、体检、崩溃速诊 |
| `src/config.rs` | `rgl_config.ini` 读写、备份、16 个旋钮、3 套预设 |
| `src/wse2.rs` | 内置 WSE2 载荷、安装、zip 安装 |
| `src/download.rs` | 多线程分片 / 断点续传 / 解压 |
| `src/settings.rs` | `warband.txt` |
| `src/art.rs` / `src/mod_library.rs` | 模块预览图、MOD 搜索链接库 |
| `src/cli.rs` / `src/console.rs` | 命令行开关与父控制台附着 |
| `src/util.rs` | 格式化、原子替换、URL 编码等 |

## 限制

- 只支持 Windows。
- 界面和旧版一样只显示 x86 / x64 两种客户端；核心里的专用服务器运行时枚举仍在（供库调用 / 旧设置读取），但 UI 没有入口。
- 自动化测试覆盖核心逻辑，界面做过真实窗口截图验收；本机用完整游戏目录 + 1257AD 工作副本实测，`--warband-launch` 能启动 WSE2 并进入 1257AD 主菜单（见上图；只验证到主菜单，未深入游玩）。
- 内置载荷基于 WSE2 1.1.4.8 官方包整理为 15 个运行文件（SHA-256 `069BC08FE12805F06809D213581EBA0ADB8DE27E677A0EFB03915E2EE8999FD4`）；原仓库的 6 文件载荷在干净游戏目录会因缺 `lua5164.dll` / `core_physics_materials.brf` 等无法启动。
- 本机 1257AD 源码包不完整：根目录缺 22 个数据文件（实际在其 `备份` 目录里），且缺自定义 `Resource\hair.brf`。演示副本在游戏 `Modules\1257AD`，从 `备份` 恢复缺失数据并把缺失发型名临时映射到自带发型；`骑砍mod` 里的原件没有改动。
- Release 未签名，Windows 可能弹 SmartScreen；下载器只支持 HTTP(S) 直链，不解析网盘分享页。