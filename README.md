# EasiCam Rust

> [!WARNING]
> **本项目正处于开发周期中，功能和界面随时可能变化，运行中可能出现不稳定、卡顿或数据丢失等问题。**
> 请不要把它作为课堂上唯一的展台软件；正式使用前请先在自己的设备上充分试用，并保留原版希沃展台软件以便随时切换（见下文 [与原版切换](#与原版切换)）。遇到问题时，附上 [诊断日志](#日志与诊断) 反馈会很有帮助。

面向 Windows 的视频展台软件，用 Rust 重写希沃展台（EasiCamera 4419）的日常功能：常驻进程管理摄像头，原生窗口提供直播、批注、拍照、照片浏览、对比教学和发送白板。界面与操作沿用原版习惯。

![实时画面与批注](docs/images/live.png)

## 功能一览

| | |
| --- | --- |
| ![批注色板](docs/images/pen.png) | ![画面调节](docs/images/adjust.png) |
| **批注**：12 色色板、三档笔宽，支持压感、多点触控和笔尖预测，书写跟手；多根手指各写各的（可在设置中关闭）；橡皮按触点大小擦除，长按撤销可清屏。 | **画面调节**：旋转、缩放、自动／手动亮度、图像／文本／动态情景模式、画面锁定与镜像；按原版设置 SC06 的曝光、对焦和防频闪。 |
| ![相册侧栏](docs/images/photos.png) | ![对比教学](docs/images/compare.png) |
| **拍照与相册**：拍照、倒计时拍照、导入图片和视频（可多选），侧栏浏览照片，视频页可播放、拖动进度、调音量，照片按日期保存并定期清理。 | **对比教学**：实时画面与照片最多四格同屏，可拖动交换位置、单格临时全屏，每格独立批注。 |

其他：
- **常驻与秒开**：关闭窗口后进程常驻，再次打开直接唤起；不缓存上一节课的画面。
- **展台灯与实体按键**：通过 HID 控制 SC06 补光灯，实体按键支持拍照、旋转、缩放、最小化。
- **异常恢复**：意外退出后，当天再次打开可恢复上次的批注与布局。
- **发送白板**：照片可发送到希沃白板。
- **自动扫描**：工具条“自动扫描”（接希沃展台时显示）选择彩色模式或文本模式后，把纸张平放在画面中；纸张静止即自动找出四角、透视矫正并去阴影增强，结果存入相册，随后倒计时扫描下一张，直到“退出扫描”。识别与矫正全部在本机完成。

## 安装

从发布页下载 `EasiCam-Setup-<版本>.exe` 运行即可。默认为所有用户安装到 `Program Files\EasiCam`，需要管理员权限；不能取得管理员权限时，可在命令行加 `/CURRENTUSER`，只为当前用户安装。安装时可选择创建桌面快捷方式和登录时在后台启动。

升级时直接运行新版安装包，它会先让正在运行的常驻进程正常退出。卸载不会删除设置、日志和照片（位置见 [照片、设置与恢复](#照片设置与恢复)）。安装包暂未签名，Windows 可能提示“未知发布者”。

## 构建与启动

项目使用 **Rust 1.100.0 / Edition 2024**，通过 `rust-toolchain.toml` 固定工具链版本。在 Windows 安装 rustup 和 Visual Studio C++ 构建工具后执行：

```powershell
rustup toolchain install 1.100.0 --profile minimal --component rustfmt --component clippy
cargo build --release
.\target\release\easicam.exe
```

双击 EXE 或无参数启动时显示展台窗口；已有常驻实例时唤起该实例。关闭窗口后程序回到常驻状态，需要彻底退出时使用 `quit`。

| 命令 | 用途 |
| --- | --- |
| `easicam.exe` / `easicam.exe show` | 显示窗口，必要时启动常驻进程 |
| `easicam.exe resident` | 直接运行常驻进程，供启动器或诊断使用 |
| `easicam.exe status` | 查询常驻进程是否响应 |
| `easicam.exe release` | 请求释放摄像头，供旧版展台接管 |
| `easicam.exe quit` | 请求退出常驻进程 |
| `easicam.exe probe [WxH] [--native]`<br>`easicam.exe probe [WxH] --upload` | 列出摄像头和格式，从冷启动连续采集 10 秒，输出帧率、亮度变化、帧积压和每帧耗时；`--native` 不解码，只测设备本身的帧率；`--upload` 不开摄像头，只测本机 GPU 两种上传画面方式的耗时 |

`probe` 会打开摄像头，请先用 `quit` 退出常驻进程，或关闭其他占用设备的展台软件。可选参数 `WxH`（例如 `1920x1080`）指定分辨率，便于比较不同格式下自动曝光的收敛速度。Release 版是窗口程序，需要重定向才能看到输出：

```powershell
.\easicam.exe probe 2>&1 | Tee-Object probe.txt
```

## 与原版切换

切换到旧版前先执行 `release`。它会等待摄像头采集线程释放设备：退出码为 0 且输出 `released` 表示交接完成，`not running` 表示新版未运行；超时或故障时返回非零退出码。也可以用包装脚本，确认释放后再启动旧版：

```powershell
.\scripts\launch-legacy.ps1 -OldExe 'C:\Program Files\Seewo\EasiCamera.exe'
```

脚本默认调用当前仓库的 `target\release\easicam.exe`，也可通过 `-EasiCamExe` 指定新版路径。只有收到上述两种成功回复才会启动旧版；脚本不会安装自启项或修改快捷方式。

## 照片、设置与恢复

程序以普通用户权限运行。设置、照片登记表和恢复记录优先放在 `%APPDATA%\easicam`；该目录无法写入时，依次改用 `%LOCALAPPDATA%\easicam` 和程序旁的 `easicam-data`，并复制可读取的旧配置和照片记录。

直播默认优先使用 1080p，或设备支持的较低预览档。拍照和扫描使用当前分辨率。需要更高分辨率时，可在侧栏“展台”页切换，程序会记住所选档位。

默认照片目录依次选择：可写的固定 D 盘 `展台照片`、用户 `Pictures\展台照片`、数据目录内的 `photos`，也可在界面中修改。照片按本地日期分目录保存，导入的图片和视频会生成受管理的副本。视频用 Windows 自带的解码器播放。

照片默认保留 180 天，正常结束会话时每天最多清理一次过期照片。清理只针对程序登记过的照片；更改保存目录后，原有照片仍可浏览和管理。自动清理可在设置中关闭。

异常结束后，当天再次启动时可恢复最后一次保存的工作状态，并显示最近活动时间。正常结束会话会清除恢复记录。恢复记录与照片分开保存。

## 日志与诊断

诊断日志位于 `%APPDATA%\easicam\logs`，记录操作、错误和崩溃信息，包含本地时间和进程号。`current.log` 和 `previous.log` 各最多 5 MiB，总量不超过 10 MiB。反馈问题时请附上这两个文件；摄像头相关问题再附上 `probe` 的输出。

直播时日志每 10 秒记一行 `perf`：采集线程（读取与解码、转 BGRA、窗口没来得及取走的帧）和窗口（上传、绘制、从到达到画出）各环节的次数和耗时。画面卡顿时，可在接展台的电脑上运行测试脚本，它依次测设备本身的帧率（`probe --native`）、解码后的帧率，加 `-Window` 再打开窗口收集 `perf` 行，结果写进一个报告文件：

```powershell
.\scripts\perf-test.ps1 -Exe .\easicam.exe -Sizes 3264x2448,1920x1080 -Window
```

## 开发

```powershell
cargo test
cargo clippy --all-targets
cargo fmt --check
```

- 提交遵循 Conventional Commits，描述用中文，一个提交只做一件事，详见 [CLAUDE.md](CLAUDE.md)。
- README 截图由离屏渲染测试生成，界面改动后可重新生成到 `docs/images`：

  ```powershell
  cargo test --lib readme_screenshots -- --ignored --nocapture
  ```

- 设计与原版行为参考：[`docs/specs/doc-camera-design.md`](docs/specs/doc-camera-design.md)、[`docs/reference/4419-behavior.md`](docs/reference/4419-behavior.md)。
- 日常构建和测试不需要安装包。CI（`.github/workflows/ci.yml`）在每次推送时只做格式、clippy、测试和 release 编译。

### 发版

安装包只在发版时构建，用的是 [Inno Setup 6](https://jrsoftware.org/isinfo.php)（`winget install JRSoftware.InnoSetup`），脚本在 `packaging/easicam.iss`。

1. 在 `Cargo.toml` 中更新版本号，并提交。
2. 本地出包：运行 `.\scripts\release.ps1`。它依次检查工作区是否干净、格式、clippy 和测试，然后编译 release 版，生成 `dist\EasiCam-Setup-<版本>.exe`，并打印 SHA-256。
3. 推送标签 `v<版本>` 后，`.github/workflows/release.yml` 会在 CI 上做同样的事，并把安装包发布为 GitHub Release（预发布）。

## 验收状态

自动化测试和本地模拟的白板接收端，只能验证软件逻辑；SC06 实机上的结果需要另行记录。实机验收应覆盖：首次启动与再次唤起、直播与拍照方向、关闭窗口后的常驻行为、新旧版摄像头交接、照片保留、当日异常恢复、向真实希沃白板发送照片，以及在 SC06 画面中自动扫描真实纸张（纸张识别的算法测试只用合成画面）。
