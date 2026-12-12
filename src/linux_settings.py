"""Linux configuration, managed-photo retention, and crash recovery."""

from copy import deepcopy
from datetime import date, datetime
import errno
import math
import json
import os
from pathlib import Path
import stat
import sys
import tempfile
import threading
import uuid


_SETTINGS_LIMIT = 1024 * 1024
_REGISTRY_LIMIT = 16 * 1024 * 1024
_RECOVERY_LIMIT = 64 * 1024 * 1024
_DEFAULT_RETENTION = 180
_AUTOSTART_NAME = "easicam-resident.desktop"
_AUTOSTART_ENTRY = ("[Desktop Entry]\n"
                    "Type=Application\n"
                    "Name=EasiCam Resident\n"
                    "Name[zh_CN]=EasiCam 展台常驻服务\n"
                    "TryExec=easicam\n"
                    "Exec=easicam resident\n"
                    "Terminal=false\n"
                    "X-EasiCam-Owned=true\n").encode("utf-8")


def _config_directory():
    xdg = Path(os.environ.get("XDG_CONFIG_HOME", ""))
    return (xdg if xdg.is_absolute() else Path.home() / ".config") / "easicam"


def _read_json(path, limit):
    try:
        with path.open("rb") as stream:
            data = stream.read(limit + 1)
    except FileNotFoundError:
        return None
    if len(data) > limit:
        raise ValueError("文件过大")
    return json.loads(data.decode("utf-8"))


def _sync_directory(path):
    descriptor = os.open(str(path), os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(descriptor)
    finally:
        os.close(descriptor)


def _write_json(path, value, limit):
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    descriptor, temporary = tempfile.mkstemp(prefix="." + path.name + "-", dir=str(path.parent))
    try:
        with os.fdopen(descriptor, "wb") as stream:
            total = 0
            encoder = json.JSONEncoder(separators=(",", ":"), allow_nan=False)
            for fragment in encoder.iterencode(value):
                chunk = fragment.encode("utf-8")
                total += len(chunk)
                if total > limit:
                    raise ValueError("文件过大")
                stream.write(chunk)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, str(path))
        _sync_directory(path.parent)
    finally:
        try:
            os.unlink(temporary)
        except FileNotFoundError:
            pass


def _resolution(value):
    if (isinstance(value, (list, tuple)) and len(value) == 2
            and all(type(size) is int and 1 <= size <= 16384 for size in value)):
        return list(value)
    return None


def _retention(value):
    return type(value) is int and 1 <= value <= 36500


def _file_identity(info):
    return [info.st_dev, info.st_ino, info.st_ctime_ns, info.st_size]


def _directory_identity(info):
    return [info.st_dev, info.st_ino]


def _absolute_path(value):
    return isinstance(value, str) and "\0" not in value and Path(value).is_absolute()


def video_settings(settings, key):
    profiles = settings.get("video_profiles", {})
    if key in profiles:
        return profiles[key]
    if not profiles and settings.get("camera_device") in (key, None):
        return settings
    return {"resolution": None, "prefer_high_frame_rate": True}


class SettingsStore:
    """Persistence shared by the window and its background file operations."""

    def __init__(self, default_photo_dir, root=None):
        self.root = Path(root) if root is not None else _config_directory()
        self._settings_path = self.root / "settings.json"
        self._registry_path = self.root / "managed-photos.json"
        self._recovery_path = self.root / "recovery.json"
        self._autostart_path = self.root.parent / "autostart" / _AUTOSTART_NAME
        self._lock = threading.RLock()
        self._session_id = uuid.uuid4().hex
        self._defaults = {
            "photo_dir": str(Path(default_photo_dir).expanduser().absolute()),
            "retention_days": _DEFAULT_RETENTION,
            "camera_device": None,
            "video_profiles": {},
            "desk_calibration": {},
            "resolution": None,
            "prefer_high_frame_rate": True,
            "appearance": "light",
            "jpeg_quality": 95,
        }
        self._settings = self._normalize_settings(self._load(self._settings_path, _SETTINGS_LIMIT))
        registry = self._load(self._registry_path, _REGISTRY_LIMIT)
        self._registry = registry if isinstance(registry, dict) else {}

    @staticmethod
    def _load(path, limit):
        try:
            return _read_json(path, limit)
        except (OSError, ValueError, RecursionError) as error:
            print("无法读取 {}：{}".format(path, error), file=sys.stderr)
            return None

    def _normalize_settings(self, raw):
        result = self._defaults.copy()
        if not isinstance(raw, dict):
            return result
        quality = raw.get("jpeg_quality")
        if type(quality) is int and quality in (75, 90, 95, 100):
            result["jpeg_quality"] = quality
        directory = raw.get("photo_dir")
        if _absolute_path(directory):
            result["photo_dir"] = directory
        days = raw.get("retention_days", _DEFAULT_RETENTION)
        if days is None or _retention(days):
            result["retention_days"] = days
        device = raw.get("camera_device")
        if isinstance(device, str) and device and "\0" not in device:
            result["camera_device"] = device
        result["resolution"] = _resolution(raw.get("resolution"))
        rate = raw.get("prefer_high_frame_rate")
        if isinstance(rate, bool):
            result["prefer_high_frame_rate"] = rate
        maps = raw.get("desk_calibration")
        if isinstance(maps, dict):
            result["desk_calibration"] = {
                key: points for key, points in maps.items()
                if isinstance(key, str) and isinstance(points, list) and len(points) == 4
                and all(isinstance(p, list) and len(p) == 2
                        and all(type(x) in (float, int) and 0 <= x <= 8192 and math.isfinite(x)
                                for x in p) for p in points)}
        profiles = raw.get("video_profiles")
        if isinstance(profiles, dict):
            result["video_profiles"] = {
                key: {"resolution": _resolution(pref.get("resolution")),
                      "prefer_high_frame_rate": pref.get("prefer_high_frame_rate") is not False}
                for key, pref in profiles.items()
                if isinstance(key, str) and key and isinstance(pref, dict)}
        if not result["video_profiles"] and result["camera_device"]:
            result["video_profiles"] = {result["camera_device"]: {
                "resolution": result["resolution"], "prefer_high_frame_rate": result["prefer_high_frame_rate"]}}
        appearance = raw.get("appearance")
        if appearance in ("light", "dark", "system"):
            result["appearance"] = appearance
        return result

    @property
    def settings(self):
        with self._lock:
            return deepcopy(self._settings)

    def save_settings(self, settings):
        with self._lock:
            updated = self._settings.copy()
            updated.update(settings)
            if not _absolute_path(updated["photo_dir"]):
                raise ValueError("请选择绝对路径的照片目录。")
            days = updated["retention_days"]
            if days is not None and not _retention(days):
                raise ValueError("照片保留天数须在 1 到 36500 天之间。")
            normalized = self._normalize_settings(updated)
            autostart = settings.get("autostart")
            if autostart is not None and not isinstance(autostart, bool):
                raise ValueError("登录启动设置必须为开启或关闭。")
            previous_autostart = self.autostart_enabled() if autostart is not None else None
            if autostart != previous_autostart:
                self.set_autostart(autostart)
            try:
                _write_json(self._settings_path, normalized, _SETTINGS_LIMIT)
            except (OSError, ValueError):
                if autostart != previous_autostart:
                    try:
                        self.set_autostart(previous_autostart)
                    except OSError as error:
                        print("无法恢复登录启动设置：{}".format(error), file=sys.stderr)
                raise
            self._settings = normalized

    def _owns_autostart(self, directory):
        try:
            entry = os.open(_AUTOSTART_NAME, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK,
                            dir_fd=directory)
        except OSError as error:
            if error.errno in (errno.ENOENT, errno.ELOOP):
                return False
            raise
        with os.fdopen(entry, "rb") as stream:
            info = os.fstat(stream.fileno())
            if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
                return False
            return stream.read(len(_AUTOSTART_ENTRY) + 1) == _AUTOSTART_ENTRY

    def autostart_enabled(self):
        """Read the desktop entry, which is the source of truth for login startup."""
        with self._lock:
            try:
                directory = os.open(str(self._autostart_path.parent),
                                    os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
            except OSError:
                return False
            try:
                return self._owns_autostart(directory)
            except OSError:
                return False
            finally:
                os.close(directory)

    def set_autostart(self, enabled):
        """Create or remove this application's own XDG login entry."""
        if not isinstance(enabled, bool):
            raise ValueError("登录启动设置必须为开启或关闭。")
        with self._lock:
            folder = self._autostart_path.parent
            if enabled:
                folder.mkdir(mode=0o700, parents=True, exist_ok=True)
            try:
                directory = os.open(str(folder), os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
            except FileNotFoundError:
                return
            try:
                owned = self._owns_autostart(directory)
                if owned == enabled:
                    return
                if enabled:
                    temporary = ".easicam-" + uuid.uuid4().hex
                    descriptor = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL,
                                         0o600, dir_fd=directory)
                    try:
                        with os.fdopen(descriptor, "wb") as stream:
                            stream.write(_AUTOSTART_ENTRY)
                            stream.flush()
                            os.fsync(stream.fileno())
                        os.link(temporary, _AUTOSTART_NAME, src_dir_fd=directory,
                                dst_dir_fd=directory, follow_symlinks=False)
                    finally:
                        os.unlink(temporary, dir_fd=directory)
                else:
                    os.unlink(_AUTOSTART_NAME, dir_fd=directory)
                os.fsync(directory)
            finally:
                os.close(directory)

    def photo_directory(self):
        return Path(self.settings["photo_dir"]) / date.today().isoformat()

    def managed_photo_roots(self):
        with self._lock:
            current = Path(self._settings["photo_dir"])
            return tuple(dict.fromkeys([current, *map(Path, self._photo_roots())]))

    def _photo_roots(self):
        roots = self._registry.get("roots")
        return [path for path in roots if _absolute_path(path)] if isinstance(roots, list) else []

    def _photos(self):
        photos = self._registry.get("photos")
        return photos if isinstance(photos, dict) else {}

    def register_photo(self, path, photo_root=None):
        """Record a new file created by capture/import, after its final write."""
        with self._lock:
            root = Path(photo_root or self._settings["photo_dir"]).resolve()
            path = Path(path).absolute()
            directory = path.parent.resolve()
            if directory.parent != root:
                raise ValueError("照片不在已管理的日期目录内。")
            day = datetime.strptime(directory.name, "%Y-%m-%d").date()
            if day.isoformat() != directory.name:
                raise ValueError("照片日期目录必须使用 YYYY-MM-DD 格式。")
            path = directory / path.name
            info = path.lstat()
            if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
                raise ValueError("照片必须是展台新建的普通文件。")
            photos = self._photos().copy()
            roots = self._photo_roots()
            if str(root) not in roots:
                roots.append(str(root))
            photos[str(path)] = {
                "created": date.today().isoformat(),
                "file": _file_identity(info),
                "directory": _directory_identity(directory.stat()),
            }
            registry = dict(self._registry, photos=photos, roots=roots)
            _write_json(self._registry_path, registry, _REGISTRY_LIMIT)
            self._registry = registry

    @staticmethod
    def _with_registered_photo(path, record, remove=False):
        # Pin and verify the original directory before operating on the name.
        # File identity includes ctime, so a replacement or edit is kept.
        flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
        descriptor = os.open(str(path.parent), flags)
        try:
            if _directory_identity(os.fstat(descriptor)) != record.get("directory"):
                return False
            info = os.stat(path.name, dir_fd=descriptor, follow_symlinks=False)
            matched = (stat.S_ISREG(info.st_mode) and info.st_nlink == 1
                       and _file_identity(info) == record.get("file"))
            if matched and remove:
                os.unlink(path.name, dir_fd=descriptor)
            return matched
        finally:
            os.close(descriptor)

    def managed_photos(self):
        """List available registered files with unchanged identities."""
        with self._lock:
            paths = []
            for filename, record in self._photos().items():
                if not _absolute_path(filename) or not isinstance(record, dict):
                    continue
                path = Path(filename)
                try:
                    if self._with_registered_photo(path, record):
                        paths.append(path)
                except OSError:
                    continue
            return tuple(paths)

    def delete_photo(self, path):
        """Delete a known, unchanged photo after explicit confirmation."""
        path = Path(path).absolute()
        path = path.parent.resolve() / path.name
        filename = str(path)
        with self._lock:
            record = self._photos().get(filename)
            if not isinstance(record, dict) or not self._with_registered_photo(path, record, remove=True):
                return False
            photos = self._photos().copy()
            photos.pop(filename)
            registry = dict(self._registry, photos=photos)
            _write_json(self._registry_path, registry, _REGISTRY_LIMIT)
            self._registry = registry
            return True

    def cleanup_photos(self, protected_paths=(), today=None):
        """Apply local-calendar retention to registered files only."""
        today = today or date.today()
        today_key = today.isoformat()
        protected = {str(Path(path).resolve()) for path in protected_paths}
        removed = 0
        with self._lock:
            last_day = self._registry.get("observed_day")
            if isinstance(last_day, str) and today_key < last_day:
                return removed
            days = self._settings["retention_days"]
            photos = self._photos().copy()
            if days is not None:
                for filename, record in self._photos().items():
                    if (not _absolute_path(filename) or filename in protected
                            or not isinstance(record, dict)):
                        continue
                    try:
                        created = datetime.strptime(record["created"], "%Y-%m-%d").date()
                    except (KeyError, TypeError, ValueError):
                        continue
                    if (today - created).days < days:
                        continue
                    path = Path(filename)
                    try:
                        if self._with_registered_photo(path, record, remove=True):
                            photos.pop(filename)
                            removed += 1
                    except FileNotFoundError:
                        # A disconnected volume may contain the photo. Keep the
                        # record unless its original directory is accessible.
                        try:
                            original_dir = _directory_identity(path.parent.lstat())
                        except OSError:
                            continue
                        if original_dir == record.get("directory"):
                            photos.pop(filename)
                    except OSError as error:
                        print("无法清理 {}：{}".format(path, error), file=sys.stderr)
            registry = dict(self._registry, photos=photos, observed_day=today_key)
            if registry != self._registry:
                _write_json(self._registry_path, registry, _REGISTRY_LIMIT)
                self._registry = registry
        return removed

    def save_recovery(self, payload):
        with self._lock:
            now = datetime.now().astimezone()
            record = {"version": 1, "unclean": True, "session_id": self._session_id,
                      "activity": now.timestamp(), "day": now.date().isoformat(), "payload": payload}
            _write_json(self._recovery_path, record, _RECOVERY_LIMIT)

    def load_recovery(self):
        """Return the last unclean same-day snapshot and its local activity time."""
        with self._lock:
            record = self._load(self._recovery_path, _RECOVERY_LIMIT)
            if isinstance(record, dict):
                try:
                    activity = datetime.fromtimestamp(record["activity"]).astimezone()
                    if (record.get("version") == 1 and record.get("unclean") is True
                            and record.get("day") == date.today().isoformat() == activity.date().isoformat()
                            and isinstance(record.get("session_id"), str) and record["session_id"]
                            and isinstance(record["payload"], dict)):
                        self._session_id = record["session_id"]
                        return activity, record["payload"]
                except (KeyError, TypeError, ValueError, OSError, OverflowError):
                    pass
            try:
                self.clear_recovery()
            except OSError as error:
                print("无法清除恢复记录：{}".format(error), file=sys.stderr)
            return None

    def clear_recovery(self):
        with self._lock:
            self._session_id = uuid.uuid4().hex
            try:
                self._recovery_path.unlink()
            except FileNotFoundError:
                return
            _sync_directory(self.root)


def _text_dialog(Gtk, parent, title, body, message_type=None):
    dialog = Gtk.MessageDialog(transient_for=parent, modal=True,
                               message_type=message_type or Gtk.MessageType.INFO,
                               buttons=Gtk.ButtonsType.CLOSE, text=title)
    dialog.format_secondary_text(body)
    try:
        dialog.run()
    finally:
        dialog.destroy()


def show_settings(Gtk, parent, store, devices=(), resolutions=(), models=None):
    """Edit settings and return whether the user saved the form."""
    settings = store.settings
    dialog = Gtk.Dialog(title="设置", transient_for=parent, modal=True)
    dialog.add_button("取消", Gtk.ResponseType.CANCEL)
    dialog.add_button("保存", Gtk.ResponseType.OK)
    dialog.set_default_response(Gtk.ResponseType.OK)
    dialog.set_default_size(520, -1)
    grid = Gtk.Grid(column_spacing=16, row_spacing=12, margin=18)
    dialog.get_content_area().add(grid)

    def row(index, label, control):
        caption = Gtk.Label(label=label, xalign=0)
        grid.attach(caption, 0, index, 1, 1)
        control.set_hexpand(True)
        control.set_size_request(-1, 40)
        grid.attach(control, 1, index, 1, 1)

    directory = Gtk.Entry(text=settings["photo_dir"], width_chars=26)
    browse = Gtk.Button(label="选择…")
    folder = Gtk.Box(spacing=6)
    folder.pack_start(directory, True, True, 0)
    folder.pack_start(browse, False, False, 0)
    row(0, "照片目录", folder)

    def choose_directory(*_):
        chooser = Gtk.FileChooserDialog(title="选择照片目录", transient_for=dialog,
                                        action=Gtk.FileChooserAction.SELECT_FOLDER)
        chooser.add_button("取消", Gtk.ResponseType.CANCEL)
        chooser.add_button("选择", Gtk.ResponseType.OK)
        chooser.set_current_folder(directory.get_text())
        try:
            if chooser.run() == Gtk.ResponseType.OK:
                directory.set_text(chooser.get_filename())
        finally:
            chooser.destroy()

    browse.connect("clicked", choose_directory)
    retention_enabled = Gtk.CheckButton(label="按保留天数自动清理")
    retention_enabled.set_active(settings["retention_days"] is not None)
    row(1, "自动清理", retention_enabled)
    retention_days = Gtk.SpinButton.new_with_range(1, 36500, 1)
    retention_days.set_value(settings["retention_days"] or _DEFAULT_RETENTION)
    retention_days.set_sensitive(retention_enabled.get_active())
    retention_enabled.connect("toggled", lambda button: retention_days.set_sensitive(button.get_active()))
    row(2, "照片保留天数", retention_days)

    device = Gtk.ComboBoxText()
    device.append("", "自动选择")
    known_devices = dict(devices)
    for identifier, label in known_devices.items():
        device.append(identifier, label)
    preferred_device = settings["camera_device"]
    if preferred_device and preferred_device not in known_devices:
        device.append(preferred_device, "上次选择的展台（未连接）")
    device.set_active_id(preferred_device or "")
    row(3, "展台", device)

    resolution = Gtk.ComboBoxText()
    row(4, "采集分辨率", resolution)

    rate = Gtk.CheckButton(label="优先使用较高帧率")

    def selected_key():
        return device.get_active_id() or next(iter(known_devices), None)

    def populate_resolutions(*_):
        resolution.remove_all()
        resolution.append("", "自动选择")
        choices = resolutions(device.get_active_id() or None) if callable(resolutions) else resolutions
        sizes = [tuple(size) for size in choices if _resolution(size)]
        key = selected_key()
        profile = video_settings(settings, key)
        adjustable = models is None or bool(key and models.get(key.split("@")[0], {}).get("rate_setting"))
        rate.set_sensitive(adjustable)
        rate.set_active(not adjustable or profile["prefer_high_frame_rate"])
        preferred = tuple(profile["resolution"] or [])
        if preferred and preferred not in sizes:
            sizes.append(preferred)
        for width, height in dict.fromkeys(sizes):
            resolution.append("{}x{}".format(width, height), "{} × {}".format(width, height))
        resolution.set_active_id("{}x{}".format(*preferred) if preferred else "")

    populate_resolutions()
    device.connect("changed", populate_resolutions)
    row(5, "采集帧率", rate)

    appearance = Gtk.ComboBoxText()
    for identifier, label in (("system", "跟随系统"), ("light", "浅色"), ("dark", "深色")):
        appearance.append(identifier, label)
    appearance.set_active_id(settings["appearance"])
    row(6, "外观", appearance)

    autostart = Gtk.CheckButton(label="登录后在后台启动展台服务")
    autostart.set_active(store.autostart_enabled())
    row(7, "登录启动", autostart)
    quality = Gtk.ComboBoxText()
    for q, label in ((75, "节省空间"), (90, "标准"), (95, "高清（推荐）"), (100, "最高")):
        quality.append(str(q), f"{label}  {q}")
    quality.set_active_id(str(settings["jpeg_quality"]))
    row(8, "拍摄选项 · JPEG 画质", quality)

    dialog.show_all()
    try:
        while dialog.run() == Gtk.ResponseType.OK:
            resolution_key = resolution.get_active_id()
            updated = {
                "photo_dir": directory.get_text(),
                "retention_days": retention_days.get_value_as_int() if retention_enabled.get_active() else None,
                "camera_device": device.get_active_id() or None,
                "resolution": list(map(int, resolution_key.split("x"))) if resolution_key else None,
                "prefer_high_frame_rate": rate.get_active(),
                "appearance": appearance.get_active_id(),
                "jpeg_quality": int(quality.get_active_id()),
                "autostart": autostart.get_active(),
            }
            if selected_key():
                profiles = settings["video_profiles"].copy()
                profiles[selected_key()] = {k: updated[k] for k in ("resolution", "prefer_high_frame_rate")}
                updated["video_profiles"] = profiles
            try:
                store.save_settings(updated)
            except (OSError, ValueError) as error:
                _text_dialog(Gtk, dialog, "无法保存设置", str(error), Gtk.MessageType.ERROR)
                continue
            return True
        return False
    finally:
        dialog.destroy()


def choose_recovery(Gtk, parent, activity):
    dialog = Gtk.MessageDialog(transient_for=parent, modal=True,
                               message_type=Gtk.MessageType.QUESTION,
                               text="恢复上次会话？")
    dialog.format_secondary_text("上次活动时间：{}".format(activity.strftime("%Y-%m-%d %H:%M")))
    dialog.add_button("开始新会话", Gtk.ResponseType.CANCEL)
    dialog.add_button("恢复上次会话", Gtk.ResponseType.OK)
    dialog.set_default_response(Gtk.ResponseType.CANCEL)
    dialog.get_widget_for_response(Gtk.ResponseType.CANCEL).grab_focus()
    try:
        return dialog.run() == Gtk.ResponseType.OK
    finally:
        dialog.destroy()


def show_help(Gtk, parent):
    body = ("画面：在选择模式下拖动画面，双指或滚轮缩放。\n\n"
            "批注：用笔在画面上标记，用橡皮擦除，可撤销批注操作。\n\n"
            "照片：拍摄或导入照片，从图库打开照片或加入对比。\n\n"
            "重连：展台拔插后，可使用重连重新打开设备。\n\n"
            "结束会话：关闭窗口会结束本次会话，已拍照片继续按保留设置保存。\n\n"
            "设备诊断：在终端运行 easicam diagnose。")
    _text_dialog(Gtk, parent, "视频展台帮助", body)


def show_about(Gtk, parent, version=None):
    dialog = Gtk.AboutDialog(transient_for=parent, modal=True, program_name="EasiCam",
                             comments="视频展台 · Linux 实验版")
    if version:
        dialog.set_version(version)
    try:
        dialog.run()
    finally:
        dialog.destroy()
