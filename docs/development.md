# EasiCam 开发指南

[返回首页](../README.md) · [使用指南](guide.md)

## 构建与启动

项目使用 **Rust 1.100.0 / Edition 2024**，通过 `rust-toolchain.toml` 固定工具链版本。在 Windows 安装 rustup 和 Visual Studio C++ 构建工具后执行：

```powershell
rustup toolchain install 1.100.0 --profile minimal --component rustfmt --component clippy
cargo build --release
.\target\release\easicam.exe
```

双击 EXE 或无参数启动时显示展台窗口。已有常驻实例时唤起该实例。关闭窗口后程序回到常驻状态，需要彻底退出时使用 `quit`。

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

## 测试与代码检查

```powershell
cargo test
cargo clippy --all-targets
cargo fmt --check
```

- 提交遵循 Conventional Commits，描述用中文，一个提交只做一件事，详见 [CLAUDE.md](../CLAUDE.md)。
- README 截图由离屏渲染测试生成，界面改动后可重新生成到 `docs/images`：

  ```powershell
  cargo test --lib readme_screenshots -- --ignored --nocapture
  ```

- 设计与原版行为参考：[`docs/specs/doc-camera-design.md`](specs/doc-camera-design.md)、[`docs/reference/4419-behavior.md`](reference/4419-behavior.md)。
- 日常构建和测试不需要安装包。Windows CI（`.github/workflows/ci.yml`）在主线推送、PR 和手动触发时执行格式检查、Clippy、测试、打包和白板入口安装测试。
- Windows FFI 检查可在安装了 rustup 的 Linux x86_64 环境运行 `bash scripts/verify-windows-ffi.sh`。脚本校验 Kani 发布包的 SHA-256 后安装匹配的 nightly 工具链，交叉检查 Win7 目标的程序与测试代码。Miri 用两种借用模型检查设备路径解析、异步请求收尾和像素行读取，Kani 验证 BGRA 长度、映射跨度和正负步幅的整数边界。这些检查不调用真实驱动，硬件行为仍需实机验收。

### 发版

安装包只在发版时构建，用的是 [Inno Setup 6.3 或更新版本](https://jrsoftware.org/isinfo.php)（`winget install JRSoftware.InnoSetup`），脚本在 `packaging/easicam.iss`。

1. 在 `Cargo.toml` 中更新版本号，运行 `cargo check` 同步 `Cargo.lock`，一并提交。发布构建使用 `--locked`。
2. 本地出包：运行 `.\scripts\release.ps1`。它依次检查工作区是否干净、格式、clippy 和测试，编译静态链接 CRT 的 x64 发布版。脚本读取 Cargo 报告的 EXE 路径，支持自定义 `CARGO_TARGET_DIR`，生成 `dist\EasiCam-Setup-<版本>.exe` 和 `dist\EasiCam-Portable-<版本>-x64.zip` 并打印 SHA-256。
3. 推送标签 `v<版本>` 后，`.github/workflows/release.yml` 会在 CI 上做同样的事，并把安装包和便携 ZIP 发布到 GitHub Releases。带有 `-alpha`、`-beta` 等预发布后缀的版本标为预发布，其余版本标为正式版。发布说明优先读取 `docs/releases/<版本>.md`。

### Windows 7 兼容构建

Windows 7 SP1 x64 可单独交叉构建兼容版，目标系统需要提供 Media Foundation。兼容版在不支持 Direct2D 1.1 的系统上自动回退 GDI 渲染，触控和笔按鼠标输入处理，视频导入与播放改用 Media Foundation SourceReader 与 waveOut 后端。目前已通过交叉链接和 EXE 导入表检查，实机运行待验证。

```powershell
rustup toolchain install nightly --profile minimal --component rust-src
cargo +nightly build --locked --release --bin easicam --target x86_64-win7-windows-msvc --target-dir target/win7-compat -Z build-std -j 1
```

可执行文件在 `target\win7-compat\x86_64-win7-windows-msvc\release\easicam.exe`。

## 验收状态

自动化测试和本地模拟的白板接收端，只能验证软件逻辑。各型号实机上的结果需要另行记录。实机验收应覆盖：首次启动与再次唤起、直播与拍照方向、关闭窗口后的常驻行为、新旧版摄像头交接、照片保留、当日异常恢复、向真实希沃白板发送照片，以及在支持的机型上验证扫描和桌面校正（纸张识别的算法测试只用合成画面）。
