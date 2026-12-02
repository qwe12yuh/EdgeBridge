# EdgeBridge Rust

Rust 负责键鼠跨屏、剪贴板同步和双向拖放路由。Mac 捕获物理输入，Windows 注入对应的系统事件。Finder 和资源管理器里的拖放分别由 AppKit 和 OLE 完成，现有协调器负责两端的传输会话。两台电脑的 Rust 键鼠端使用独立证书互相认证。

## 构建与验证

Mac 打包成一个 `EdgeBridgeRust.app`。同一个应用进程运行 Rust 输入路由和 AppKit 拖放助手。在 Windows 编译 Rust 键鼠与暂存程序，再构建原生 OLE 助手。

```sh
cargo test --locked --manifest-path rust/Cargo.toml
cargo clippy --locked --manifest-path rust/Cargo.toml --all-targets -- -D warnings
sh scripts/build-rust-macos-app.sh
```

```powershell
cargo build --release --locked --manifest-path rust/Cargo.toml --bins
powershell -NoProfile -File .\scripts\build-gesture-lab-windows.ps1
```

Mac 对单个 EdgeBridge Rust 应用开启辅助功能和输入监控。可用应用参数 `--check-input` 查询，`--request-input` 打开 macOS 的授权提示。持续发布时用 `EDGE_BRIDGE_SIGNING_IDENTITY` 配置固定的代码签名身份，沿用应用标识 `dev.edgebridge.rust`。临时签名构建升级后可能需要重新授权。

Windows 键鼠端使用以下命令。使用 `auto` 时，屏幕方向由配对后的 Mac 控制台在连接时传入。

```text
edgebridge-input.exe PORT auto LOCAL_CERT LOCAL_KEY PEER_CERT
```

两端分别保管自己的私钥并交换公开证书。Rust 输入端证书包含 `DNS:localhost`。可以在 Mac 和 Windows 的独立 Rust 程序上都加 `--probe` 交换配对验证帧。探测模式用于单独启动的测试端口。

## 配对与控制台

使用 `node src/cli.mjs init-lab /absolute/private/pair mac-peer windows-peer` 生成文件拖放配对。在 Mac 的源配置中设 `"routeBackend": "rust"`，让 `routeSocket` 和 `nativeIPC` 分别指向 Rust 控制台运行目录里的套接字和原生 IPC 子目录。两端的上传接收配置都可以设置 `rustStagingBinary`，让 Rust 写入并做 SHA-256 校验。

Windows 在已登录的桌面会话中各建一个按需计划任务。两个任务都使用 `edgebridge-task.exe <local.json>` 作为操作。键鼠任务的配置指向上面的 `edgebridge-input.exe` 命令，拖放任务的配置指向 `node src/gesture-lab.mjs <windows.local.json>`。任务配置包含 `executable`、`workingDirectory`、`log` 三个绝对 Windows 路径，以及 `arguments` 字符串数组。启动器以无窗口方式运行子进程，将输出追加到 `log` 和对应的 `.err` 文件。停止任务时，Windows 同时关闭该任务的子进程。

Mac 控制台示例使用独立端口，详见 [Rust 控制台配置](../examples/rust-dashboard.example.json)。`inputApp` 指向打包生成的 `EdgeBridgeRust.app`。如果还在用分开的实验程序，可额外设置 `gestureApp` 作为独立 AppKit 助手。

```sh
node src/dashboard.mjs /absolute/private/runtime/dashboard.local.json
```

在页面可一起启动或停止键鼠、文本剪贴板和文件拖放，单独查看是否就绪，并切换 Mac 在左或在右。运行中应用布局会短暂重连，请先松开键鼠，把指针放回 Mac。Windows 任务端口和 Mac 配对配置中的各端口必须对应，控制台通过已信任的 SSH 隧道连接。

## 验收范围

- 双向模拟桌面回环测试覆盖按住跨屏、提前松手、目标窗口不匹配、错配会话、断线后按键清理，以及系统落地时间须晚于真实松手。
- Rust 文件传输和暂存通过双端校验。真实拖放还要在 Finder 与资源管理器里分别试拖并检查文件内容。
- 当前支持 Mac 作为物理键鼠源、两台主屏左右相邻。Windows 作为物理输入源和多显示器待实现。
- 剪贴板在切屏时同步纯文本，上限 64 KiB。原生手势沿用文件完整暂存后接续的流程。
