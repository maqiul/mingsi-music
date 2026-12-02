# 明思音乐 · mingsi-music

一个 Windows / Linux / macOS 的桌面在线音乐播放器。界面用 [gpui](https://github.com/zed-industries/zed) 直绘,音源以**独立进程插件**的形式挂载:宿主与插件之间走 stdin/stdout 上的 JSON-RPC 2.0,仓库内置一个华为音乐音源。

> 代码许可不等于内容许可。本项目不提供任何平台账号、接口或音乐内容的授权,使用边界与免责见 [docs/DISCLAIMER.md](docs/DISCLAIMER.md)。

## 现状

| 平台 | 产物 | 验证程度 |
| --- | --- | --- |
| Windows x64 | `*-win64-setup.exe`(NSIS,按用户安装)、`*-win64-portable.zip`、独立音源包 | 真机跑通:登录、发现页、歌单、搜索、取流播放、歌词 |
| Linux x64 | `mingsi-music_*_amd64.deb`(`/opt/mingsi-music` + 桌面项 + `mingsi-music` 命令) | 由 CI 构建,未在真机验证 |
| macOS arm64 | `*-macos-arm64.dmg`(`.app` 包) | 由 CI 构建,未在真机验证 |

三平台产物都**没有代码签名**。Windows SmartScreen 与 macOS Gatekeeper 会拦一次;Linux 侧 `dpkg -i` 无阻拦。校验和随每个 Release 一并给出(`SHA256SUMS.txt`)。

## 安装

到 [Releases](../../releases) 下按平台取一个包:

```bash
# Windows:双击安装,只写当前用户,不需要管理员权限
mingsi-music-0.1.0-win64-setup.exe

# Debian / Ubuntu
sudo apt install ./mingsi-music_0.1.0_amd64.deb
mingsi-music

# macOS:拖进「应用程序」即可
open mingsi-music-0.1.0-macos-arm64.dmg
```

## 从源码构建

需要 Rust 1.89 或更新(edition 2024)。

```bash
cargo build --release --workspace   # 宿主 target/release/mingsi-app + 插件可执行文件
cargo test --workspace              # 全部单测离线可跑,不碰网络
```

打包脚本各自只认 `target/release` 里已经躺好的产物:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File packaging/package-windows.ps1
```

```bash
bash packaging/package-linux.sh     # 需要 dpkg-deb
bash packaging/package-macos.sh     # 需要 hdiutil、iconutil
```

Linux 编译期需要的系统包见 [.github/workflows/ci.yml](.github/workflows/ci.yml):`libasound2-dev`、`libx11-dev`、`libxkbcommon-x11-dev`、`libssl-dev`、`libfontconfig1-dev`、`libgtk-3-dev`。

发版方式是打标签,剩下的交给 Actions:

```bash
git tag v0.1.0 && git push origin v0.1.0   # release.yml 三平台出包并发布 GitHub Release
```

## 目录

| crate | 职责 |
| --- | --- |
| `mingsi-proto` | 线格式:Content-Length 分帧的 JSON-RPC 2.0、错误分类、业务 DTO |
| `mingsi-plugin` | 协议双端:宿主侧客户端 + 插件侧 SDK(`serve_stdio`) |
| `mingsi-library` | 本机曲库:一首录音一行,收藏/歌单/队列只引用本地行 ID |
| `mingsi-lyrics` | 歌词内核:LRC 解析与序列化、行级与字级时间轴查找、译文按时间合并 |
| `mingsi-player` | 播放编排:把音源、曲库、歌词串成搜索 → 取流 → 播放 |
| `mingsi-source-huawei` | 内置音源插件:直连生产接口,提供搜索 / 取流 / 歌词 / 登录 / 收藏 / 歌单 |
| `mingsi-app` | 桌面外壳:gpui 界面 + 宿主服务(会话存储、登录窗口、日志) |

## 加一个音源

音源是**另一个进程**,崩溃不会带走宿主。装法只有两条:

1. 把插件目录放进宿主可执行文件同级的 `plugins/` 下(macOS 应用包内是 `Contents/Resources/plugins/`);
2. 启动时用 `--plugin-dir <目录>` 指过去。

```
plugins/huawei/
├── source.json                  # 清单:id、版本、各平台的入口相对路径
└── bin/mingsi-source-huawei.exe # 由 cargo build 产出
```

清单的 `entry` 按 `windows-x64` / `linux-x64` / `darwin-arm64` 这样的平台键给路径,详见 `crates/mingsi-plugin/src/manifest.rs`;要实现的回调列在 `crates/mingsi-plugin/src/sdk.rs`。

## 数据与登录

- 数据目录:Windows 取 `%APPDATA%\mingsi-music`,类 Unix 取 `$XDG_DATA_HOME/mingsi-music`(退回 `~/.local/share`)。可用 `--data-dir` 覆盖。
- 登录走系统浏览器的 OAuth(PKCE),宿主临时托管一个带调试端口的浏览器实例抓回调;抓不到时退回「交给你默认浏览器」。**不要**在别人的机器上共享你的数据目录。
- 一次登录拿到的业务令牌有效期为 7 天(由平台侧决定)。续期令牌当前也会落盘,但静默续期尚未接入,过期需重新登录。
- 会话文件是 base64 编码,不是加密。同机同用户的进程都能读走它,这是已知取舍,列在这里而不是藏起来。

## 许可

- 代码:AGPL-3.0-only,全文见 [LICENSE](LICENSE),第三方归属见 [NOTICE](NOTICE)。
- 界面字形取自 Lucide(ISC),应用与安装图标由 `crates/mingsi-app/build.rs` 按几何绘制,说明见 [docs/icons.LICENSE.txt](docs/icons.LICENSE.txt)。
- 音乐内容、平台接口与商标不属于本项目,也不随本许可分发。
