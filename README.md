<div align="center">

# <img src="assets/icon/icon-64.png" width="36" height="36" alt=""> EasiCam

**一款为教室大屏设计的视频展台软件**

把作业放到镜头下，放大细节、圈画重点，再把几份解法放在同一屏上讲。

[![正式版](https://img.shields.io/github/v/release/TXBk0032-1/easicam-rs?style=flat-square&label=正式版&color=2da44e)](https://github.com/TXBk0032-1/easicam-rs/releases/latest)
[![Windows CI](https://img.shields.io/github/actions/workflow/status/TXBk0032-1/easicam-rs/ci.yml?branch=main&style=flat-square&label=Windows%20CI)](https://github.com/TXBk0032-1/easicam-rs/actions/workflows/ci.yml)
[![下载量](https://img.shields.io/github/downloads/TXBk0032-1/easicam-rs/total?style=flat-square&label=下载量)](https://github.com/TXBk0032-1/easicam-rs/releases)

**[下载正式版](https://github.com/TXBk0032-1/easicam-rs/releases/latest) · [使用指南](docs/guide.md) · [设备兼容性](docs/reference/presenter-compatibility.md) · [反馈问题](https://github.com/TXBk0032-1/easicam-rs/issues)**

![EasiCam 主界面，实时展示纸面内容并在画面上批注](docs/images/live.png)

</div>

EasiCam 用 Rust 重新实现了希沃展台 4419 的常用功能，保留了熟悉的底部工具栏和右侧相册。除了展示摄像头画面，你还可以打开图片、视频和 PDF 课件，或从希沃白板 5 进入展台，把讲解需要的画面发回白板。

## 下载与安装

Windows 正式版支持 **Windows 10 / 11 x64**。在[最新版本的附件列表](https://github.com/TXBk0032-1/easicam-rs/releases/latest)中，按使用场景选择一个文件即可。

| 使用场景 | 下载文件 | 如何使用 |
| --- | --- | --- |
| 固定在教室电脑上使用 | `EasiCam-Setup-*.exe` | 双击安装包，在首页确认安装位置和快捷方式，点击「立即安装」。需要白板联动时，勾选「从希沃白板 5 的『展台』打开 EasiCam」。 |
| 放在 U 盘里随身带走 | `EasiCam-Portable-*-x64.zip` | 完整解压，双击 `easicam.exe`。设置和日志保存在同目录的 `Data` 中。 |

默认安装给所有用户，需要管理员权限。仅为自己安装可在命令行加上 `/CURRENTUSER`，此时不提供全机白板联动。

**升级安装版**时直接运行新版安装程序。展台窗口仍打开或已最小化时，安装程序会暂停。请先保存批注，等拍摄或导入完成后关闭窗口，再点击「重试」。如果提示旧版仍在运行，请在展台左下角菜单中点击「退出」。

**升级便携版**时，先运行 `quit.cmd` 退出后台进程，再替换程序文件，保留原来的 `Data` 目录。

使用银河麒麟或统信 UOS 的教室可试用 [Linux 大屏实验版](docs/linux-testing.md)。

## 在课堂上怎么用

### 展示作业，随手批注

把试卷放到展台下，放大要讲的题目。需要换一张纸时，先锁定画面，屏幕上的内容就会停在当前这一页。

| 画笔与橡皮 | 画面调节 |
| --- | --- |
| ![批注工具的颜色和笔宽选项](docs/images/pen.png) | ![旋转、亮度和画面模式](docs/images/adjust.png) |
| 从 12 种颜色和 3 档笔宽中选择。支持压感和多指书写，长按「撤销」可以清屏。 | 纸张放反了可以旋转画面。纸面明暗不均时，可在「设置 → 拍摄选项」中试用图像增强。 |

### 把不同解法放在一起

依次拍下几份作业，打开「对比教学」，就能把照片和镜头下的实物放在一起。最多可同时展示四格，每格都能单独批注。拖动画面可以交换位置，也可以临时放大其中一格。

![对比教学，分格展示不同作业](docs/images/compare.png)

### 在相册里找回一节课的照片

按日期打开「展台相册」，再选择「上午 9:15」这样的拍摄时间。相邻两次拍摄间隔满 10 分钟，就会分到下一组。分组只改变浏览方式，照片仍保存在原来的日期目录里。

长按缩略图可以放大预览。跨组挑选照片时，返回上一级仍会保留勾选。支持自动扫描的机型还可以连续扫描多张纸，纸张放稳后，展台会自动识别四角、校正透视并存入相册。

### 讲解 PDF，播放视频

点击右侧相册底部的 **＋**，可以一次选中多份材料。

| PDF 课件 | 视频演示 |
| --- | --- |
| ![展开的 PDF 课件和光的折射示例](docs/images/pdf.png) | ![播放匀速圆周运动演示视频](docs/images/video.png) |
| 点击叠放的封面展开课件，选中一页就能放大、批注。点击任一页下方的「收起」，当前讲解的页面会留在屏幕上。 | 点击画面中央的播放按钮开始演示。拖动进度条回看关键步骤，也可以暂停画面，边画边讲。 |

### 从希沃白板 5 打开

安装时启用白板入口后，在白板授课界面点击「展台」。可以直接抓拍镜头下的内容，也可以在相册选中照片，点击「发送白板」插入课件。

[配置白板入口与切换原版展台 →](docs/guide.md#从希沃白板-5-打开展台)

## 常见问题

<details>
<summary>照片保存在哪里？会自动删除吗？</summary>

默认优先使用可写的固定 D 盘上的 `展台照片` 文件夹，其次是用户「图片」目录下的 `展台照片`，最后是程序数据目录下的 `photos`。可以在设置中修改保存位置。默认保留 180 天，需要长期保存时可以关闭自动清理。

</details>

<details>
<summary>为什么关掉窗口后，程序还在运行？</summary>

关闭窗口后，EasiCam 会留在后台，方便下次快速打开。需要完全退出时，在左下角菜单中点击「退出」。便携版也可以运行 `quit.cmd`。

</details>

<details>
<summary>展台画面模糊，或者没有出现扫描按钮，怎么办？</summary>

先在「设置 → 摄像头」里确认选中了正确的设备，再检查对焦模式。自动扫描、补光灯和独立高清拍照等功能取决于具体机型。可查阅[机型支持表](docs/reference/presenter-compatibility.md)和[拍摄设置](docs/guide.md#摄像头与拍摄)。

</details>

## 反馈与开发

遇到问题时，欢迎[提交 Issue](https://github.com/TXBk0032-1/easicam-rs/issues/new)。请写明软件版本、系统版本、展台型号和复现步骤。若遇到崩溃或卡顿，可按[日志与诊断](docs/guide.md#日志与诊断)收集日志，提交前请检查个人信息。

[开发指南](docs/development.md) · [更新记录](https://github.com/TXBk0032-1/easicam-rs/releases) · [Linux 测试指南](docs/linux-testing.md)
