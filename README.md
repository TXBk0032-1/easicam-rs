# EasiCam Rust

> [!WARNING]
> **本项目具有一定稳定性，目前仍处于 Alpha 阶段。功能和界面可能变化，运行中仍可能出现卡顿、崩溃或数据丢失。**
> 请不要把它作为课堂上唯一的展台软件；正式使用前请先在自己的设备上充分试用，并保留原版希沃展台软件以便随时切换（见下文 [与原版切换](#与原版切换)）。遇到问题时，附上 [诊断日志](#日志与诊断) 反馈会很有帮助。

面向 Windows 的视频展台软件，用 Rust 重写希沃展台（EasiCamera 4419）的日常功能：常驻进程管理摄像头，原生窗口提供直播、批注、拍照、照片浏览、对比教学和发送白板。界面与操作沿用原版习惯。

![实时画面与批注](docs/images/live.png)

## 功能一览

| | |
| --- | --- |
| ![批注色板](docs/images/pen.png) | ![画面调节](docs/images/adjust.png) |
| **批注**：12 色色板、三档笔宽，支持压感、多指书写和笔尖预测，笔画由细起笔；橡皮按触点大小擦除，长按撤销可清屏。 | **画面调节**：旋转、缩放、自动／手动亮度、图像／文本／动态情景模式、画面锁定与镜像；按设备能力设置曝光、对焦和防频闪。 |
| ![相册侧栏](docs/images/photos.png) | ![对比教学](docs/images/compare.png) |
| **拍照与相册**：拍照、倒计时拍照、导入图片和视频（可多选），侧栏浏览照片，视频页可播放、拖动进度、调音量，照片按日期保存并定期清理。 | **对比教学**：实时画面与照片最多四格同屏，可拖动交换位置、单格临时全屏，每格独立批注。 |

其他：
- **Windows 设置窗口**：可调整摄像头、拍摄选项、显示、笔迹、笔尖预测和文件管理。对焦支持自动、手动及设备范围内的数值调节，界面显示驱动读回的当前焦点。
- **笔压强度**：在「设置 → 显示与笔迹」调整，0% 等宽，100% 使用完整压感。应用后影响新笔画。
- **笔尖预测**默认使用「自适应」。在 Windows「设置 → 笔尖预测」可切回「固定」（向前预测 12 毫秒，最多 12 DIP）或「关闭」。预测只临时显示，抬笔后保留实际书写轨迹。
  - 自适应模式参考最近最多 36 毫秒的采样。快速直线默认最多延伸 18 DIP，减速或转弯时会缩短。突然停笔前可能短暂超出落点。
  - 四项权重范围为 0%–200%，100% 为默认值，0% 忽略该项。快写跟不上可调高「速度」，突然停笔时拖尾可调低「速度」。减速时冲得太远可调高「加速度」，转弯时外扩可调高「转弯速度」，连续反向转弯时甩尾可调高「转弯加速度」。
  - 修改参数或点击「恢复默认」后，点击「应用」生效并保存。切换到固定或关闭模式时保留自适应权重。
- **软件对焦（实验性）**：在「设置 → 摄像头」启用，默认关闭。将有细字的纸平放在常用高度，调清文字后切到手动并点击「保存桌面焦点」。摄像头下次打开时会恢复该值。轻微偏焦时，程序等待画面稳定，沿清晰度提高的方向逐步试探，首步无改善则换方向，最多试探 6 个位置并回到测得的最佳位置。稳定画面连续 3 次出现明显轮廓而细节严重模糊时，直接切到设备自动对焦。空白画面不触发。手动调整会停止本轮搜索，自动切换不会改写桌面标定值。
- **常驻与秒开**：关闭窗口后进程常驻，再次打开直接唤起；不缓存上一节课的画面。
- **希沃 USB 展台**支持自动识别 11 个型号的 16 组视频 ID，按机型启用补光灯、实体按键、文本预设和扫描。SC08 仅接入 USB。各型号仍待实机验证，详见[能力表与验收步骤](docs/reference/presenter-compatibility.md)。
- **设置 → 拍摄选项**可选 JPEG 质量 75、90、95（默认）、100。数值越高通常文件越大，100 仍是有损编码。Windows 自动降噪默认开启，静止区域使用时域降噪，独立高清照片按色差保护笔迹。对焦、标定和扫描分析均使用原始画面。
- **Windows 拍照对焦**在普通快门、机身按键、倒计时和白板拍照时生效。试探结束后等待镜头稳定，再从连续三帧中择优。判定严重失焦或持续运动时最多等待 6 秒，超时提示重拍。独立引脚在此后触发，5 秒超时后使用已稳定的预览备份。冻结画面按当前帧保存。
- **Windows 独立高清拍照（实验性）**支持 SC07、SC07E、SC07F、SC08 USB 的独立静态引脚。SC07E 和 SC07F 升级后请重新用 A4 纸校正一次，等到提示「已分别校正预览和高清照片」再拿走纸张。SC06、锁定画面及不支持独立抓拍的设备继续取预览帧。详见[高清拍照验收单](docs/still-testing.md)。
- **桌面梯形校正（实验性）**适用于 SC07E、SC07F 和 SC13。固定镜头，平放整张白色 A4 纸，四边留空，至少占画面的 15%。在「设置 → 摄像头」下方点击「用 A4 纸校正」，保持静止直至提示成功。按设备和采集分辨率独立保存，点「恢复原画」可撤销。
- **异常恢复**：意外退出后，当天再次打开可恢复上次的批注与布局。
- **发送白板**：Windows 的白板启动模式下可以发送当前画面或选中的照片。
- **自动扫描**：工具条“自动扫描”（支持扫描的机型显示）选择彩色模式或文本模式后，把纸张平放在画面中；纸张静止即自动找出四角、透视矫正并去阴影增强，结果存入相册，随后倒计时扫描下一张，直到“退出扫描”。识别与矫正全部在本机完成。

## Linux 大屏实验版

银河麒麟桌面 V10（x86_64）和统信 UOS V20（ARM64）的试用包提供展台预览、触控批注、对比教学、相册与视频、自动扫描、设备控制、白板发送及常驻恢复。展台控制、触控手感和白板接收仍待目标系统真机验证。下载、安装和反馈方法见 [Linux 大屏实验版测试](docs/linux-testing.md)。

## 安装

**Windows x64 便携版**可从[发布页](https://github.com/TXBk0032-1/easicam-rs/releases)下载 `EasiCam-Portable-<版本>-x64.zip`，也可从 [Windows CI](https://github.com/TXBk0032-1/easicam-rs/actions/workflows/ci.yml) 的构建结果下载 `EasiCam-Portable-Windows-x64`。完整解压，退出已有常驻进程后打开 `easicam.exe`。程序核对 EXE 所在目录和系统安装记录，解压版在同目录的 `Data` 保存设置和日志。照片与导入的视频共用照片目录，旧版已有的 `Data/photos` 继续保留。运行 `quit.cmd` 彻底退出。便携版不会注册白板入口。移动目录后，随包照片的路径会更新，旧外部照片仅移除登记。

Windows 安装包面向可运行 x64 应用的 Windows 10 和 Windows 11。从 [发布页](https://github.com/TXBk0032-1/easicam-rs/releases) 下载 `EasiCam-Setup-<版本>.exe` 运行即可。默认为所有用户安装到 `Program Files\EasiCam`，需要管理员权限；也可在命令行加 `/CURRENTUSER`，只为当前用户安装。安装时可选择创建桌面快捷方式和登录时在后台启动。

发布版把 C/C++ 运行库链接到程序中。摄像头和视频播放使用 Windows 自带的 Media Foundation。Windows N 版如果缺少相关组件，请在“设置”的“可选功能”中安装 Media Feature Pack，重启后重新运行安装程序。

升级时沿用原有安装范围，直接运行新版安装包。安装程序会请求常驻进程退出，并按此次选择更新桌面快捷方式和自启项。卸载会保留设置、日志和照片（位置见 [照片、设置与恢复](#照片设置与恢复)）。有管理员权限时，卸载程序可在重启后删除仍被进程占用的 EXE。安装包暂未签名，Windows 可能提示“未知发布者”。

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
| `easicam.exe --debug` / `easicam.exe show --debug` | 显示窗口并开启本次直播的性能统计 |
| `easicam.exe -from en5` | 希沃白板 5 的实际启动参数，兼容 `en3` 和 `en3C` 来源标记 |
| `easicam.exe show-from-whiteboard` | 测试白板启动模式，显示相册侧栏的「发送白板」 |
| `easicam.exe resident` | 直接运行常驻进程，供启动器或诊断使用 |
| `easicam.exe status` | 查询常驻进程是否响应 |
| `easicam.exe release` | 请求释放摄像头，供旧版展台接管 |
| `easicam.exe quit` | 请求退出常驻进程 |

## 从希沃白板 5 打开展台

1. 选择 **为所有用户安装**，勾选 **让希沃白板 5 的「展台」打开 EasiCam**。此选项首次安装默认关闭，影响整台电脑。`/CURRENTUSER` 安装不修改白板入口。
2. 退出正在运行的原版 `EasiCamera.exe`，连接摄像头，重启白板并进入授课。点击「展台」，打开相册侧栏。即使 EasiCam 已常驻或已有窗口，也会切到白板模式并保留当前会话。
3. 直播时点「发送白板」抓拍，或选中照片发送原图。白板服务确认后，展台请求激活白板并最小化。拒收或超时时保留展台窗口，原照片仍可重试，未确认的抓拍不会加入相册。服务确认只表示已接受转发，实际插入结果请在课件中核对。
4. 从桌面重新打开恢复普通模式，隐藏「发送白板」。重新运行安装包取消勾选或卸载，可恢复原来的入口。若其他软件已改写入口，卸载会保留它的新设置。

白板 5.2.4.12240 会优先通知正在运行的原版展台。安装程序不关闭原版进程，也不改动原版守护程序的自启。若点击后仍出现原版，先完整退出原版，再检查 [联动说明与验收步骤](docs/reference/4419-behavior.md#7-发送到希沃白板)。

## 与原版切换

切换到旧版前先执行 `release`。它会等待摄像头采集线程释放设备：退出码为 0 且输出 `released` 表示交接完成，`not running` 表示新版未运行；超时或故障时返回非零退出码。也可以用包装脚本，确认释放后再启动旧版：

```powershell
.\scripts\launch-legacy.ps1 -OldExe 'C:\Program Files\Seewo\EasiCamera.exe'
```

脚本默认调用当前仓库的 `target\release\easicam.exe`，也可通过 `-EasiCamExe` 指定新版路径。只有收到上述两种成功回复才会启动旧版；脚本不会安装自启项或修改快捷方式。

## 照片、设置与恢复

程序以普通用户权限运行。设置、照片登记表和恢复记录优先放在 `%APPDATA%\easicam`；该目录无法写入时，依次改用 `%LOCALAPPDATA%\easicam` 和程序旁的 `easicam-data`，并复制可读取的旧配置和照片记录。

直播自动档优先在 1080p 及以下兼顾流畅度和清晰度。高帧率优先争取 20 fps。自动扫描使用当前采集分辨率。手动选档按设备独立记忆，可选「自动选择」恢复。

默认照片目录依次选择：可写的固定 D 盘 `展台照片`、用户 `Pictures\展台照片`、数据目录内的 `photos`，也可在界面中修改。照片按本地日期分目录保存，导入的图片和视频会生成受管理的副本。视频用 Windows 自带的解码器播放。

照片默认保留 180 天，正常结束会话时每天最多清理一次过期照片。清理只针对程序登记过的照片；更改保存目录后，原有照片仍可浏览和管理。自动清理可在设置中关闭。

异常结束后，当天再次启动时可恢复最后一次保存的工作状态，并显示最近活动时间。正常结束会话会清除恢复记录。恢复记录与照片分开保存。

## 日志与诊断

诊断日志位于 `%APPDATA%\easicam\logs`，记录操作、错误和崩溃信息，包含本地时间和进程号。`current.log` 和 `previous.log` 各最多 5 MiB，总量不超过 10 MiB。反馈问题时请附上这两个文件。

Windows「设置 → 文件管理 → 日志级别」可选「普通」（默认）和「详细」，保存成功后生效，下次启动沿用。详细模式记录摄像头连接与断流、从恢复预览到首帧的耗时、重试次数与间隔、对焦决策与驱动读回值，直播时每 10 秒汇总采集和渲染性能。不记录图像内容，仍按上述大小轮换文件。普通模式下可用 `easicam.exe --debug` 临时开启这些统计，普通唤起或关窗时结束临时统计。

排查擦除卡顿时，在详细模式下连续擦写，查看 `perf` 日志中的 `eraser batch`（每批移动采样的处理耗时）和 `eraser sample to present`（这一帧最早的触屏或笔橡皮采样到 Direct2D 提交画面的耗时，含手掌擦除）。后者不含显示器刷新延迟。两项只汇总耗时，不记录触点坐标。

反复掉线时，开窗状态的重试等待时间从 0.5 秒逐次翻倍，最长 8 秒。单帧后再次断流不会重置退避。连续出帧 5 秒且期间帧间隔均不超过 1 秒，才判定出流稳定。

画面卡顿时，可在接展台的电脑上运行以下脚本，在窗口内选择要测试的分辨率。脚本会自动开启统计并把这段时间的 `perf` 日志写入报告。

```powershell
.\scripts\perf-test.ps1 -Exe .\easicam.exe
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
- 日常构建和测试不需要安装包。Windows CI（`.github/workflows/ci.yml`）在主线推送、PR 和手动触发时执行格式检查、Clippy、测试、打包和白板入口安装测试。

### 发版

安装包只在发版时构建，用的是 [Inno Setup 6.3 或更新版本](https://jrsoftware.org/isinfo.php)（`winget install JRSoftware.InnoSetup`），脚本在 `packaging/easicam.iss`。

1. 在 `Cargo.toml` 中更新版本号，运行 `cargo check` 同步 `Cargo.lock`，一并提交。发布构建使用 `--locked`。
2. 本地出包：运行 `.\scripts\release.ps1`。它依次检查工作区是否干净、格式、clippy 和测试，编译静态链接 CRT 的 x64 发布版。脚本读取 Cargo 报告的 EXE 路径，支持自定义 `CARGO_TARGET_DIR`，生成 `dist\EasiCam-Setup-<版本>.exe` 和 `dist\EasiCam-Portable-<版本>-x64.zip` 并打印 SHA-256。
3. 推送标签 `v<版本>` 后，`.github/workflows/release.yml` 会在 CI 上做同样的事，并把安装包和便携 ZIP 发布为 GitHub Release（预发布）。发布说明优先读取 `docs/releases/<版本>.md`。

#### Windows 7 兼容构建

Windows 7 SP1 x64 可单独交叉构建兼容版，目标系统需要提供 Media Foundation。兼容版在不支持 Direct2D 1.1 的系统上自动回退 GDI 渲染，触控和笔按鼠标输入处理，视频导入与播放改用 Media Foundation SourceReader 与 waveOut 后端。目前已通过交叉链接和 EXE 导入表检查，实机运行待验证。

```powershell
rustup toolchain install nightly --profile minimal --component rust-src
cargo +nightly build --locked --release --bin easicam --target x86_64-win7-windows-msvc --target-dir target/win7-compat -Z build-std -j 1
```

可执行文件在 `target\win7-compat\x86_64-win7-windows-msvc\release\easicam.exe`。

## 验收状态

自动化测试和本地模拟的白板接收端，只能验证软件逻辑；各型号实机上的结果需要另行记录。实机验收应覆盖：首次启动与再次唤起、直播与拍照方向、关闭窗口后的常驻行为、新旧版摄像头交接、照片保留、当日异常恢复、向真实希沃白板发送照片，以及在支持的机型上验证扫描和桌面校正（纸张识别的算法测试只用合成画面）。
