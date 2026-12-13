"""Linux 展台相册及视频播放。"""

from pathlib import Path
import os
import subprocess
import tempfile
import threading
import time

from gi.repository import GdkPixbuf, GLib, Gst, Gtk


IMAGE_TYPES = {".bmp", ".jfif", ".jpe", ".jpeg", ".jpg", ".png"}
VIDEO_TYPES = {
    ".3gp", ".avi", ".m4v", ".mkv", ".mov", ".mp4", ".mpeg", ".mpg", ".ts", ".webm", ".wmv",
}
MAX_COMPARE = 4
MAX_IMAGE_PIXELS = 100_000_000
LIVE = ("live", None)
ROTATIONS = (None, GdkPixbuf.PixbufRotation.CLOCKWISE, GdkPixbuf.PixbufRotation.UPSIDEDOWN,
             GdkPixbuf.PixbufRotation.COUNTERCLOCKWISE)


def orient_photo(frame, turns, mirror):
    """按 GTK 画布的顺序先旋转、再水平翻转，任意角度至多旋转一次。"""
    rotation = ROTATIONS[turns % 4]
    if rotation is not None:
        frame = frame.rotate_simple(rotation)
    return frame.flip(True) if mirror else frame


def run_whiteboard(executable, *args, timeout=12):
    """拍照与相册共用同一个白板命令入口，路径分别传参，错误信息保留给界面。"""
    result = subprocess.run(
        [executable, *args], check=False, timeout=timeout, stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE, encoding="utf-8", errors="replace",
    )
    if result.returncode:
        raise OSError(result.stderr.strip() or "希沃白板未响应")


def is_video(path):
    return path.suffix.lower() in VIDEO_TYPES


def read_image(path, width, height):
    format_, source_width, source_height = GdkPixbuf.Pixbuf.get_file_info(os.fspath(path))
    if (format_ is None or format_.get_name() not in {"bmp", "jpeg", "png"}
            or min(source_width, source_height) < 1
            or source_width * source_height > MAX_IMAGE_PIXELS):
        raise ValueError("图片格式无效或尺寸过大")
    return GdkPixbuf.Pixbuf.new_from_file_at_scale(
        os.fspath(path), min(width, source_width), min(height, source_height), True
    ).apply_embedded_orientation()


def remove_if_present(path):
    try:
        path.unlink()
    except FileNotFoundError:
        pass


def copy_media(path, directory, cancelled=lambda: False):
    """先写入临时文件，再将其移到独占的新名称。"""
    directory.mkdir(parents=True, exist_ok=True)
    descriptor, filename = tempfile.mkstemp(prefix=".import-", dir=directory)
    temporary = Path(filename)
    try:
        with os.fdopen(descriptor, "wb") as target, path.open("rb") as source:
            while True:
                if cancelled():
                    raise InterruptedError("已取消导入")
                chunk = source.read(1024 * 1024)
                if not chunk:
                    break
                target.write(chunk)
        destination = directory / path.name
        suffix = 2
        while True:
            try:
                with destination.open("xb"):
                    pass
                break
            except FileExistsError:
                destination = directory / f"{path.stem}-{suffix}{path.suffix}"
                suffix += 1
        try:
            os.replace(str(temporary), str(destination))
        except OSError:
            remove_if_present(destination)
            raise
        return destination
    finally:
        remove_if_present(temporary)


def video_pipeline(path, width, height, silent=False):
    player = Gst.ElementFactory.make("playbin")
    if player is None:
        raise RuntimeError("缺少 GStreamer playbin")
    video = Gst.parse_bin_from_description(
        "videoconvert ! videoscale ! "
        f"video/x-raw,width=(int)[1,{width}],height=(int)[1,{height}],"
        "pixel-aspect-ratio=1/1 ! gdkpixbufsink name=gallery_frame post-messages=false",
        True,
    )
    sink = video.get_by_name("gallery_frame")
    player.set_property("uri", path.absolute().as_uri())
    player.set_property("video-sink", video)
    if silent:
        audio = Gst.ElementFactory.make("fakesink")
        if audio is None:
            raise RuntimeError("缺少 GStreamer fakesink")
        player.set_property("audio-sink", audio)
    return player, sink


def video_poster(path, width, height, cancelled=lambda: False):
    player, sink = video_pipeline(path, width, height, silent=True)
    sink.set_property("sync", False)
    bus = player.get_bus()
    try:
        if player.set_state(Gst.State.PLAYING) == Gst.StateChangeReturn.FAILURE:
            raise RuntimeError("无法打开视频")
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            if cancelled():
                raise InterruptedError("已取消加载")
            frame = sink.get_property("last-pixbuf")
            if frame is not None:
                return frame
            message = bus.timed_pop_filtered(
                30 * Gst.MSECOND, Gst.MessageType.ERROR | Gst.MessageType.EOS
            )
            if message and message.type == Gst.MessageType.ERROR:
                raise RuntimeError(message.parse_error()[0].message)
            if message and message.type == Gst.MessageType.EOS:
                frame = sink.get_property("last-pixbuf")
                if frame is not None:
                    return frame
                break
        raise RuntimeError("视频没有可显示的画面")
    finally:
        player.set_state(Gst.State.NULL)


class Media:
    def __init__(self, window, directory, on_sources, status, executable, *,
                 store=None):
        self.window = window
        self.directory = directory if callable(directory) else lambda: Path(directory).absolute()
        self.store = store
        self.on_sources = on_sources
        self.status = status
        self.executable = os.fspath(executable)
        self.closed = False
        self.busy = False
        self.operation = 0
        self.player = None
        self.sink = None
        self.bus = None
        self.bus_handler = None
        self.video_path = None
        self.frame = None
        self.playing = False
        self.timer = 0
        self.seek_timer = 0
        self.last_position_update = 0
        self.updating_position = False
        self.dialog = None
        self.prompt = None
        self.active = []

        self.button = Gtk.Button(label="相册")
        self.button.connect("clicked", self.open)
        self.controls = Gtk.Box(spacing=8)
        self.controls.set_no_show_all(True)
        self.play = Gtk.Button(label="播放")
        self.play.connect("clicked", self._toggle)
        self.position = Gtk.Scale.new_with_range(Gtk.Orientation.HORIZONTAL, 0, 1, 0.1)
        self.position.set_draw_value(False)
        self.position.connect("value-changed", self._seek_later)
        self.position.get_accessible().set_name("播放进度")
        self.clock = Gtk.Label(label="0:00 / 0:00")
        self.volume = Gtk.VolumeButton()
        self.volume.set_value(0.5)
        self.volume.connect("value-changed", self._volume)
        self.controls.pack_start(self.play, False, False, 0)
        self.controls.pack_start(self.position, True, True, 0)
        self.controls.pack_start(self.clock, False, False, 0)
        self.controls.pack_start(self.volume, False, False, 0)
        for widget in self.controls.get_children():
            widget.show()

    def _paths(self):
        if self.store is not None:
            paths = self.store.managed_photos()
        else:
            directory = self.directory()
            paths = directory.iterdir() if directory.is_dir() else ()
        entries = []
        for path in map(Path, paths):
            if path.suffix.lower() not in IMAGE_TYPES | VIDEO_TYPES:
                continue
            try:
                if not path.is_symlink() and path.is_file():
                    entries.append((path.stat().st_mtime_ns, path))
            except FileNotFoundError:
                continue
        entries.sort(reverse=True)
        return [path for _, path in entries]

    def refresh(self):
        if self.dialog is None:
            return
        self.rows.clear()
        try:
            paths = self._paths()
        except OSError as error:
            self._set_status(f"无法读取相册：{error}")
            return
        self.selected = [path for path in self.selected if path in paths]
        for path in paths:
            self.rows.append([path in self.selected, path.name,
                              "视频" if is_video(path) else "照片", os.fspath(path)])
        self._selection_changed()

    def open(self, *_):
        if self.closed or self.dialog is not None:
            return
        dialog = Gtk.Dialog(title="展台相册", transient_for=self.window, modal=True)
        self.dialog = dialog
        dialog.set_default_size(650, 450)
        body = dialog.get_content_area()
        body.set_spacing(8)
        body.set_border_width(10)

        self.rows = Gtk.ListStore(bool, str, str, str)
        view = Gtk.TreeView(model=self.rows)
        toggle = Gtk.CellRendererToggle()
        toggle.connect("toggled", self._select)
        view.append_column(Gtk.TreeViewColumn("选择", toggle, active=0))
        name_column = Gtk.TreeViewColumn("名称", Gtk.CellRendererText(), text=1)
        name_column.set_expand(True)
        view.append_column(name_column)
        view.append_column(Gtk.TreeViewColumn("类型", Gtk.CellRendererText(), text=2))
        view.connect("row-activated", self._row_activated)
        scroll = Gtk.ScrolledWindow()
        scroll.add(view)
        body.pack_start(scroll, True, True, 0)

        self.include_live = Gtk.CheckButton(label="加入直播画面")
        self.include_live.connect("toggled", self._toggle_live)
        body.pack_start(self.include_live, False, False, 0)
        self.dialog_status = Gtk.Label(xalign=0)
        self.dialog_status.set_line_wrap(True)
        body.pack_start(self.dialog_status, False, False, 0)
        self.selected = []

        self.actions = {}
        for label, response in (
            ("导入", 1), ("刷新", 2), ("打开", 3), ("对比", 4),
            ("发到白板", 5), ("删除", 6), ("关闭", Gtk.ResponseType.CLOSE),
        ):
            self.actions[response] = dialog.add_button(label, response)
        self.refresh()
        dialog.show_all()

        try:
            while not self.closed:
                action = dialog.run()
                if action == 1:
                    self._import()
                elif action == 2:
                    self.refresh()
                elif action in (3, 4):
                    paths = self.selected.copy()
                    if action == 4 and self.include_live.get_active():
                        paths.insert(0, None)
                    if paths and self._open_sources(paths, play_video=action == 3):
                        break
                elif action == 5:
                    self._send()
                elif action == 6:
                    self._delete()
                else:
                    break
        finally:
            self.dialog = None
            dialog.destroy()

    def _row_activated(self, _tree, row, _column):
        if self.busy:
            return
        path = Path(self.rows[row][3])
        self.selected = [path]
        for item in self.rows:
            item[0] = item[3] == os.fspath(path)
        self.dialog.response(3)

    def _select(self, _toggle, row):
        item = self.rows[row]
        path = Path(item[3])
        if item[0]:
            self.selected.remove(path)
        elif len(self.selected) + self.include_live.get_active() >= MAX_COMPARE:
            self.dialog_status.set_text("对比最多可选 4 格")
            return
        else:
            self.selected.append(path)
        item[0] = not item[0]
        self._selection_changed()

    def _toggle_live(self, button):
        if button.get_active() and len(self.selected) == MAX_COMPARE:
            button.set_active(False)
            self.dialog_status.set_text("对比最多可选 4 格")
            return
        self._selection_changed()

    def _selection_changed(self):
        count = len(self.selected)
        total = count + self.include_live.get_active()
        self.actions[1].set_sensitive(not self.busy)
        self.actions[3].set_sensitive(count == 1 and not self.busy)
        self.actions[4].set_sensitive(2 <= total <= MAX_COMPARE and not self.busy)
        self.actions[5].set_sensitive(
            count > 0 and not any(map(is_video, self.selected)) and not self.busy
        )
        self.actions[6].set_sensitive(count > 0 and not self.busy)
        self.dialog_status.set_text(f"已选 {total} / {MAX_COMPARE} 格" if total else
                                    "勾选照片或视频，也可双击打开单项")

    def _set_status(self, text):
        self.status(text)
        if self.dialog is not None:
            self.dialog_status.set_text(text)

    def _background(self, message, work, done, failed=None):
        if self.closed or self.busy:
            return False
        self.busy = True
        if self.dialog is not None:
            self._selection_changed()
        self._set_status(message)

        def finish(result, error):
            self.busy = False
            if not self.closed:
                if self.dialog is not None:
                    self._selection_changed()
                if error is not None:
                    if failed is None or failed():
                        self._set_status(str(error))
                else:
                    done(result)
            return False

        def run():
            try:
                result = work()
            except (GLib.Error, OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
                GLib.idle_add(finish, None, error)
            else:
                GLib.idle_add(finish, result, None)

        threading.Thread(target=run, daemon=True).start()
        return True

    def _import(self):
        chooser = Gtk.FileChooserDialog(
            title="导入图片和视频", transient_for=self.dialog, action=Gtk.FileChooserAction.OPEN
        )
        chooser.add_buttons("取消", Gtk.ResponseType.CANCEL, "导入", Gtk.ResponseType.ACCEPT)
        chooser.set_select_multiple(True)
        if self.store is not None:
            root = Path(self.store.settings["photo_dir"])
            if root.is_dir():
                chooser.set_current_folder(str(root))
        files = Gtk.FileFilter()
        files.set_name("图片和视频")
        for suffix in sorted(IMAGE_TYPES | VIDEO_TYPES):
            files.add_pattern("*" + "".join(f"[{c}{c.upper()}]" if c.isalpha() else c for c in suffix))
        chooser.add_filter(files)
        self.prompt = chooser
        try:
            response = chooser.run()
            paths = [Path(name) for name in chooser.get_filenames()]
        finally:
            self.prompt = None
            chooser.destroy()
        if response != Gtk.ResponseType.ACCEPT or not paths:
            return

        self._import_paths(paths)

    def _import_paths(self, paths):
        def cancelled():
            return self.closed

        def work():
            imported = 0
            failed = 0
            detail = ""
            for path in paths:
                if self.closed:
                    break
                try:
                    if is_video(path):
                        video_poster(path, 160, 90, cancelled)
                    elif path.suffix.lower() in IMAGE_TYPES:
                        read_image(path, 160, 160)
                    else:
                        raise ValueError("文件格式不支持")
                    if cancelled():
                        break
                    destination = copy_media(path, self.directory(), cancelled)
                    try:
                        if cancelled():
                            raise InterruptedError("已取消导入")
                        if self.store is not None:
                            self.store.register_photo(destination, photo_root=destination.parent.parent)
                    except (OSError, ValueError, RuntimeError):
                        remove_if_present(destination)
                        raise
                    imported += 1
                except (GLib.Error, OSError, ValueError, RuntimeError) as error:
                    failed += 1
                    if failed == 1:
                        detail = f"{path.name}：{error}"
            return imported, failed, detail

        def done(result):
            imported, failed, detail = result
            self.refresh()
            text = f"已导入 {imported} 项"
            if failed:
                text += f"，{failed} 项失败（{detail}）"
            self._set_status(text)

        return self._background("正在导入图片和视频…", work, done)

    def _delete(self):
        paths = self.selected.copy()
        if not paths:
            return
        confirm = Gtk.MessageDialog(
            transient_for=self.dialog, modal=True, message_type=Gtk.MessageType.QUESTION,
            buttons=Gtk.ButtonsType.NONE, text=f"删除所选的 {len(paths)} 项？",
        )
        confirm.format_secondary_text("文件将从展台相册和磁盘删除。")
        confirm.add_buttons("取消", Gtk.ResponseType.CANCEL, "删除", Gtk.ResponseType.ACCEPT)
        confirm.set_default_response(Gtk.ResponseType.CANCEL)
        self.prompt = confirm
        try:
            response = confirm.run()
        finally:
            self.prompt = None
            confirm.destroy()
        if response != Gtk.ResponseType.ACCEPT:
            return
        removed = []
        errors = []
        for path in paths:
            try:
                if self.store is None:
                    remove_if_present(path)
                elif not self.store.delete_photo(path):
                    errors.append(f"{path.name}：文件已变更")
                    continue
                removed.append(path)
            except (OSError, ValueError, RuntimeError) as error:
                errors.append(f"{path.name}：{error}")
        if any(path in self.active for path in removed):
            self.show_live()
        self.refresh()
        text = f"已删除 {len(removed)} 项"
        if errors:
            text += f"，{len(errors)} 项失败（{errors[0]}）"
        self._set_status(text)

    def _send(self):
        paths = [os.fspath(path) for path in self.selected if not is_video(path)]
        if not paths:
            return

        def work():
            try:
                run_whiteboard(self.executable, "whiteboard-send", *paths, timeout=8)
            except OSError as error:
                raise RuntimeError(f"发送到白板失败：{error}") from error

        self._background("正在发送到白板…", work,
                         lambda _: self._set_status("已发送到白板"))

    def _open_sources(self, paths, play_video, restore=False):
        if self.closed or self.busy:
            return False
        compare = len(paths) > 1
        self.operation += 1
        operation = self.operation
        if play_video and not compare and is_video(paths[0]):
            try:
                self._start_video(paths[0])
            except (GLib.Error, OSError, ValueError, RuntimeError) as error:
                self._set_status(f"无法播放视频：{error}")
                return False
            return True

        def cancelled():
            return self.closed or operation != self.operation

        def work():
            width, height = (1280, 720) if compare else (2560, 1440)
            sources = []
            for path in paths:
                if cancelled():
                    raise InterruptedError("已取消加载")
                if path is None:
                    sources.append(LIVE)
                    continue
                frame = (video_poster(path, width, height, cancelled) if is_video(path)
                         else read_image(path, width, height))
                sources.append((os.fspath(path), frame))
            return sources

        def done(sources):
            if cancelled():
                return
            self._stop_video()
            self.active = [path for path in paths if path is not None]
            self.on_sources(sources)
            self._set_status("对比教学" if compare else paths[0].name)

        def failed():
            if cancelled():
                return False
            if restore:
                self.show_live()
            return True

        return self._background("正在加载画面…", work, done, failed)

    def restore(self, keys):
        try:
            known = set(self._paths())
        except OSError as error:
            self.show_live()
            self._set_status(f"无法读取相册：{error}")
            return False
        paths = []
        for key in keys[:MAX_COMPARE]:
            path = None if key == "live" else Path(key)
            if (path is None or path in known) and path not in paths:
                paths.append(path)
        if not paths or paths == [None]:
            self.show_live()
            return False
        return self._open_sources(paths, play_video=False, restore=True)

    def show_live(self, *_):
        self.operation += 1
        self._stop_video()
        self.active = []
        self.on_sources([LIVE])
        self._set_status("直播画面")

    def close(self, *_):
        self.closed = True
        if self.prompt is not None:
            self.prompt.response(Gtk.ResponseType.CANCEL)
        if self.dialog is not None:
            self.dialog.response(Gtk.ResponseType.CLOSE)
        self._stop_video()

    def _start_video(self, path):
        player, sink = video_pipeline(path, 1280, 720)
        self._stop_video()
        self.player, self.sink = player, sink
        self.video_path = path
        self.active = [path]
        self.bus = player.get_bus()
        self.bus.add_signal_watch()
        self.bus_handler = self.bus.connect("message", self._video_event)
        player.set_property("volume", self.volume.get_value())
        if player.set_state(Gst.State.PLAYING) == Gst.StateChangeReturn.FAILURE:
            self.show_live()
            raise RuntimeError("无法打开视频")
        self.playing = True
        self.play.set_label("暂停")
        self.controls.show()
        self.timer = GLib.timeout_add(33, self._video_tick)
        self._set_status(path.name)

    def _stop_video(self):
        if self.timer:
            GLib.source_remove(self.timer)
            self.timer = 0
        if self.seek_timer:
            GLib.source_remove(self.seek_timer)
            self.seek_timer = 0
        if self.player is not None:
            self.bus.disconnect(self.bus_handler)
            self.bus.remove_signal_watch()
            self.player.set_state(Gst.State.NULL)
        self.player = self.sink = self.bus = self.video_path = self.frame = None
        self.playing = False
        self.last_position_update = 0
        self.controls.hide()

    def _video_event(self, bus, message):
        if bus != self.bus:
            return
        if message.type == Gst.MessageType.ERROR:
            detail = message.parse_error()[0].message
            self.show_live()
            self._set_status(f"无法播放视频：{detail}")
        elif message.type == Gst.MessageType.EOS:
            self.player.set_state(Gst.State.PAUSED)
            self.player.seek_simple(Gst.Format.TIME, Gst.SeekFlags.FLUSH | Gst.SeekFlags.KEY_UNIT, 0)
            self.playing = False
            self.play.set_label("播放")

    def _toggle(self, *_):
        if self.player is None:
            return
        self.playing = not self.playing
        self.player.set_state(Gst.State.PLAYING if self.playing else Gst.State.PAUSED)
        self.play.set_label("暂停" if self.playing else "播放")

    def _seek_later(self, scale):
        if self.player is None or self.updating_position:
            return
        if self.seek_timer:
            GLib.source_remove(self.seek_timer)
        self.seek_timer = GLib.timeout_add(120, self._seek, scale.get_value())

    def _seek(self, seconds):
        self.seek_timer = 0
        if self.player is not None:
            self.player.seek_simple(
                Gst.Format.TIME, Gst.SeekFlags.FLUSH | Gst.SeekFlags.KEY_UNIT,
                int(seconds * Gst.SECOND),
            )
        return False

    def _volume(self, _widget, value):
        if self.player is not None:
            self.player.set_property("volume", value)

    @staticmethod
    def _time(seconds):
        minutes, seconds = divmod(max(int(seconds), 0), 60)
        return f"{minutes}:{seconds:02d}"

    def _video_tick(self):
        frame = self.sink.get_property("last-pixbuf")
        if frame is not None and frame != self.frame:
            self.frame = frame
            self.on_sources([(os.fspath(self.video_path), frame)])
        now = time.monotonic()
        if not self.seek_timer and now - self.last_position_update >= 0.25:
            self.last_position_update = now
            known, duration = self.player.query_duration(Gst.Format.TIME)
            ready, position = self.player.query_position(Gst.Format.TIME)
            self.position.set_sensitive(known and duration > 0)
            if known and ready and duration > 0:
                self.updating_position = True
                self.position.set_range(0, duration / Gst.SECOND)
                self.position.set_value(position / Gst.SECOND)
                self.updating_position = False
                self.clock.set_text(f"{self._time(position / Gst.SECOND)} / "
                                    f"{self._time(duration / Gst.SECOND)}")
        return True
