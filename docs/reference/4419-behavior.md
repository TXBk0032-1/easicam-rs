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

### 触控手势与软笔（2026-11-26）

核对本机安装的 EasiCamera 2.1.0.4419，涉及 `Cvte.Paint.Shell.dll` 和 `Cvte.Paint.Framework.dll`。

- 普通教学的 `NormalModeSwitcher` 在移动模式允许单指操作，在默认笔模式关闭单指画面操作。双指操控由 WPF 发出 `ManipulationStarted`，`ManipulationGestureFilter` 在输入开始后的 100 ms 内允许它接管。此值是手势激活期限，不能直接当作两次触点落下的时间差。橡皮模式关闭画面操控。
- `PenMode` 按输入 ID 保存各自的动态笔迹。默认软笔的短笔画仍会立即显示，抬手后延迟转成正式笔迹，等到该笔开始后至少 300 ms。若这期间切走笔模式，尚未达到期限的临时笔迹会被撤掉。
- `SoftPenDynamicInk` 使用斜椭圆笔尖。`SoftPenStrokeBuilder` 把最新采样的压力压到原值的十分之一，并随新采样到来逐步补粗前八个点。重写版按行进距离实现尖起笔，另对预测延伸段做收尖，以降低采样频率差异对外观的影响。

## 3. 拍照与图库

- `UI.CountDownSelectDialog`：5 秒和 10 秒选项；切换摄像头时关闭弹框。
- 倒计时开始时隐藏工具条和当前笔迹，暂存原工具模式，进入倒计时拍照操作，适应画面并隐藏侧栏。
- `Business.ImageService.CaptureImage`：500 ms 拍照间隔门限，获取当前快照后保存；默认本地摄像头为 JPG，无线摄像头另走 PNG 分支。
- 普通本地快照使用 `CurrentSnap.Clone()`，调用 `ImageHelper.SaveBitmapSourceAsJpg(bitmapSource, ImageHelper.ImageRotateFlipType, path)`。
- `API.ImageHelper.ImageRotateFlipType` 根据直播画布旋转角度和水平翻转状态返回保存变换。因此原稿“与原版一致，不应用旋转”的描述应修正。
- `Business` 拍照命令也检查 `IsCameraCaptureImageByTrigger`、是否有有效帧及 `CanCaptureStillImage`，支持时走硬件抓拍。
- 4419 的 WPFMediaKit 在 VideoCapturePlayer 中查找 PinCategory.Still，通过 IAMStreamConfig 配置，并把该引脚接到独立 SampleGrabber。CaptureStillImage 防止重入，启动超时监视器后调用 IAMVideoControl.SetMode，参数为 8（Trigger）。播放器默认超时 5000 ms。
- TrapezoidCalibrateService 在支持 StillPin 时另外按 GetCaptureCamResolution 标定，照片使用 GEOMETRY_RECTIFY_TABLE_Capture.dat。重写版通过 Windows 系统 DirectShow 双引脚和自有 A4 校正实现，见[展台能力表与校正验收](presenter-compatibility.md)。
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
- `API.ICommunication` 定义发送照片列表及激活白板等通信接口。

### 白板 5 拉起与回送

核对版本为 [希沃白板 5.2.4.12240](https://e.seewo.com/product/EasiNote) 和 [展台 2.1.0.4419](https://e.seewo.com/product/EasiCamera)。以下来自安装包静态核对，课堂设备仍需实测。

- 白板的 `EasiNote.Customs.dll` 提供注册表路径与进程名。`EasiNote.UI.dll` 读取 32 位视图 `HKLM\Software\Seewo\EasiCamera` 下的 `ExePath`，先检查文件存在。直接启动时传 `-from en5`。入口可用性检查还会枚举视频输入设备。可用 `reg query "HKLM\Software\Seewo\EasiCamera" /v ExePath /reg:32` 核对。
- 如果已有名为 `EasiCamera` 的进程，白板改向其主窗口投递消息 32770，参数为 1、0。保留本程序名 `easicam.exe`，由启动器通过已有管道唤起常驻实例。不要把程序改名为 `EasiCamera.exe`。守护进程的 `-call_from_background 1` 单独使用时按普通启动处理。
- 原版 `ArgumentEngine` 和 `InstanceType` 定义了 `en5`、`en3`、`en3C`、`default`。本项目仅确认了白板 5 的入口查找方式，识别旧版参数不代表旧版接收协议已验证。
- 本机 3123 服务收到带 `EasiCamera` 标记的插图请求（65），响应（20）的首项为字符串 `1` 时表示接受转发。白板业务层的 `MediaLinkCommand.InsertPictureCallback` 再检查文件并调用 `CameraSnapshotsHelper.SnapShotToSlide`。激活请求（31）使用空参数对象序列化结果 `null`，激活失败不撤销已确认的照片。
- 实机验收请覆盖冷启动、窗口已打开且已有笔迹、最小化后再拉起、直播与相册各发送一次、退出白板后发送失败、桌面重新打开、卸载还原。记录白板版本、是否成功插入及是否回到原课件。

## 8. 守护进程 EasiCameraGuardian

来源：`Main\EasiCameraGuardian.exe`（WinForms，隐藏窗口，互斥量 `EasiCameraGuardian` 保证单实例）。安装后由 `HKLM\Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Run` 开机自启。日志在 `%APPDATA%\Seewo\ECGuardian\Log`。

- 不打开摄像头视频，只打开各型号希沃展台的 HID 接口（VID 0x1FF7；SC06 为 PID 0x0F51、0x0F8D），读按键报告，并通过 Remoting 把 Key1–Key5、灯状态转发给原版。
- 以下三种情况调用 `StartEasiCamera`：
  - 实体键 Key3（报告 `BB CC 01 03`，即我们映射的“最小化／恢复”键）；
  - `CommunicationManager.ProjectionKeyPressed` 上报的投影键事件（白板 5 的工具栏入口另见第 7 节）；
  - SC13 镜头盖打开（镜头盖关闭时 `StopEasiCamera` 关闭原版窗口）。
- `StartEasiCamera`：只在 `EasiCamera` 进程不存在（或是上次被它关掉的那个进程）时，启动同目录的 `EasiCamera.exe -call_from_background 1`，并向各型号发送 `SetTouchLedFlash`（`AA BB CC 03 02 01 00 02`）；500 ms 内不重复触发。
- 原版退出后恢复监听投影键事件。

### 与本程序的冲突（待定）

我们的程序常驻时，原版进程不存在，守护进程仍在运行：

- 按展台 Key3：我们显示或最小化／恢复窗口，同时守护进程拉起原版，两者争用摄像头——原版报设备占用，或抢走我们的画面。
- 未关联白板入口时，点击“展台”仍会启动原版。
- 拉起原版时发送的触控指示灯闪烁命令，也会作用在我们正在控制的设备上。

处理方式取决于以哪个程序为主，尚未决定：

- **以本程序为主**：停用守护进程自启（改的是用户机器的启动项，须由用户决定），白板的“展台”请求改由本程序响应；原版可手动打开，本程序发现原版进程后自动释放摄像头。
- **以原版为主**：保留守护进程，本程序不再响应 Key3，并在发现原版进程时自动释放摄像头。

## 9. 导入视频与播放

来源：`EasiCamera.UI.dll`（`ImportExplorer`、`FileFilterExtension`、`MediaEditor`、`MainWindow`、`ContrastViewControl`、`SlideManagerView`）、`EasiCamera.Business.dll`（`SlideHelper.InsertVideoSlide`、`CreateSlideItem`）、`EasiCamera.Control.dll`（`Video`）、`EasiCamera.Util.dll`（`FileUtil`）、`Cvte.MediaUtility.exe`（`MediaUtil`、`VideoCaptureByD3D`）、`Cvte.EasiUI.dll`（`TimeFormatConverter`）。BAML 用 `work/ui-reference/decompile-baml.ps1` 反编译到 `work/reference-4419/video-xaml/`；程序集反编译在 `work/reference-4419/control-project`、`ui-project`、`cvte-windows-media`、`cvte-mediautility`。`MfxPlayer.dll`/`MfxPlayerNative.dll` 只用于无线展台的 RTSP 画面，与导入视频无关。

### 入口与格式

- 入口与导入图片相同：侧栏的导入框打开 `ImportExplorer`，标题“选择文件导入”（`Lang.EasiExplorer.ImportTitle`），多选，右上“类型：”下拉框依次为 图片／视频／全部，默认“全部”。
- `FileFilterExtension.VideoFilter = *.rm;*.rmvb;*.wmv;*.avi;*.mp4;*.3gp;*.mkv;*.flv`；“全部”还含音频扩展名，但 `ImportExplorer.InsertImages` 只处理 `FileUtil.ImageType`（png、bmp、jpg、jpeg）与 `FileUtil.VideoType`（同上 8 种），选中的音频被忽略。
- 选中的文件按顺序处理：图片复制进照片目录（`CopyImage`）再插入；视频调用 `SlideHelper.InsertVideoSlide(原路径)`，**不复制**，直接引用用户的原文件。
- 解码走 DirectShow：`Cvte.Windows.Media.Controls.MediaUriElement`，随安装包带 LAV Filters（`codecs/`）与 ffdshow，因此上述 8 种都能放。

### 侧栏与缩略图

- 每个视频是一页 `TransformSlide`，与照片一起排在侧栏列表里，序号照常编号（“视频”字样 `Lang.Sidebar.VideoTag` 只用于对比模式列表中的直播项）。
- 缩略图：`Video.InitializeVideoThumbnail` 在后台启动 `Cvte.MediaUtility.exe` 取第 2 秒的帧，存为临时 JPG；视频不足 2 秒时取 min(1 秒, 时长)。取到后才把它登记进图库（`ImageOriginalSource.Video`，原图路径为视频文件）。
- `SlideManagerView` 视频项在缩略图底部叠一条时长：高度为缩略图高的 1/5（FHD 30），黑底，整条不透明度 0.4，白字右对齐，FHD 字号 16、右边距 8（窄屏 21/12/5.6，HD 26/14/7，UHD 48/24/13）。
- 时长格式 `TimeFormatConverter`：小时数为 0 时 `mm:ss`，否则 `hh:mm:ss`。

### 画面与播放

- `Video` 元素 1280×720、黑底，内含缩略图（Stretch=Fill）、播放器和居中的播放按钮：64×64 的 `Image.PlayVideo`（白色 80% 三角，无底圆），不随画布缩放。未播放时显示。
- 状态 `PlayState`：Close、Stop、Play、Pause。初始 Stop，显示缩略图；默认音量 0.5。
- 播放：从当前位置播放并显示播放器；暂停：停在当前帧；播放到结尾（MediaEnded）：Stop，回到开头并重新显示缩略图和播放按钮。
- 离开这一页（切到别的照片、返回直播）时元素卸载，`Unloaded` 调 `Stop`：再回来从头开始。
- 打开失败（MediaFailed）：提示“文件 {0} 已损坏，导入失败”（`Lang.FileExplorer.ImportVideoFailed`），删除这一页；原版还会尝试删除该视频文件。
- 视频页与照片页一样可批注、撤销、清屏、旋转、缩放；拍照、倒计时拍照照常提示返回直播。

### 播放控制条 MediaEditor

- 主窗口里位于画面区底部、工具栏正上方，水平居中，770×48，圆角 24，底色 #CC333333，1 px 边框 #14FFFFFF，左右内边距 6。
- 从左到右：播放/暂停切换钮 48×48（`Geometry.Media.Play`／`Geometry.Media.Pause`，#CCFFFFFF）；时间“当前 / 总长”字号 20 白色，当前时间四舍五入到秒（毫秒 > 500 且下一秒未超过总长时进一）；进度条（左右边距 12/10，轨道高 8、圆角 4，已播放部分 #3BAAF0，其余 #FFD3D3D3，拖块 24×24 白色圆、#7A7A7A 描边，可点到即跳）；音量钮 48×48（`Geometry.Media.Volume`）。
- 音量钮是切换钮：按下后在控制条右上方弹出气泡（右边距 4，顶部在控制条上方 68），气泡图形 146×57（白 0.2 外框、#333333 0.8 填充，下方尖角指向音量钮），拉伸到音量条加边距 9 12 9 21 的大小（134×57）；内有 116 宽的音量条，范围 0–1。音量条用的是与进度条相同的 `Style.MediaTimeSpanSlider`（轨道高 8、拖块 24）；资源里另有轨道高 6、拖块 22 的 `Style.VolumeSlider`，但没有用上。
- 显示规则：切到含视频的页时显示；进入播放 2 秒后自动隐藏（之后不再自动隐藏）；暂停、停止时重新显示。移动模式下按下视频画面（不在控制条和播放按钮上）切换控制条显隐；未播放时播放按钮随之显隐。
- 拖动进度：开始拖动时若在播放先暂停，拖动中随手指定位并显示该帧，松开后定位，原来在播放则继续播放。停止状态下拖动只改位置，按播放从该处开始。
- 进度条与时间由 1 秒一次的定时器刷新（时长不足 1 秒时 100 ms）。

### 对比教学

- 含视频的页可以加入对比格；每格有自己的控制条（格内左下，边距 78 18 18 18）与居中播放按钮。
- 格内控制条初始隐藏，按下选中格切换显隐；格内播放按钮仅在格被选中、控制条可见且未在播放时显示。

### 其他

- 保存（导出）：复制视频原文件，不另存批注图。
- 发送到希沃白板：与照片一样把原文件路径作为 InsertPicture 消息发出（原版未区分视频）。
## 10. 自动扫描（纸张识别与透视矫正）

日期：2026-11-23。新增反编译输出：`work/reference-4419/util`（EasiCamera.Util）、`hexin-remoting`、`imagerectification`、`documentperception`、`ui-project`（UI 按类拆分及 BAML）、`ui-xaml`（`EnhanceModesDialog`、`EnhanceImageResultView` 的 XAML）、`exe-baml`（`Style.EasiCameraIwbDialog`）、`images`（模式按钮图片）。

| 文件 | SHA256 |
|---|---|
| EasiCamera.exe | 36492FEEC7AB9A3E14E6AD27B4406F23B1C6E98035B1A9C8E2E265F5815E0FBF |
| EasiCamera.Util.dll | 9E12FD0A55877AAC4EEB32B3DF07B8615A345D1417005393BDEC3397075C83ED |
| libda_cropper.dll | 13A3221012839FE6355C1B356C0D98AC05C15F9123FDAA02181E0E7EFB4304B4 |
| models/dexined_mbv4-100-tf265.tflite | B2C76296F20F6DB1EF751955EE81168A51F0D7DB0BE401C8BB3B08C93EF583F3 |
| HexinRemoting.exe | 298DEB477AA80C14FF45828CD34B673681395CEEE61C349C96BB23155A2C7728 |
| Hexin/libHexinPaper.dll | C68F1B5E384F0520D2C6C3BE8F0D374E628A169AE19A857D986E17A527EFDEDC |

### 与“纸张”有关的四个功能

| 功能 | 入口 | 做什么 | 结论 |
|---|---|---|---|
| 自动扫描（`ImageEnhance`） | 工具条“自动扫描”，排序 101 | 实时画面里找纸张四边形，静止后透视矫正并增强，存入图库 | **即本次的纸张识别／矩形扫描** |
| 梯形校正（`TrapezoidCalibrateService`） | 设置里“展台梯形校正”，仅 SC07E／SC07F／SC13 | 按机型标定表 `GEOMETRY_RECTIFY_TABLE.dat` 由 `TrapezoidAdjustFilter(2)`、`librectification.dll`（`ImageRectificationRemoting.exe`，OpenCL）对整幅画面做几何校正 | 重写版用 A4 纸作参考标定整幅桌面 |
| AI 识别、作文／口算批改 | 工具条 AI 识别、扫一扫 | 用同一检测库找纸张后裁剪，再上传云端 | 依赖登录和云服务，排除 |
| AI 推荐（`Esp.DocumentPerception`） | 工具条 AI 推荐 | 经命名管道驱动外部 `EasiScreenPerception.exe` | 云端，排除 |

### 入口与模式选择

- `UI.ImageEnhanceDisplayToolBarItem`：键名 `ImageEnhance`，文字 `Lang.DisplayToolBar.ImageEnhance` =“自动扫描”，图标 `Geometry.ImageEnhance`，排序 101（倒计时拍照 92 与展台灯 121 之间），只在 `FunctionModule.MainWindow` 出现。
- 可见性：`SeewoCameraButtonVisibilityConverter`，当前摄像头为 SC03／SC05／SC07／SC03C／SC06／SC07E／SC07F／SC13 才显示。
- 不在直播页（`SlideToButtonDisabledConverter`：当前页序号 ≥ 1，即正在看照片）时按钮置灰，点击提示 `Lang.Info.EnhanceImageReturnToCamera` =“返回直播画面即可使用”，并让侧栏选中项可见。
- 点击打开 `EnhanceModesDialog`：640×440、背景 `#F0F0F0`、圆角 4、模态、48 px 标题栏只有关闭按钮（60×48，× 线宽 3，`#808080`，悬停 `#CC5252`）。正文：20 px `#666666`“选择以下模式，我们将会自动为您扫描文件”（上 12 下 24），下面两个 192×240 图片按钮（外边距 24，按钮文字白色 20 px，距底 14）：
  - 左“彩色模式”（`Image.PhotoMode`）→ `EnhanceImageType.ColorPhoto`；
  - 右“文本模式”（`Image.PaperMode`）→ `EnhanceImageType.PrintPaper`。
- 切换摄像头或切换简约／全功能模式时关闭对话框。选定后：`SizeUniform`（适应画面）、`EnterImageEnhance`、状态 `PrepareSearch`。

### 进入与退出

- `ImageDiscernViewModel.EnterImageEnhance`：解冻画面，功能模块切到 `ImageEnhance`，隐藏当前页笔迹，关键点初始化为画面四周内缩 15% 的矩形，启动服务。
- 工具条按功能模块过滤：`ImageEnhance` 下只剩右侧“展开／收起、对比教学、保存、插入课件”，且右侧容器与侧栏整体禁用；左侧菜单、最小化和中间的选择、批注、橡皮、撤销、拍照等全部隐藏。实体键拍照（`CanCaptureImage`）在扫描中无效。
- 每个提示层底部居中有“退出扫描”（`EnhanceToolbar`：144×60，20 px，`#CCF8F8F8` 底、圆角 4，距底 6；窗口宽 ≥ 3000 时放大 1.5 倍）。退出：功能模块回到主窗口，停止服务，恢复笔迹、模式和直播画面，移除提示层与结果图，再适应画面。切换摄像头、切换简约／全功能模式时同样退出。

### 状态机（`ImageEnhanceService`、`ImageEnhanceProcessor`、`EnhanceWorker`）

参数：`DetectInterval = 200` ms，`DetectTolerance = 80` px，超时定时器 10 000 ms，完成后等 2500 ms 进入 `Rescan`，`Rescan` 倒计时 5 s。

1. `Start(types)`：状态 `PrepareSearch`；新建工作循环。
2. 循环每 200 ms 一次：`CurrentSnap`（摄像头原始方向，不含旋转镜像）存为临时 `SnapImage.jpg`，调用检测。
   - 检测到点：与上一次结果比较——两组都恰为 4 点时，取各自 `Rect(p[0], p[3]).Center()`（左上与左下两点的中点），像素距离 ≤ 80 视为静止；静止即进入增强，否则为“跟踪”：首次跟踪时启动 10 s 定时器，状态 `Search`。无论是否静止，都把这组点设为显示的关键点并记作“上一次”。
   - 未检测到：若上一轮已静止，状态 `FirstError`；静止标记清零。
   - 所以纸张须在相隔约 200 ms 的两次检测中位置基本不变（左边中点移动 ≤ 80 px）才开始扫描。
3. 增强：状态 `Enhance`，界面隐藏实时画面、显示被增强的那一帧（冻结）。按模式调用 `HexinSdk.EnhancePhoto`／`EnhancePaper`（四点 + 原图 → `EnhancePhotoImage.jpg`／`EnhancePaperImage.jpg`）。成功：停 10 s 定时器，结果列表选第一项，状态 `FinishEnhance`，本轮循环结束；失败：继续检测。
4. `FinishEnhance`：在直播页上显示结果图（随画面旋转角度），打开侧栏，把结果按 `ImageRotateFlipType`（直播旋转与镜像）另存为 `CurrentPhotoSaveFolder\{guid}.jpg`，以 `ImageOriginalSource.Enhance` 插入图库（与普通拍照一样有插入动画，不跳转）。
5. 结束 2500 ms 后状态 `Rescan`：显示 5 s 倒计时，结束后 `Start` 进入下一轮。即连续扫描，直到点“退出扫描”。
6. 10 s 定时器到点仍未完成：状态 `SecondError`（之后不再改变状态），停止循环；“重新扫描”按钮重新适应画面并 `Start`。
7. 状态写入只在新旧不同、且当前不是 `SecondError`、循环未取消时生效。

### 提示层（`DisplayToolbar.GetTipsAdorner`）

所有文字白色；状态切换时移除旧提示层、加新提示层。

| 状态 | 画面 | 文案 |
|---|---|---|
| `PrepareSearch` | 画面中央 37.5%×80% 的区域，填充 `#4E0096E0`，外加渐变边框 | 48 px“文档平放在此区域”，其下 40 px 处 36 px“清理背景，避免遮挡”，均居中 |
| `Search` | 720×300 横向渐变带（两端透明、中间 `#B3000000`）居中；放大镜图 94×94 沿半径 44.5 的圆每 2 s 绕一圈 | 底部 48 px“正在搜索文档”（距带底 51） |
| `Enhance` | 同渐变带；120×120 进度环 0.8 s 走满 | 底部“正在扫描，请勿移动” |
| `FinishEnhance` | 同渐变带；120×120 白色圆环（线宽 6）与对勾 60×44，对勾 0.7 s 内从上 110 移到 89，结束后渐变带隐藏 | “扫描完成！” |
| `FirstError` | 同渐变带 | 距带顶 63“保持文档完整的在区域内”，距带顶 169 处 36 px“清理背景，避免遮挡” |
| `SecondError` | 同渐变带；底部按钮“重新扫描”在“退出扫描”左边 | 距带顶 93“纸张检测有误”，距带顶 169 处 36 px“清理背景，避免遮挡” |
| `Rescan` | 同 `PrepareSearch` 的蓝色区域 | 128 px 倒计时 5→1，下方 39 处 48 px“准备进入下次扫描” |

- `Search` 与 `Enhance` 时另画检测到的四边形：填充 `#4E0096E0`，描边 `#0096E0`，线宽 6 / 画布缩放，点为摄像头原图像素坐标，随画面变换。

### 检测与矫正库

- 检测：`EasiCamera.Util.WindowCropperWrapper` → `libda_cropper.dll`（MinGW 编译，内含 OpenCV 与 TFLite 调用）。
  - `init(modelPath, threadNum, useGpu)`：模型 `models\dexined_mbv4-100-tf265.tflite`，线程数 = 处理器数 ≥ 8 时取一半，否则 2，`useGpu = false`。
  - `detect(inputImagePath, outPoints, nPoints = 100) → int`：读入图片文件，输出整型像素坐标点 `DaPoint{int X, Y}`，返回点数；≤ 0 表示没找到。业务代码只在恰为 4 点时做静止比较，点序与初始关键点一致（左上、右上、右下、左下）。
  - `adjust(inputImagePath, points, n, outputImagePath)`：按四点透视矫正裁剪并写 JPG（AI 识别用；自动扫描的矫正在 Hexin 增强里完成）。
  - `enhancePaper`／`enhancePhoto(input, output)`：库内另有的增强，自动扫描未使用。
  - 内部符号：`da_edge_detect::initModel/initInterpreter/detect`、`da_cropper::detectPaper(cv::Mat&, std::vector<cv::Point>&)`、`da_cropper::cropPaperByPoint(..., bool)`、`ximgproc::FastLineDetector`（残留调试路径 `lsd_filter1.jpg`）、`da_cv::GetDarkChannel／GetGlobalAtmosphericLightValue／GoShadow`。
  - 模型：DexiNed 边缘网络（MobileNetV4 主干），输入 `in_im` 1×256×256×3 float32，输出 256×256 边缘概率（Sigmoid）。即：缩到 256×256 → 网络出边缘图 → 快速直线检测 → 组合出纸张四边形 → 映射回原图坐标。
- 增强与矫正：`HexinSdk`（`HexinRemoting.exe` 远程对象）→ `Hexin\libHexinPaper.dll`：`enhancePaperByPath`／`enhancePhotoByPath(input, int[] paper, paperLen = 点数, output)`，点数组为 `x0,y0,x1,y1,…`，返回 ≥ 0 成功；传空点则整幅增强。库内还有 `detectPaper`、`enhanceWhiteboard`、`enhanceCard`，自动扫描未用。返回码：0 成功，-1 图像无效，-2 内存不足。
- 第一版不调用这些原生库（含 TFLite 模型），用 Rust 自写等价算法。

### 重写方案

- 检测：缩小到长边约 360 的灰度图 → 高斯平滑 → Sobel 梯度、非极大抑制、双阈值（Canny） → 按梯度方向限制投票的霍夫直线 → 两组近似对边组合出凸四边形，按四边的边缘支持率和长度评分 → 在原图分辨率上沿法线找梯度峰、最小二乘重拟合四条边，交点即四角。输出点序：左上、右上、右下、左下（原图像素）。
- 矫正：四边形 → 矩形的单应变换，输出宽高取对边长度较大者，双线性采样。
- 增强：文本模式估计纸面背景亮度并除去阴影，背景提成白色、文字加深，输出灰度；彩色模式做背景白平衡和适度对比度、饱和度增强，保留颜色。
- 静止判断、200 ms 检测间隔、80 px 容差、10 s 超时、2.5 s 与 5 s 倒计时、文案与提示层位置全部照原版。

### 实现情况

- `src/doc_scan/`：`detect`（检测与原图重拟合）、`warp`（单应变换矫正）、`enhance`（增强）、`flow`（状态机）、`worker`（独立线程做检测与增强，答复带票号，退出或重扫后丢弃旧答复）。彩色模式只用近灰像素估计纸面，避免大块彩图被当作纸面“洗白”。检测在 3264×2448 合成画面上约 20 ms（release）。
- `src/ui_scan.rs`：工具条入口、模式对话框、各状态提示层与“退出扫描／重新扫描”。`src/view_scan.rs`：窗口接入（取帧、显示被增强帧与结果、存图库、隐藏笔迹、退出恢复）。
- 与原版的差别：
  - 模式按钮的插图（`Image.PhotoMode`／`PaperMode` 位图）、放大镜（`Image.Enhance.Search`）和对勾用矢量近似绘制，尺寸、颜色（卡片 `#FFFFFF`／`#F7F7F7`／`#F2F2F2`，蓝条 `#3BAAF0`／`#39A4E8`／`#37A1E3`）与位置照原版；渐变带用 96 条竖条近似横向渐变。
  - 结果存入图库沿用本程序拍照的提示“照片已保存”。
  - 原版的快照与结果经临时 JPG 文件传给原生库；本程序全在内存中，不把画面帧写盘（结果按拍照规则存入照片目录）。
- 测试只用合成画面（`src/doc_scan/synth.rs`：斜放、侧光、带噪声的纸张与桌面）。真实照片可用 `EASICAM_DOC_SCAN_FIXTURE=<图片> cargo test --release --lib doc_scan_fixture -- --ignored --nocapture` 检查；提示层可用 `EASICAM_SHOTS=<目录> cargo test --lib scan_screenshots -- --ignored --nocapture` 离屏渲染后目视检查。
- 尚未在 SC06 实机上验证：真实纸张、桌面纹理与补光下的识别率，以及扫描全流程的手感与耗时。
