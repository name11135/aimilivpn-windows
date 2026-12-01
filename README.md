# AimiliVPN Windows

在 Windows 上查找、检查和切换 VPNGate 宽带候选节点。管理服务使用 Rust，网页交互使用 Rust 编译的 WebAssembly。本机应用可通过 HTTP 或 SOCKS5 使用验证过的 VPN 出口。

[下载 Windows x64 版](https://github.com/name11135/aimilivpn-windows/releases) · [首次安装](#首次安装) · [从源码构建](#从源码构建)

## 从旧版升级

1. 在原目录双击 `Stop.cmd`。
2. 下载并解压 Release ZIP。将包内的 `bin/aimilivpn.exe` 和整个 `dist/` 复制到原安装目录。早期版本若把主程序放在根目录，请同时替换 `Start.cmd`、`Stop.cmd`、`Start.ps1`、`Stop.ps1` 和 `scripts/Service.ps1`，并按下文准备专用 Mihomo。
3. 双击 `Start.cmd`，允许 Windows 的管理员权限提示。原目录的 `config/` 与 `data/` 会继续提供账号、收藏、设置、记住登录和节点归档。

## 首次安装

下载 `AimiliVPN-Windows-v0.1.0-x64.zip` 并完整解压。Windows x64 安装还需要 OpenVPN、Wintun 和您自己的 Mihomo 上游。

1. 安装带 Wintun 的 Windows x64 版 [OpenVPN Community 2.6](https://openvpn.net/community-downloads/)。Aimili 会从安装目录的 `runtime/openvpn26/OpenVPN/bin/` 或系统的 `OpenVPN/bin/` 中查找 `openvpn.exe` 与 `wintun.dll`。自定义位置可通过 `OPENVPN_EXE` 指定绝对路径。
2. 下载 [Mihomo](https://github.com/MetaCubeX/mihomo/releases) 的 Windows x64 核心，把解压后的程序放到 `bin/mihomo.exe`。把 [`examples/mihomo.yaml`](examples/mihomo.yaml) 复制到 `config/mihomo/config.yaml`，在 `proxies` 填入自己的上游，在 `AIMILI-UPSTREAM` 分组加入对应的节点名并选用它。示例只监听本机，默认使用 `REJECT`。
3. 双击 `Start.cmd`，允许管理员权限提示。首次生成的管理账号见 `config/Login.txt`。勾选「在此浏览器记住登录」后，重启 Aimili 仍可在同一浏览器进入。

## 使用代理

| 用途 | 本机地址 |
| --- | --- |
| 管理页 | `http://127.0.0.1:8686/` |
| HTTP / SOCKS5 | `127.0.0.1:7928` |
| FlClash 订阅 | `http://127.0.0.1:7929/clash` |
| Aimili 专用 Mihomo | `127.0.0.1:17890` |

在管理页更新节点，按国家或运营商筛选，选中一条节点连接。等页面出现「出口已验证连通」和出口 IP，再让本机应用使用 `7928`。也可以把订阅地址导入本机 FlClash。

Aimili 通过 `17890` 建立 OpenVPN 隧道。隧道未就绪时，本地代理拒绝出站。端口检查校验 OpenVPN 响应，出口验证还会建立隧道并检查实际出口。VPNGate 志愿节点的可用性会变化，宽带标签来自运营商分类。

双击 `Stop.cmd` 关闭本目录启动的服务。服务日志和 OpenVPN 日志可在管理页查看，也可直接查看 `logs/`。

## 从源码构建

在 Windows x64 安装 Rust MSVC 工具链以及 Visual Studio 的「使用 C++ 的桌面开发」组件，再运行下列命令。

```powershell
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.105 --locked
.\Build.cmd
```

`crates/server` 提供 Windows 服务，`crates/web` 提供浏览器交互，`crates/model` 定义两端共用的数据格式。构建会运行 Rust 测试，并生成 `bin/aimilivpn.exe` 和 `dist/`。

如果只想看管理页，可用独立预览模式。预览在 `http://127.0.0.1:18686/`，账号从 `preview-data/config/Login.txt` 查看。

```powershell
.\Start.ps1 -Preview
.\Stop.ps1 -Preview
```

节点来源与原项目见 [OpenMili/aimili-vpngate](https://github.com/OpenMili/aimili-vpngate)。
