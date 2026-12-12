"""自动扫描的 GTK 控件，通过后台线程与 Rust 扫描子进程通信。"""

from concurrent.futures import ThreadPoolExecutor
from contextlib import suppress
import json
from pathlib import Path
import subprocess
import tempfile
from threading import Lock
from time import monotonic
from uuid import uuid4

import gi

gi.require_version("GdkPixbuf", "2.0")
gi.require_version("Gtk", "3.0")
from gi.repository import GdkPixbuf, GLib, Gtk


TIPS = {
    "prepare": "请将文档平放在此区域",
    "search": "正在搜索文档",
    "enhance": "正在扫描，请勿移动",
    "saving": "正在保存扫描结果",
    "finished": "扫描完成",
    "save_error": "扫描结果保存失败，请重新扫描",
    "first_error": "请将整张文档保持在区域内",
    "second_error": "纸张检测有误，请重新扫描",
}
SHOW_RESULT = {"enhance", "saving", "finished", "save_error"}
# doc_scan::rectify 最多输出 6400 万像素，管道中每像素占三个字节。
MAX_RESULT_BYTES = 64_000_000 * 3


class _Worker:
    def __init__(self, executable):
        self.executable = executable
        self.process = None
        self.closed = False
        self.lock = Lock()

    def exchange(self, command, data=b"", *, max_bytes=0, **fields):
        with self.lock:
            if self.closed:
                raise OSError("扫描组件已关闭")
            if self.process is None:
                if command == "stop":
                    return None, b""
                self.process = subprocess.Popen(
                    [str(self.executable), "--linux-scan-worker"],
                    stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                )
            process = self.process
        try:
            command = json.dumps(dict(command=command, **fields)).encode()
            process.stdin.write(command + b"\n")
            if data:
                process.stdin.write(data)
            process.stdin.flush()
            line = process.stdout.readline(513)
            if not line.endswith(b"\n"):
                raise OSError("扫描组件未返回结果")
            reply = json.loads(line)
            size = reply["bytes"] if reply else 0
            if not 0 <= size <= max_bytes:
                raise OSError("扫描结果大小无效")
            pixels = process.stdout.read(size) if size else b""
            if len(pixels) != size:
                raise OSError("扫描组件返回的图像不完整")
            return reply, pixels
        except (OSError, ValueError, KeyError) as error:
            self._reap(process)
            raise OSError(str(error)) from error

    def _reap(self, process):
        process.kill()
        process.wait()
        with suppress(OSError):
            process.stdin.close()
        process.stdout.close()
        with self.lock:
            if self.process is process:
                self.process = None

    def close(self):
        with self.lock:
            self.closed = True
            process = self.process
            if process is not None:
                process.kill()

    def reap(self):
        if self.process is not None:
            self._reap(self.process)


class ScanController:
    """取帧回调为每个新摄像头画面返回一个不同的序号。"""

    def __init__(self, executable, directory, frame, feedback, changed, saved, *,
                 orientation=lambda: (0, False), quality=lambda: 95):
        self.quality = quality
        self.directory = directory
        self.frame = frame
        self.feedback = feedback
        self.changed = changed
        self.saved = saved
        self.orientation = orientation
        self.worker = _Worker(executable)
        self.executor = ThreadPoolExecutor(max_workers=1, thread_name_prefix="doc-scan")
        self.generation_lock = Lock()
        self.generation = 0
        self.future = None
        self.worker_running = False
        self.active = False
        self.mode = None
        self.last_saved = None
        self.restart = False
        self.status = None
        self.countdown = None
        self.outline = None
        self.shown = None
        self.needs_enhance = False
        self.seen = None
        self.size = None
        self.next_poll = 0.0
        self.mode_button = self.rescan_button = self.exit_button = None

    def add_controls(self, bar):
        menu = Gtk.Menu()
        for mode, label in (("color", "彩色模式"), ("text", "文本模式")):
            item = Gtk.MenuItem(label=label)
            item.connect("activate", lambda _, selected=mode: self.start(selected))
            menu.append(item)
        menu.show_all()
        self.mode_button = Gtk.MenuButton(label="自动扫描")
        self.mode_button.set_popup(menu)
        self.mode_button.set_size_request(88, 52)
        bar.pack_start(self.mode_button, False, False, 0)
        self.rescan_button = Gtk.Button(label="重新扫描")
        self.exit_button = Gtk.Button(label="退出扫描")
        for button, action in ((self.rescan_button, lambda *_: self.start(self.mode)),
                               (self.exit_button, lambda *_: self.stop())):
            button.set_size_request(88, 52)
            button.set_no_show_all(True)
            button.connect("clicked", action)
            bar.pack_start(button, False, False, 0)
        self._sync_controls()

    def _sync_controls(self):
        if self.mode_button is not None:
            self.mode_button.set_visible(not self.active)
            self.rescan_button.set_visible(self.active)
            self.exit_button.set_visible(self.active)

    def _invalidate(self):
        with self.generation_lock:
            self.generation += 1
        self.status = self.countdown = self.outline = self.shown = None
        self.needs_enhance = False
        self.next_poll = 0.0

    def start(self, mode):
        sample = self.frame()
        if sample is None:
            self.feedback("正在连接展台，请稍候")
            return
        self._invalidate()
        entered = not self.active
        self.active = self.restart = True
        self.mode = mode
        self.status = "prepare"
        self.seen, pixbuf = sample
        self.size = pixbuf.get_width(), pixbuf.get_height()
        self.last_saved = None
        self._sync_controls()
        if entered:
            self.changed(True)
        self.feedback(TIPS["prepare"])

    def stop(self):
        if self.active:
            self._invalidate()
            self.active = self.restart = False
            self._sync_controls()
            self.changed(False)

    def close(self):
        self.stop()
        self.worker.close()
        if self.future is not None:
            self.future[0].cancel()
        self.executor.shutdown(wait=True)
        self.worker.reap()
        if self.future is not None and not self.future[0].cancelled():
            self._collect()

    def draw_frame(self, live_pixbuf):
        return self.shown if self.active and self.shown is not None else live_pixbuf

    def draw_outline(self, context):
        if not self.active or not self.outline:
            return
        context.save()
        context.move_to(*self.outline[0])
        for point in self.outline[1:]:
            context.line_to(*point)
        context.close_path()
        context.set_source_rgba(0, 0.59, 0.88, 0.25)
        context.fill_preserve()
        context.set_source_rgb(0, 0.59, 0.88)
        context.set_line_width(4)
        context.stroke()
        context.restore()

    def _submit(self, action, callback, *args, sample=None):
        self.future = (self.executor.submit(callback, *args), action, self.generation, sample)

    def _start_worker(self, mode, size):
        width, height = size
        return self.worker.exchange("start", mode=mode, width=width, height=height)[0]

    def _poll(self, sample):
        reply, _ = self.worker.exchange("poll", fresh=sample is not None)
        if not reply["needs_frame"]:
            return reply, False
        _, pixbuf = sample
        width, height = pixbuf.get_width(), pixbuf.get_height()
        stride, channels = pixbuf.get_rowstride(), pixbuf.get_n_channels()
        length = (height - 1) * stride + width * channels
        raw = memoryview(pixbuf.get_pixels())[:length]
        if len(raw) != length:
            raise OSError("展台画面的数据不完整")
        reply, _ = self.worker.exchange("frame", raw, stride=stride, channels=channels)
        return reply, True

    def _enhance(self):
        reply, pixels = self.worker.exchange("enhance", max_bytes=MAX_RESULT_BYTES)
        pixbuf = None
        if pixels:
            width, height = reply["size"]
            if len(pixels) != width * height * 3 or min(width, height) < 1:
                raise OSError("扫描结果尺寸无效")
            pixbuf = GdkPixbuf.Pixbuf.new_from_bytes(GLib.Bytes.new(pixels),
                GdkPixbuf.Colorspace.RGB, False, 8, width, height, width * 3)
        return reply, pixbuf

    def _save(self, directory, pixbuf, orientation, generation):
        with self.generation_lock:
            if generation != self.generation:
                return None, None, None
        temporary = path = error = None
        try:
            turns, mirrored = orientation
            if turns:
                rotations = (GdkPixbuf.PixbufRotation.NONE, GdkPixbuf.PixbufRotation.CLOCKWISE,
                             GdkPixbuf.PixbufRotation.UPSIDEDOWN, GdkPixbuf.PixbufRotation.COUNTERCLOCKWISE)
                pixbuf = pixbuf.rotate_simple(rotations[turns % 4])
            if mirrored:
                pixbuf = pixbuf.flip(True)
            ok, jpeg = pixbuf.save_to_bufferv("jpeg", ["quality"], [str(self.quality())])
            if not ok:
                raise OSError("无法编码扫描结果")
            directory.mkdir(parents=True, exist_ok=True)
            with tempfile.NamedTemporaryFile(prefix=".scan-", suffix=".tmp", dir=str(directory),
                                             delete=False) as file:
                temporary = Path(file.name)
                file.write(jpeg)
            with self.generation_lock:
                if generation == self.generation:
                    path = directory / ("扫描-" + uuid4().hex + ".jpg")
                    temporary.replace(path)
        except (GLib.Error, OSError) as exc:
            path = None
            error = str(exc)
        finally:
            if temporary is not None:
                with suppress(OSError):
                    temporary.unlink()
        try:
            reply, _ = self.worker.exchange("saved", ok=path is not None)
        except OSError as exc:
            return None, path, str(exc)
        return reply, path, error

    def _accept(self, reply):
        old = (self.status, self.countdown)
        self.status, self.countdown = reply["status"], reply["countdown"]
        self.outline, self.needs_enhance = reply["outline"], reply["needs_enhance"]
        if self.status not in SHOW_RESULT:
            self.shown = None
        if old != (self.status, self.countdown):
            if self.status == "rescan":
                self.feedback(f"{self.countdown} 秒后开始下次扫描")
            elif self.status == "finished" and self.last_saved is not None:
                self.feedback("扫描完成，已保存 " + str(self.last_saved))
            else:
                self.feedback(TIPS[self.status])

    def _collect(self):
        if self.future is None:
            return True
        future, action, generation, sample = self.future
        if not future.done():
            return False
        self.future = None
        try:
            result = future.result()
        except (GLib.Error, OSError) as error:
            if generation == self.generation:
                self.stop()
                self.feedback("自动扫描出错：" + str(error))
            return True
        if action == "stop":
            self.worker_running = False
            return True
        registration_error = None
        if action == "save" and result[1] is not None:
            # 模式切换前已保存的文件仍需登记到相册。
            try:
                self.saved(result[1])
            except (GLib.Error, OSError, ValueError) as error:
                registration_error = str(error)
        if generation != self.generation:
            return True
        if action == "poll":
            reply, consumed = result
            if consumed or (sample is not None and self.status == "rescan"
                            and reply["status"] == "prepare"):
                self.seen = sample[0]
            if reply["needs_enhance"]:
                self.shown = sample[1]
        elif action == "enhance":
            reply, pixbuf = result
            if pixbuf is not None:
                self.shown = pixbuf
        elif action == "save":
            reply, path, error = result
            if path is not None:
                self.last_saved = path
        else:
            reply = result
        if reply is not None:
            self._accept(reply)
        else:
            self.worker_running = False
            self.stop()
        if action == "save" and error:
            message = TIPS["save_error"] if path is None else "扫描完成，已保存 " + str(path)
            self.feedback(message + "：" + error)
        elif registration_error:
            self.feedback("已保存 {}，相册登记失败：{}".format(self.last_saved, registration_error))
        return True

    def tick(self):
        if not self._collect():
            return
        if not self.active:
            if self.worker_running:
                self.worker_running = False
                self._submit("stop", self.worker.exchange, "stop")
            return
        sample = self.frame()
        if sample is not None:
            pixbuf = sample[1]
            if (pixbuf.get_width(), pixbuf.get_height()) != self.size:
                self.start(self.mode)
        if self.restart:
            self.restart = False
            self.worker_running = True
            self._submit("start", self._start_worker, self.mode, self.size)
        elif self.needs_enhance:
            self._submit("enhance", self._enhance)
        elif self.status == "saving":
            directory = self.directory() if callable(self.directory) else self.directory
            self._submit("save", self._save, Path(directory), self.shown, self.orientation(),
                         self.generation)
        elif monotonic() >= self.next_poll:
            self.next_poll = monotonic() + 0.075
            fresh = sample if sample is not None and sample[0] != self.seen else None
            self._submit("poll", self._poll, fresh, sample=fresh)


class DeskController:
    """复用 Rust 的全幅校正。后台最多一帧，切换设备或进入扫描时作废迟到的结果。"""

    def __init__(self, executable, store, feedback):
        self.store, self.feedback = store, feedback
        self.worker = _Worker(executable)
        self.executor = ThreadPoolExecutor(max_workers=1, thread_name_prefix="desk")
        self.generation = 0
        self.key = self.corners = self.future = self.reference = None

    def interrupt(self):
        self.generation += 1
        self.reference = None

    def detach(self):
        self.interrupt()
        if self.key is not None and self.worker.process is not None:
            self.executor.submit(self.worker.exchange, "stop")
        self.key = self.corners = None

    def _save(self, corners):
        maps = self.store.settings["desk_calibration"]
        if corners is None:
            maps.pop(self.key, None)
        else:
            maps[self.key] = corners
        self.store.save_settings({"desk_calibration": maps})
        self.corners = corners
        self.feedback("已启用当前分辨率的桌面校正" if corners else "已恢复原画")

    def request(self, reset):
        if not self.key:
            self.feedback("请等待展台返回画面")
            return
        self.interrupt()
        if reset:
            try:
                self._save(None)
                self.executor.submit(self.worker.exchange, "stop")
            except (ValueError, OSError) as error:
                self.feedback(str(error))
        else:
            self.reference = self.generation
            self.feedback("正在检测 A4 纸，请保持静止…")

    def _process(self, pixbuf, reference, corners):
        w, h = pixbuf.get_width(), pixbuf.get_height()
        stride, channels = pixbuf.get_rowstride(), pixbuf.get_n_channels()
        length = (h - 1) * stride + w * channels
        raw = memoryview(pixbuf.get_pixels())[:length]
        if len(raw) != length:
            raise OSError("画面数据不完整")
        reply, data = self.worker.exchange("desk", raw, max_bytes=w*h*3, width=w, height=h,
                                           stride=stride, channels=channels,
                                           reference=reference, corners=corners)
        if data:
            if len(data) != w*h*3:
                raise OSError("校正画面数据不完整")
            pixbuf = GdkPixbuf.Pixbuf.new_from_bytes(GLib.Bytes.new(data),
                      GdkPixbuf.Colorspace.RGB, False, 8, w, h, w*3)
        return reply, pixbuf

    def tick(self, device, fresh):
        if fresh is not None:
            key = "{}@{}x{}".format(device, fresh.get_width(), fresh.get_height())
            if self.key != key:
                self.interrupt()
                self.key = key
                self.corners = self.store.settings["desk_calibration"].get(key)
        result = None
        if self.future is not None and self.future[0].done():
            future, generation = self.future
            self.future = None
            if generation == self.generation:
                try:
                    reply, result = future.result()
                    if reply["error"]:
                        self.reference = None
                        if self.corners and not reply["bytes"]:
                            self.corners = None
                        self.feedback(reply["error"])
                    elif reply["corners"]:
                        self.reference = None
                        self._save(reply["corners"])
                except (ValueError, OSError) as error:
                    self.reference = None
                    if result is None:
                        self.corners = None
                    self.feedback(str(error))
        if self.reference is None and not self.corners:
            return fresh
        if fresh is not None and self.future is None:
            job = self.executor.submit(self._process, fresh, self.reference, self.corners)
            self.future = job, self.generation
        return result if self.corners else fresh

    def close(self):
        self.worker.close()
        self.executor.shutdown(wait=True)
        self.worker.reap()
