"""连接 Linux 展台窗口、相册、设备控制、扫描和会话状态。"""

from concurrent.futures import ThreadPoolExecutor
import logging
import os
from pathlib import Path
import tempfile
import subprocess
import time
from uuid import uuid4

from gi.repository import Gdk, GdkPixbuf, GLib, Gst, Gtk

from linux_canvas import Canvas
from linux_device import DeviceControls
from linux_media import Media
from linux_scan import ScanController, DeskController
from linux_settings import choose_recovery, show_about, show_help, show_settings, video_settings


def button(title, callback):
    item = Gtk.Button(label=title)
    item.set_size_request(-1, 44)
    item.connect("clicked", lambda *_: callback())
    return item


def scroll_row(widget):
    row = Gtk.ScrolledWindow()
    row.set_policy(Gtk.PolicyType.AUTOMATIC, Gtk.PolicyType.NEVER)
    row.add(widget)
    return row


class Presenter:
    def __init__(self, store, executable, args, supported, nodes, close, finished):
        self.store, self.args, self.supported, self.nodes = store, args, supported, nodes
        self.end_session, self.finished = close, finished
        self.executable = executable
        self.closed = False
        self.pipeline = self.bus = self.sink = self.last = None
        self.serial = self.countdown = 0
        self.saved_revision = None
        self.io = ThreadPoolExecutor(max_workers=1, thread_name_prefix="photo-io")
        self.photo_job = self.snapshot_job = None
        self.last_snapshot = self.last_probe = self.last_stats = time.monotonic()
        self.frames = 0
        self.rejected_caps = None
        self.active_caps = None
        self.device = self.active_key = None
        self.fullscreen = False
        self.window = Gtk.Window(title="EasiCam · 教学展台")
        self.window.set_default_size(1080, 700)
        self.window.connect("delete-event", self._delete)
        layout = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=4)
        self.window.add(layout)
        self.area = Gtk.DrawingArea()
        layout.pack_start(self.area, True, True, 0)
        self.label = Gtk.Label(xalign=0)
        self.label.set_ellipsize(3)
        self.canvas = Canvas(self.area, lambda: self.last)
        self.media = Media(self.window, self.directory, self.sources, self.feedback, executable,
                           store=store)
        self.controls = DeviceControls(self.window, self.feedback, self.hardware_action, supported)
        self.scanner = ScanController(executable, self.directory, self.scan_frame, self.feedback,
                                      self.scan_changed, self.register, orientation=self.orientation,
                                      quality=lambda: store.settings["jpeg_quality"])
        self.desk = DeskController(executable, store, self.feedback)
        self.sample = None
        self.canvas.on_overlay = self.scanner.draw_outline
        self.canvas.frame_transform = self.scanner.draw_frame
        self.recovery = None
        self.ink_bar = self.canvas.build_controls()
        layout.pack_start(scroll_row(self.ink_bar), False, False, 0)
        layout.pack_start(self.media.controls, False, False, 0)
        bar = Gtk.Box(spacing=4)
        for title, callback in [("拍照", self.capture), ("倒计时", self.timer_menu),
                                ("保存板书", lambda: self.capture(annotated=True)),
                                ("直播", self.media.show_live)]:
            bar.pack_start(button(title, callback), False, False, 0)
        bar.pack_start(self.media.button, False, False, 0)
        self.scanner.add_controls(bar)
        for title, callback in [("设备", self.controls.open), ("设置", self.settings),
                                ("全屏", self.toggle_fullscreen), ("更多", self.more_menu)]:
            bar.pack_start(button(title, callback), False, False, 0)
        layout.pack_start(scroll_row(bar), False, False, 0)
        layout.pack_start(self.label, False, False, 0)
        self.apply_appearance()
        self.window.show_all()
        self.restart()
        self.recover()
        self.timer = GLib.timeout_add(33, self.tick)
        self.smoke_timeout = GLib.timeout_add_seconds(20, self.finished, False) if args.smoke_photo else 0

    def present(self):
        self.window.present()

    def feedback(self, text):
        if not self.closed:
            self.label.set_text(str(text))
            self.label.set_tooltip_text(str(text))

    def directory(self):
        if self.args.smoke_photo:
            return Path(self.args.smoke_photo).absolute()
        return self.store.photo_directory()

    def register(self, path):
        if not self.args.smoke_photo:
            self.store.register_photo(Path(path), photo_root=Path(path).parent.parent)
        self.media.refresh()

    def sources(self, items):
        if self.scanner.active and [key for key, _ in items] != ["live"]:
            self.scanner.stop()
        self.canvas.set_sources(items)
        if self.recovery is not None:
            state, self.recovery = self.recovery, None
            self.canvas.restore_state(state)

    def scan_frame(self):
        return (self.serial, self.last) if self.last is not None else None

    def scan_changed(self, active):
        self.desk.interrupt()
        self.canvas.hide_ink = active
        self.ink_bar.set_sensitive(not active)
        self.area.set_sensitive(not active)
        if active:
            self.media.show_live()
            self.canvas.set_frozen(False)
            self.canvas.reset_view()
        self.canvas.queue_draw()

    def devices(self):
        from linux_device import usb_device
        result = {}
        for name, usb_id, index in self.nodes():
            if usb_id not in self.supported or index != "0":
                continue
            parent, observed_id = usb_device(Path("/sys/class/video4linux") / name)
            if parent and observed_id == usb_id:
                key = "{}@{}".format(usb_id, parent.name)
                result.setdefault(key, ("/dev/" + name, "{} · {}".format(self.supported[usb_id]["name"], name)))
        return result

    def stop_stream(self, detach=True):
        self.sample = None
        self.desk.detach()
        if self.bus is not None:
            self.bus.remove_signal_watch()
        if self.pipeline is not None:
            self.pipeline.set_state(Gst.State.NULL)
        self.pipeline = self.bus = self.sink = self.last = None
        self.frames = 0
        self.canvas.set_frozen(False)
        if detach:
            self.controls.attach(None)
            self.device = None
        self.canvas.queue_draw()

    def restart(self):
        if self.scanner.active:
            self.scanner.stop()
        self.stop_stream(detach=False)
        demo = self.args.mode == "demo"
        cfg = self.store.settings
        choices = self.devices() if not demo else {}
        key = cfg.get("camera_device") or next(iter(choices), None)
        device = choices.get(key, (None, None))[0]
        if demo:
            device = None
        elif not device:
            self.stop_stream()
            self.feedback("未发现选定的 USB 展台；连接后会自动重试。")
            return
        self.device = device
        self.active_key = key
        self.controls.attach(device, key)
        self.scanner.mode_button.set_sensitive(demo or bool(self.controls.profile.get("scan")))
        if device and not self.controls.target:
            self.stop_stream()
            self.feedback("无法访问选定展台，请检查设备权限或重新连接。")
            return
        cfg = video_settings(cfg, key)
        caps = self.controls.capture_caps(cfg.get("resolution"), cfg.get("prefer_high_frame_rate", True)) if device else None
        source = "v4l2src name=camera" if device else "videotestsrc is-live=true pattern=ball"
        if caps and (key, caps) == self.rejected_caps:
            # 设备拒绝了明确指定的档位，交给 GStreamer 自行协商。
            caps = None
        self.active_caps = (key, caps) if caps else None
        if caps:
            source += " ! " + caps
        try:
            pipeline = Gst.parse_launch(source + " ! decodebin ! queue max-size-buffers=1 "
                "max-size-bytes=0 max-size-time=0 leaky=downstream ! videoconvert "
                "! gdkpixbufsink name=preview post-messages=false sync=false")
            if device:
                pipeline.get_by_name("camera").set_property("device", device)
            self.pipeline = pipeline
            self.sink = pipeline.get_by_name("preview")
            self.bus = pipeline.get_bus()
            self.bus.add_signal_watch()
            self.bus.connect("message", self.event)
            if pipeline.set_state(Gst.State.PLAYING) == Gst.StateChangeReturn.FAILURE:
                self.fail_stream("无法打开视频源，请检查占用和设备访问权限。")
                return
            self.first_deadline = time.monotonic() + 5
            self.feedback(device or "模拟画面")
        except GLib.Error as error:
            self.fail_stream(error)

    def fail_stream(self, error):
        if self.last is None and self.active_caps:
            self.rejected_caps = self.active_caps
        logging.warning("视频源：%s", error)
        self.scanner.stop()
        self.stop_stream()
        self.feedback(error)
        if self.args.smoke_photo:
            self.finished(False)

    def event(self, bus, message):
        if bus == self.bus:
            if message.type == Gst.MessageType.ERROR:
                self.fail_stream(message.parse_error()[0])
            elif message.type == Gst.MessageType.EOS:
                self.fail_stream("视频流已中断，等待重新接入。")

    def orientation(self):
        live = self.canvas.pictures.get("live")
        return (live.turns, live.mirrored) if live else (0, False)

    def capture(self, annotated=False, send=False):
        if self.photo_job is not None:
            self.feedback("正在保存上一张照片")
            return False
        frame = self.canvas.snapshot() if annotated else self.canvas.frozen_frame or self.last
        if frame is None:
            self.feedback("还没有可拍摄的画面。")
            return False
        turns, mirror = (0, False) if annotated else self.orientation()
        self.photo_job = self.io.submit(self.write_photo, self.directory(), frame, turns, mirror, send)
        return True

    def whiteboard(self, *args):
        result = subprocess.run([self.executable] + list(args), stdout=subprocess.DEVNULL,
                                stderr=subprocess.PIPE, timeout=12, universal_newlines=True)
        if result.returncode:
            raise OSError(result.stderr.strip() or "希沃白板未响应")

    def write_photo(self, folder, frame, turns, mirror, send):
        if send:
            self.whiteboard("whiteboard-check")
        for _ in range(turns % 4):
            frame = frame.rotate_simple(GdkPixbuf.PixbufRotation.CLOCKWISE)
        if mirror:
            frame = frame.flip(True)
        folder.mkdir(parents=True, exist_ok=True)
        with tempfile.NamedTemporaryFile(prefix=".capture-", suffix=".tmp", dir=str(folder),
                                         delete=False) as file:
            temp = Path(file.name)
        path = folder / ("展台-" + uuid4().hex + ".jpg")
        try:
            frame.savev(str(temp), "jpeg", ["quality"], [str(self.store.settings["jpeg_quality"])])
            temp.replace(path)
        finally:
            if temp.exists():
                temp.unlink()
        if not self.args.smoke_photo:
            self.store.register_photo(path, photo_root=folder.parent)
        message = "已保存 " + str(path)
        if send:
            try:
                self.whiteboard("whiteboard-send", str(path))
                message = "已发送到希沃白板"
            except (OSError, subprocess.SubprocessError) as error:
                message += "；发送到白板失败：" + str(error)
        return message

    def finish_photo(self):
        job, self.photo_job = self.photo_job, None
        try:
            message = job.result()
            self.media.refresh()
            self.feedback(message)
            return True
        except (OSError, GLib.Error, subprocess.SubprocessError, ValueError) as error:
            self.feedback(error)
            logging.error("拍照保存：%s", error)
            return False

    def timed_capture(self, seconds):
        if self.countdown:
            GLib.source_remove(self.countdown)
            self.countdown = 0
        if not seconds:
            self.feedback("已取消倒计时")
            return
        end = time.monotonic() + seconds

        def progress():
            remaining = end - time.monotonic()
            if remaining <= 0:
                self.countdown = 0
                self.capture()
                return False
            self.feedback("倒计时拍照 · {} 秒".format(int(remaining + 0.99)))
            return True

        progress()
        self.countdown = GLib.timeout_add(150, progress)

    def menu(self, actions):
        menu = Gtk.Menu()
        for label, action in actions:
            item = Gtk.MenuItem(label=label)
            item.connect("activate", lambda _, fn=action: fn())
            menu.append(item)
        menu.show_all()
        menu.popup_at_pointer(None)

    def timer_menu(self):
        self.menu([("{} 秒".format(s), lambda seconds=s: self.timed_capture(seconds)) for s in (3, 5, 10)]
                  + [("取消", lambda: self.timed_capture(0))])

    def export(self):
        frame = self.canvas.snapshot()
        if frame is None:
            return
        dialog = Gtk.FileChooserDialog(title="导出当前画面", transient_for=self.window,
                                       action=Gtk.FileChooserAction.SAVE)
        dialog.add_buttons("取消", Gtk.ResponseType.CANCEL, "保存 PNG", Gtk.ResponseType.OK)
        dialog.set_do_overwrite_confirmation(True)
        dialog.set_current_name("展台画面.png")
        try:
            if dialog.run() == Gtk.ResponseType.OK:
                filename = dialog.get_filename()
                frame.savev(filename, "png", [], [])
                self.feedback("已导出 " + filename)
        except (OSError, GLib.Error) as error:
            self.feedback(error)
        finally:
            dialog.destroy()

    def open_folder(self, path):
        try:
            path.mkdir(parents=True, exist_ok=True)
            Gtk.show_uri_on_window(self.window, path.absolute().as_uri(), Gdk.CURRENT_TIME)
        except (OSError, GLib.Error) as error:
            self.feedback(error)

    def more_menu(self):
        self.menu([("发送当前画面到白板", lambda: self.capture(annotated=True, send=True)),
                   ("导出当前画面", self.export),
                   ("打开照片目录", lambda: self.open_folder(Path(self.store.settings["photo_dir"]))),
                   ("打开数据目录", lambda: self.open_folder(self.store.root)),
                   ("最小化", self.window.iconify), ("重连展台", self.restart), ("帮助", lambda: show_help(Gtk, self.window)),
                   ("关于", lambda: show_about(Gtk, self.window, os.environ.get("EASICAM_VERSION"))),
                   ("结束会话", self.end_session)])

    def toggle_fullscreen(self):
        self.fullscreen = not self.fullscreen
        (self.window.fullscreen if self.fullscreen else self.window.unfullscreen)()

    def minimize_restore(self):
        if self.window.get_window().get_state() & Gdk.WindowState.ICONIFIED:
            self.window.deiconify()
            self.present()
        else:
            self.window.iconify()

    def rotate_left(self):
        self.canvas.rotate(-1)

    def hardware_action(self, name):
        if name in ("calibrate", "reset_desk"):
            if self.scanner.active or self.canvas.frozen_frame is not None:
                self.feedback("请退出扫描和画面锁定后再校正")
            else:
                self.desk.request(name == "reset_desk")
            return
        action = {"capture": self.capture, "rotate": self.rotate_left,
                  "zoom_in": lambda: self.canvas.zoom(1.2),
                  "zoom_out": lambda: self.canvas.zoom(1/1.2),
                  "cover_open": self.present, "cover_closed": self.window.iconify,
                  "minimize": self.minimize_restore, "format_changed": self.restart}.get(name)
        if action and not self.closed:
            action()

    def apply_appearance(self):
        appearance = self.store.settings.get("appearance", "system")
        gtk = Gtk.Settings.get_default()
        if appearance in ("dark", "light"):
            gtk.set_property("gtk-application-prefer-dark-theme", appearance == "dark")
        else:
            gtk.reset_property("gtk-application-prefer-dark-theme")

    def settings(self):
        before = self.store.settings.copy()
        if show_settings(Gtk, self.window, self.store, [(key, item[1]) for key, item in self.devices().items()],
                         lambda key: self.controls.resolutions() if (key or next(iter(self.devices()), None)) == self.active_key else (),
                         self.supported):
            after = self.store.settings
            self.apply_appearance()
            self.media.refresh()
            if any(before.get(k) != after.get(k) for k in ("camera_device", "video_profiles", "resolution",
                                                           "prefer_high_frame_rate")):
                self.rejected_caps = None
                self.restart()

    def recover(self):
        if self.args.mode == "demo":
            return
        saved = self.store.load_recovery()
        if saved:
            at, state = saved
            if choose_recovery(Gtk, self.window, at):
                self.recovery = state.get("canvas", {})
                self.media.restore(state.get("sources", ["live"]))
            else:
                self.store.clear_recovery()

    def tick(self):
        if self.closed:
            return False
        now = time.monotonic()
        if self.sink is not None:
            pixbuf = self.sink.get_property("last-pixbuf")
            if pixbuf is None and self.last is None and now >= self.first_deadline:
                self.fail_stream("展台未返回首帧，正在重新协商。")
            else:
                fresh = pixbuf is not None and pixbuf != self.sample
                if fresh:
                    self.sample = pixbuf
                frame = pixbuf if fresh else None
                if self.controls.profile.get("trapezoid") and not self.scanner.active:
                    frame = self.desk.tick(self.active_key, frame)
                if frame is not None:
                    self.last = frame
                    self.serial += 1
                    self.frames += 1
                    self.canvas.queue_draw()
        elif now - self.last_probe >= 3 and self.args.mode != "demo":
            self.last_probe = now
            if self.devices():
                self.restart()
        if self.args.debug and now - self.last_stats >= 10:
            logging.info("预览 %.1f fps", self.frames / (now - self.last_stats))
            self.last_stats, self.frames = now, 0
        self.scanner.tick()
        if self.photo_job and self.photo_job.done():
            ok = self.finish_photo()
            if self.args.smoke_photo:
                self.timer = 0
                self.finished(ok)
                return False
        if self.args.smoke_photo and self.last is not None and self.photo_job is None:
            self.capture()
        if self.snapshot_job and self.snapshot_job.done():
            try:
                self.snapshot_job.result()
            except (OSError, ValueError) as error:
                self.saved_revision = None
                self.feedback(error)
            self.snapshot_job = None
        if self.args.mode != "demo" and self.snapshot_job is None and now - self.last_snapshot >= 1:
            self.last_snapshot = now
            revision = self.canvas.revision
            if revision != self.saved_revision and self.recovery is None:
                try:
                    self.snapshot_job = self.io.submit(self.store.save_recovery, {"canvas": self.canvas.export_state(),
                                              "sources": list(self.canvas.keys)})
                    self.saved_revision = revision
                except (OSError, ValueError) as error:
                    self.feedback(error)
        return True

    def _delete(self, *_):
        self.end_session()
        return True

    def close(self):
        self.closed = True
        if self.countdown:
            GLib.source_remove(self.countdown)
        if self.timer:
            GLib.source_remove(self.timer)
        if self.smoke_timeout:
            GLib.source_remove(self.smoke_timeout)
        self.stop_stream()
        self.desk.close()
        self.scanner.close()
        self.controls.close()
        self.media.close()
        self.io.shutdown(wait=True)
        if self.photo_job:
            self.finish_photo()
        self.window.destroy()
        if self.args.mode != "demo":
            try:
                self.store.clear_recovery()
                self.store.cleanup_photos()
            except (OSError, ValueError) as error:
                logging.error("结束会话：%s", error)
