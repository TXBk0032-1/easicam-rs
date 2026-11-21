# 视频展台实现计划

依据：`docs/specs/doc-camera-design.md` v0.5。用户已授权开始实现并明确不使用 TDD。

## 全局约束

- 4419 操作基线，原生 Windows UI；不使用 TDD，完成实现后运行现有回归及必要场景验证。
- 规格、计划不进行 Git 提交。目录无 Git 元数据，不新建仓库；修改前源码已复制到 `work/implementation-baseline`。
- 子任务按文件隔离，所有代理共享目录，不覆盖其他人的改动。

## 执行任务

- [ ] 1. 会话模型：新增 `src/session.rs`。照片源／格实例分离，图像坐标变换、笔迹、擦除、撤销、布局交换、贴靠和临时全屏；serde 保存恢复。
- [ ] 2. 存储：新增 `src/storage.rs`。设置、后台照片编码保存、导入、按日期目录、180 天登记清理、原子恢复记录；照片旋转和镜像。
- [ ] 3. UI：修改 `src/ui.rs`、`src/photo_gallery.rs`、`src/icons.rs`。修复测试借用，接入照片选择、返回直播、对比、倒计时、画面调整、笔设置与存储设置入口，保留现有 Canvas 接口。
- [ ] 4. 窗口集成：修改 `src/view.rs`，新增 `src/render_canvas.rs`，接入真实 Direct2D／GDI 绘制、WM_POINTER／鼠标、会话模型、图像变换与独立批注、后台存储结果、弹框及正常结束清理。
- [ ] 5. 设备：修改 `src/camera.rs`、`src/mf.rs`、`src/platform.rs`，SC06 白名单、原版格式选择／设置记忆、状态反馈、事件恢复与设备参数控制。
- [ ] 6. 原版联动：追踪 `EasiCamera.Communication.dll` 的白板协议及 HID 封装，在独立平台模块内实现可核对的通信。
- [ ] 7. 集成检查：cargo test --all-targets、cargo build --release；启动无设备场景并核对真实 UI，审查代码和故障边界，记录硬件验收入口与结果。

## 接口约定

- `session` 使用 serde 序列化；`Source::Live`／`Source::Photo(u64)`；`Session` 管理当前源、单图实例和对比实例；格子采用归一化布局矩形，笔迹点处于源图像坐标。
- `storage` 使用 `image`、`chrono`、`serde_json`；公共 `Settings`、`Store`、`SavedPhoto`、`Pixels`。`Pixels { data: Vec<u8>, width: u32, height: u32 }` 为 BGRA；`Store::save_photo(Pixels, quarter_turns: u8, mirror: bool)` 返回照片路径和尺寸。
- 主代理负责 Cargo.toml、lib.rs、平台与窗口，其他代理不修改这些共享入口。
- 任务完成报告写入 `work/implementation`，覆盖规格、修改文件、验证命令和实质限制。
