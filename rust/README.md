# EdgeBridge Rust 重构

这里的实验程序从 EdgeBridge 自己的键鼠转发开始。Mac 捕获物理键鼠，Windows 接收输入，按屏幕边缘来回交接。两端用独立证书互相认证。返回本机或断线时，目标端清理已经转发的按键和鼠标按钮。

## 测试

进到本目录，用 Rust 1.95 或更新版本运行。

```sh
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```

测试包含左右布局、指针高度换算、鼠标左右键、修饰键、掉线清理、证书不匹配拒绝、文件清单及流式 SHA-256 校验。回环测试使用本地模拟桌面检验跨屏、回切和纯文本剪贴板，两端物理输入需要另做桌面验收。

## 双机探测

在两台机器上分别构建 `edgebridge-input`。各自持有包含 `DNS:localhost` 的本机证书及私钥，并保存对方的公开证书。可通过已有 SSH 隧道将 Mac 环回端口转发到 Windows 环回端口。Windows 先运行，Mac 再连接。

```text
edgebridge-input --probe PORT left|right LOCAL_CERT LOCAL_KEY PEER_CERT
```

`left|right` 是对方屏幕位于本机的哪一侧。探测只交换配对验证帧。桌面联调时移除 `--probe`，在 Windows 已登录的交互会话运行，并给 Mac 实验程序授予输入权限。实际联调前暂停现有键鼠路由，避免两个进程处理同一组物理输入。

## 当前边界

- 实验程序支持主屏左右相邻。Mac 的键鼠控制 Windows，Windows 屏幕左或右边缘把控制权交还给 Mac。Windows 作为物理输入源及多显示器还待接入。
- 切屏时交换最长 64 KiB 的文本，返回时同步 Windows 上的改动。图片、文件剪贴板和停留在远端时的实时剪贴板同步仍待接入。
- Rust 文件模块已实现独立配对连接上的文件传输、SHA-256 校验和本地暂存。真实拖放的手势交接、原生落地、控制台整合以及替换当前部署还待完成。
