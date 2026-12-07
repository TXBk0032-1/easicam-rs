# Linux 大屏实验版测试
在大屏的 OPS 电脑桌面安装。测试目标为银河麒麟桌面 V10（amd64）和统信桌面 UOS V20（arm64）。目前提供 USB 展台预览、拍照、手动重连以及无硬件演示。照片使用预览帧，尺寸上限为 1280×720，保存在用户图片目录的 EasiCam 子目录。Windows 的批注、缩放、扫描、白板和常驻控制暂未移植。

## 安装和启动
从 GitHub Actions 的 **Experimental Linux packages** 成功运行中下载对应的 artifact 并解压。仓库是私有的，维护者可以把解压后的 deb 转发给测试者。用 `dpkg --print-architecture` 核对架构，在 deb 所在目录运行：

```sh
sudo apt install ./easicam-experimental_*.deb
easicam diagnose
easicam demo
```

安装时目录中仅放与本机匹配的一个 deb。需要系统仓库提供 GTK3、GStreamer 和 Python GI 依赖。没有安装权限时请由设备管理员安装。启动模拟画面后用手指点“拍照”，检查显示的保存路径和照片。退出后插入希沃 SC06，通过应用菜单启动 EasiCam 或运行 `easicam show`。设备断开后可重新接入并点“重连”。默认只使用项目已识别的 USB 展台，不自动打开教室摄像头。

## 反馈
请附上 `easicam diagnose` 的输出、系统版本、展台型号。分别注明模拟画面、真实展台、拍照、触摸按钮和拔插重连的结果。若展台未被识别，请提供诊断中的 USB 标识；不要提交课堂照片。卸载程序可用 `sudo apt remove easicam-experimental`，已保存的照片保留。
