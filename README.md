# BlueBat

Windows 蓝牙设备电量托盘程序，使用 Rust 编写。

BlueBat 常驻系统托盘，用一枚“电池 + 蓝牙”的组合图标显示最后连接设备的电量；左键点击图标可查看当前所有能读到电量的蓝牙设备。

## 功能

- **托盘组合图标**：Windows 电源风格的白色圆角电池轮廓，电池内部按电量填充，用绿 / 琥珀 / 红三档颜色区分电量；左侧是蓝色圆角底的经典蓝牙符文。
- **默认显示最后连接的设备**：记录最后连上来的在线蓝牙设备；之后新连上的设备会成为新的默认。
- **设备列表**：左键单击托盘图标，弹出极简列表（设备类型图标、名称、电量、单选圈）。只展示“当前已连接且 Windows 能读到电量”的设备。
- **手动选择托盘显示**：单击列表中的某台设备固定显示它；再点同一行取消选择，恢复默认的“跟随最后连接”。选择会持久化，断开重连或重启程序后仍保持。
- 右键托盘菜单：跟随最后连接（自动）/ 刷新电量 / 打开蓝牙设置 / 退出。
- 每 5 秒自动刷新、单实例、DPI 感知；无网络、无管理员权限、无后台服务。

## 运行

```powershell
.\dist\BlueBat.exe
```

或从源码构建：

```powershell
cargo build --release
.\target\release\bluebat.exe
```

- 单文件、无运行时依赖。Windows 11 可能把新托盘图标收在 `^` 隐藏图标面板里，可手动拖到任务栏或到“设置 → 个性化 → 任务栏 → 其他系统托盘图标”设为显示。
- 辅助参数（已有一份运行时）：`BlueBat.exe --show` 弹出面板，`BlueBat.exe --quit` 退出。
- 想开机自启动，可把 `BlueBat.exe` 的快捷方式放进 `shell:startup`。

## 实现概要

| 文件 | 职责 |
| --- | --- |
| `src/battery.rs` | 用 SetupAPI 读 Windows PnP 的 `DEVPKEY_Bluetooth_Battery` 电量与设备类型，用 WinRT 的 Connected 选择器确认当前在线，按蓝牙地址合并去重 |
| `src/select.rs` | “最后连接设备”的纯逻辑选择器 |
| `src/icon.rs` | tiny-skia 程序化绘制托盘图标（白描边电池、内部填充、蓝色蓝牙徽章、三档颜色） |
| `src/app.rs` | Win32 托盘、弹窗、设备类型图标、单选与持久化、右键菜单、5 秒定时器 |
| `src/main.rs` | Windows GUI 入口 |

- 状态与日志只在 `%LOCALAPPDATA%\BlueBat\`：`state.txt` 保存 `last_connected` / `manual_selected`；`bluebat.log` 保存运行日志。
- 只读系统数据，不写注册表、不联网。
- 依赖：`windows` 0.58、`tiny-skia` 0.11。

## 开发

```powershell
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
cargo build --release
```

## 已知边界

- 电量与设备类型来自 Windows 自己维护的 PnP 属性；不向系统上报电量的设备不会显示。
- 只显示当前已连接的设备；不显示充电状态；耳机左右耳的独立电量 Windows 未拆分时不单独展示。
- 仅支持 Windows 10/11 x64。

## 许可证

待定。
