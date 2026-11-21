# EasiCam Rust

面向 Windows 的视频展台可运行首版：常驻进程管理摄像头，原生窗口提供直播、拍照、照片浏览、基础批注和发送白板。当前重点是打通日常使用流程；SC06 实机的摄像头模式、连续开关、释放交接和长期运行仍需现场验收。

## 构建与启动

项目使用 **Rust 1.100.0 / Edition 2024**，通过 `rust-toolchain.toml` 固定工具链版本。在 Windows 安装 rustup 和 Visual Studio C++ 构建工具后执行：

```powershell
rustup toolchain install 1.100.0 --profile minimal --component rustfmt --component clippy
cargo build --release
.\target\release\easicam.exe
```

双击 EXE 或无参数启动默认显示展台窗口；已有常驻实例时唤起该实例。关闭窗口回到常驻状态。需要彻底退出时使用 `quit`。

| 命令 | 用途 |
| --- | --- |
| `easicam.exe` / `easicam.exe show` | 显示窗口，必要时启动常驻进程 |
| `easicam.exe resident` | 直接运行常驻进程，供启动器或诊断使用 |
| `easicam.exe status` | 查询常驻进程是否响应 |
| `easicam.exe release` | 请求释放摄像头，供旧版展台接管 |
| `easicam.exe quit` | 请求退出常驻进程 |
| `easicam.exe probe` | 枚举摄像头并采集 60 帧，输出设备和采集诊断 |

`probe` 会打开摄像头，建议先释放或退出正在占用设备的展台软件。切换旧版时先执行 `release`，确认释放成功后再启动旧版。

`release` 会等待摄像头采集线程完成释放；退出码为 0 且输出 `released` 表示交接完成，`not running` 表示新版未运行。超时或故障返回非零退出码。可使用包装器自动完成确认后再启动旧版：

```powershell
.\scripts\launch-legacy.ps1 -OldExe 'C:\Program Files\Seewo\EasiCamera.exe'
```

包装器默认调用当前仓库的 `target\release\easicam.exe`，也可通过 `-EasiCamExe` 指定新版路径。只有收到上述两种成功回复才启动旧版；脚本不会安装自启项或修改快捷方式。

## 照片、设置与恢复

程序按普通用户权限启动。设置、照片登记表及恢复记录优先放在 `%APPDATA%\easicam`；该目录无法写入时依次使用 `%LOCALAPPDATA%\easicam`、程序旁的 `easicam-data`，并复制可读取的旧配置和照片记录。默认照片目录优先选择可写的固定 D 盘 `展台照片`，其次是用户 `Pictures\展台照片`，最后使用数据目录内的 `photos`；可在界面调整。照片按本地日期分目录保存，导入照片会生成受管理副本。

默认保留 180 天，正常结束会话时每天最多执行一次过期清理。清理只针对应用登记的照片；更改保存目录后，原有已登记照片仍可浏览和管理。设置可关闭自动过期清理。

异常结束后，下次启动可恢复当日本地日期内最后一次保存的工作状态，并显示最近活动时间。正常结束会话会撤销恢复标记并清除恢复记录。恢复记录和照片是分开保存的。

## 日志与验收

诊断日志位于 `%APPDATA%\easicam\logs`，按实际操作和错误事件写入。`current.log` 和 `previous.log` 各最多 5 MiB，总量最多 10 MiB；日志包含本地时间和进程号，记录崩溃信息。诊断模块通过标准库写文件，使用项目现有的 Chrono 记录时间，不依赖后台日志轮询。

SC06 实机验收应覆盖首次启动与再次唤起、直播与拍照方向、窗口关闭后的常驻行为、新旧版摄像头交接、照片保留和当日异常恢复，以及真实希沃白板接收照片。自动化检查与本地模拟接收端用于验证软件逻辑，现场设备结果另行记录。
