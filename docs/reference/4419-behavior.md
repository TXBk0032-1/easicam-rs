# EasiCamera 4419 行为核对记录

日期：2026-11-08。用于细化产品规格，随规格保留，不进行 Git 提交。

## 1. 来源

原始目录：`C:/Users/Administrator/Desktop/a/seewofast/EasiCameraSetup_extracted/EasiCamera_2.1.0.4419/Main`。

- `EasiCamera.exe` 文件版本：2.1.0.4419。
- API、Business、UI DLL 的文件版本均为 2.1.0.0，以所在安装包与内容哈希识别构建。
- 反编译工具：ilspycmd 8.2.0.7535。
- 本次输出：`work/reference-4419/api`、`business`、`ui`。

| 文件 | SHA256 |
|---|---|
| EasiCamera.Api.dll | 6BCAB47A18487EE80F82296C3C620F388E181A0C328B662853B07E36C7D039BB |
| EasiCamera.Business.dll | 37F77A24083BD3C27EB20E8828125FB905B3D3C7DBC175D6A8FBD0B497561BB6 |
| EasiCamera.UI.dll | C80FD035926EA74A5362CC4748A66902E39DEF5784F46FA96B27928C2E0B06F4 |

以下为程序集静态逻辑；触控手感、设备响应和耗时在实际大屏上验收。

## 2. 界面与工具

### 工具条

`UI`：`MoveDisplayModeToolBarItem`、`AnnotateDisplayModeToolBarItem`、`EraserDisplayModeToolBarItem`、`UndoDisplayToolBarItem`、`TakePhotoDisplayToolBarItem`、`TimeLapsePhotoDisplayToolBarItem`、`LightDisplayToolBarItem`、`PictureSettingDisplayToolBarItem`、`SettingDisplayToolBarItem`、`ShowSidebarDisplayToolBarItem`。

排序值分别为 41、51、61、71、91、92、121、131、132、141。`API.DisplayToolBarItemViewModel` 根据功能模块、分组、宽度和当前状态生成实际工具列表。

### 画面调整与设备设置

- `UI.ImageMenu`：左右旋转、适应画面、缩放、自动／手动亮度、图像／文字／动态模式、锁定、水平镜像。
- `UI.SystemSettingMenu`：摄像头、分辨率、画质、帧率偏好、降噪和对焦相关项；降噪不支持时禁用。
- `UI.SettingDisplayToolBarItem`：有无线摄像头时打开 `CameraSettingWindow`，否则显示 `SystemSettingMenu` 弹层。
- `UI.PenSettingMenu`：打开时读取当前颜色和粗细；修改颜色或粗细后切到笔模式。
- `UI.EraserSelectContentPopup.Tracker_DragCompleted`：滑动值大于 0.8 清屏，切回笔并关闭弹层。
- `Business` 的清屏命令将笔迹移除操作插入撤销栈。

### 缩放和笔宽

- `API.BoardApi.TrySetPenThickness`：实际图像笔宽 = 选定笔宽 / 当前画布缩放。
- `Business.NormalPictureOperateController`：可放大条件小于 16 倍，可缩小条件大于 0.1 倍；按钮采用 `ReservedValues.ZoomStep`。
- `API.ReservedValues`：`ZoomStep = 1.14`，默认笔宽 3，默认笔色 RGB(255,16,0)。

## 3. 拍照与图库

- `UI.CountDownSelectDialog`：5 秒和 10 秒选项；切换摄像头时关闭弹框。
- 倒计时开始时隐藏工具条和当前笔迹，暂存原工具模式，进入倒计时拍照操作，适应画面并隐藏侧栏。
- `Business.ImageService.CaptureImage`：500 ms 拍照间隔门限，获取当前快照后保存；默认本地摄像头为 JPG，无线摄像头另走 PNG 分支。
- 普通本地快照使用 `CurrentSnap.Clone()`，调用 `ImageHelper.SaveBitmapSourceAsJpg(bitmapSource, ImageHelper.ImageRotateFlipType, path)`。
- `API.ImageHelper.ImageRotateFlipType` 根据直播画布旋转角度和水平翻转状态返回保存变换。因此原稿“与原版一致，不应用旋转”的描述应修正。
- `Business` 拍照命令也检查 `IsCameraCaptureImageByTrigger`、是否有有效帧及 `CanCaptureStillImage`，支持时走硬件抓拍。
- 原版存在机型专用的校正拍照分支；第一版的梯形校正功能已排除。
- `Business.ImageService.CopyImage` 将导入文件复制到管理目录，生成带时间和 GUID 的新名字。
- `API.ImageHelper.DeleteImage` 删除管理的原图和缩略图文件。
- `Business.ImageService.SaveImage` 提供 PNG 保存对话框；`SaveImages` 提供多图保存至文件夹。

## 4. 分辨率与持久设置

- `API` 中的 `GetCurrentInitResolution`：相同摄像头且上次分辨率仍可用时恢复；存在国产芯片专用分支；否则从可用列表中选择预设分辨率，最后回退列表首项。
- `GetSpecifiedResolutions`：获取真实设备格式，匹配预设档位和最高档位，去重、筛选并处理特殊机型；配置 `ShowAllResolutions` 可显示全部格式。
- `ReservedValues.Resolutions` 包含 4208×3120、3840×2160、3264×2448、2592×1944、1920×1080。
- `ConfigData` 默认 `PreferHighFrameRate = true`，保存上次设备、最终分辨率与画面旋转等参数。
- `ReservedValues.DefaultFrameRate = 20` 只是共享常量，不能据此将所有设备设置为固定 20 fps；还需追踪控制器及设备能力。

## 5. SC06 与 HID

- `API.CameraExtension.IsSc06Device`：VID 8183（0x1FF7），PID 3921（0x0F51）或 3981（0x0F8D）。
- `API.Sc06CameraController.SwitchToTextMode`：调用基类后关闭自动亮度，设亮度 20、对比度 76。
- `API.Sc06KCameraController.SwitchToTextMode`：设亮度 90、对比度 80，不能混用两种参数。
- 动态模式：灯未开时请求开灯，再调用基类模式切换。
- `Business.CommonHidComponent` 包含实体键拍照、逆时针旋转、最小化／恢复、缩小、放大，并进行按键防重复处理。
- `CommonHidComponent.Release` 取消 HID 报告订阅、释放设备；释放链路调用关灯。
- `API.CommonCommandSet` 包含灯状态查询与设置命令：查询 `AA BB CC 02`，开灯 `AA BB CC 02 02 02 00 01`，关灯 `AA BB CC 02 02 02 00 00 00`。发送前还需按 HID 通信层补齐实际报告封装。
- `Business` 灯控制命令对支持三级灯的设备处理档位循环，普通设备处理开／关。

## 6. 接下来应追踪的细节

- SC06 家族控制器选择与实际设备变体映射。
- MF 新采集路径下如何提供与原版相同的设备参数和拍照结果。
- HID 报告 ID、长度、收发封装及状态反馈解析。
- 原版触控模式、橡皮细节、照片列表状态和图标文案。
- 仅对用户确认属于第一版的联动功能继续下钻。

## 7. 发送到希沃白板

用户确认第一版外围联动仅保留发送到希沃白板。

- `UI.InsertToEnDisplayToolBarItem`：图库侧栏入口，排序值 211；点击后将侧栏切换至 `SidebarStatus.InsertToEn`。在普通功能模块中，画布页数大于 1 时启用该入口。
- `Business` 的图库发送命令：取 `ImagesViewModel.Images` 中选中的项目，先调用 `CommandHelper.CanInsertIntoEasiNote()`，可用时将 `OriginalImagePath` 列表传给 `EC.Communication.SendImageToEasinote`。
- `Business` 中还有直播拍照后发送的异步链路：先检查接收能力，调用 `CaptureImage()`，成功得到照片路径后发送；返回 `Success` 或 `CmdSuccess` 时报告成功。
- `API.ICommunication` 定义发送照片列表及激活白板等通信接口。接收协议的具体封装在后续实现计划前继续追踪。

## 8. 守护进程 EasiCameraGuardian

来源：`Main\EasiCameraGuardian.exe`（WinForms，隐藏窗口，互斥量 `EasiCameraGuardian` 保证单实例）。安装后由 `HKLM\Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Run` 开机自启。日志在 `%APPDATA%\Seewo\ECGuardian\Log`。

- 不打开摄像头视频，只打开各型号希沃展台的 HID 接口（VID 0x1FF7；SC06 为 PID 0x0F51、0x0F8D），读按键报告，并通过 Remoting 把 Key1–Key5、灯状态转发给原版。
- 以下三种情况调用 `StartEasiCamera`：
  - 实体键 Key3（报告 `BB CC 01 03`，即我们映射的“最小化／恢复”键）；
  - 希沃白板等程序经 `CommunicationManager.ProjectionKeyPressed` 发来的“展台”请求；
  - SC13 镜头盖打开（镜头盖关闭时 `StopEasiCamera` 关闭原版窗口）。
- `StartEasiCamera`：只在 `EasiCamera` 进程不存在（或是上次被它关掉的那个进程）时，启动同目录的 `EasiCamera.exe -call_from_background 1`，并向各型号发送 `SetTouchLedFlash`（`AA BB CC 03 02 01 00 02`）；500 ms 内不重复触发。
- 原版退出后恢复监听白板请求。

### 与本程序的冲突（待定）

我们的程序常驻时，原版进程不存在，守护进程仍在运行：

- 按展台 Key3：我们显示或最小化／恢复窗口，同时守护进程拉起原版，两者争用摄像头——原版报设备占用，或抢走我们的画面。
- 在希沃白板点“展台”：打开的是原版，而不是我们。
- 拉起原版时发送的触控指示灯闪烁命令，也会作用在我们正在控制的设备上。

处理方式取决于以哪个程序为主，尚未决定：

- **以本程序为主**：停用守护进程自启（改的是用户机器的启动项，须由用户决定），白板的“展台”请求改由本程序响应；原版可手动打开，本程序发现原版进程后自动释放摄像头。
- **以原版为主**：保留守护进程，本程序不再响应 Key3，并在发现原版进程时自动释放摄像头。
