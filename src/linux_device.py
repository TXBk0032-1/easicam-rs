"""通过 Linux V4L2 和 hidraw 控制希沃展台。"""

from collections import namedtuple
import errno
import fcntl
from fractions import Fraction
import os
from pathlib import Path
import re
import select
import stat
import struct
import sys
from threading import Condition, Thread
from time import monotonic


BACKLIGHT = 0x0098091C
VIDEO_CLASS = Path("/sys/class/video4linux")
HIDRAW_CLASS = Path("/sys/class/hidraw")
MAX_PREVIEW_AREA = 1920 * 1080
RESERVED_RESOLUTIONS = ((4208, 3120), (3840, 2160), (3264, 2448),
                        (2592, 1944), (1920, 1080))


def usb_device(node):
    """获取设备所属的物理 USB 节点及其标识。"""
    try:
        for parent in node.resolve(strict=True).parents:
            if (parent / "idVendor").is_file():
                vid = (parent / "idVendor").read_text().strip()
                pid = (parent / "idProduct").read_text().strip()
                return parent, (vid + ":" + pid).lower()
    except OSError:
        pass
    return None, None


def open_node(node, flags):
    """打开字符设备，并确认设备编号与 sysfs 一致。"""
    expected = (node / "dev").read_text().strip()
    fd = os.open("/dev/" + node.name, flags | os.O_NONBLOCK | os.O_NOFOLLOW)
    try:
        info = os.fstat(fd)
        actual = "%d:%d" % (os.major(info.st_rdev), os.minor(info.st_rdev))
        if not stat.S_ISCHR(info.st_mode) or actual != expected:
            raise OSError(errno.ENODEV, "设备已断开", node.name)
        return fd
    except OSError:
        os.close(fd)
        raise


# x86_64 和 aarch64 都使用 Linux 通用 ioctl 布局。
# 此处用到的结构只有固定宽度的字段。
def ioctl(fd, kind, number, buf, direction=3):
    request = direction << 30 | len(buf) << 16 | ord(kind) << 8 | number
    fcntl.ioctl(fd, request, buf, True)
    return buf


def v4l2(fd, number, size, *fields):
    buf = bytearray(size)
    struct.pack_into("=" + "I" * len(fields), buf, 0, *fields)
    return ioctl(fd, "V", number, buf)


def enumerate_v4l2(fd, number, size, *fields):
    for index in range(256):
        try:
            yield v4l2(fd, number, size, index, *fields)
        except OSError as error:
            if error.errno in (errno.EINVAL, errno.ENOTTY):
                return
            raise


class CaptureFormat(namedtuple("CaptureFormat", "subtype width height rate")):
    __slots__ = ()

    @property
    def resolution(self):
        return self.width, self.height

    @property
    def area(self):
        return self.width * self.height


def camera_formats(fd):
    for desc in enumerate_v4l2(fd, 2, 64, 1):  # VIDEO_CAPTURE
        subtype = bytes(desc[44:48])
        if subtype not in (b"MJPG", b"YUYV"):
            continue
        pixel_format, = struct.unpack_from("=I", desc, 44)
        for size in enumerate_v4l2(fd, 74, 44, pixel_format):
            size_type, width, height = struct.unpack_from("=III", size, 8)
            if size_type != 1 or not width or not height or width * height > (2**31 - 1) // 4:
                continue
            if subtype == b"YUYV" and width % 2:
                continue
            for interval in enumerate_v4l2(fd, 75, 52, pixel_format, width, height):
                interval_type, numerator, denominator = struct.unpack_from("=III", interval, 16)
                if interval_type == 1 and numerator and denominator:
                    yield CaptureFormat(subtype, width, height, Fraction(denominator, numerator))


def choose_format(formats, resolution=None, prefer_high_frame_rate=True, dynamic=False):
    if not formats:
        return None
    explicit = tuple(resolution) if resolution is not None else None
    available = {item.resolution for item in formats}
    if dynamic:
        explicit = min(available, key=lambda size: (size != (1280, 720),
                                                    size[0] * size[1], size[0]))
        prefer_high_frame_rate = True
    def speed(item):
        return min(item.rate, 20) if prefer_high_frame_rate else 0

    if explicit in available:
        candidates = [item for item in formats if item.resolution == explicit]
    else:
        live = [item for item in formats if item.area <= MAX_PREVIEW_AREA and item.rate >= 10]
        if live:
            size = max(live, key=lambda item: (speed(item), item.area, item.width)).resolution
            candidates = [item for item in live if item.resolution == size]
        else:
            size = next((size for size in RESERVED_RESOLUTIONS if size in available), None)
            if size is None:
                return max(formats, key=lambda item: (item.rate, item.subtype == b"MJPG",
                                                       item.area if prefer_high_frame_rate else -item.area,
                                                       item.width))
            candidates = [item for item in formats if item.resolution == size]
    wanted = Fraction(1, 20 if prefer_high_frame_rate else 10)
    return max(candidates, key=lambda item: (speed(item), item.subtype == b"MJPG",
                                              -abs(1 / item.rate - wanted), item.rate))


BRIGHTNESS = 0x00980900
CONTRAST = 0x00980901
SATURATION = 0x00980902
POWERLINE = 0x00980918
SHARPNESS = 0x0098091B
EXPOSURE_AUTO = 0x009A0901
EXPOSURE_ABSOLUTE = 0x009A0902
FOCUS_AUTO = 0x009A090C


class ControlRange(namedtuple("ControlRange", "minimum maximum step default")):
    __slots__ = ()

    def aligned(self, value):
        step = max(1, self.step)
        value = min(self.maximum, max(self.minimum, value))
        return self.minimum + ((value - self.minimum) // step) * step


class VideoControls:
    def __init__(self, fd):
        self.fd = fd

    def query(self, control):
        try:
            buf = v4l2(self.fd, 36, 68, control)
        except OSError as error:
            if error.errno in (errno.EINVAL, errno.ENOTTY):
                return None
            raise
        minimum, maximum, step, default, flags = struct.unpack_from("=iiiiI", buf, 40)
        if flags & 0x5 or minimum > maximum:  # 禁用或只读
            return None
        return ControlRange(minimum, maximum, step, default)

    def get(self, control):
        buf = v4l2(self.fd, 27, 8, control)
        return struct.unpack_from("=i", buf, 4)[0]

    def put(self, control, value):
        ioctl(self.fd, "V", 28, bytearray(struct.pack("=Ii", control, value)))

    def default(self, control):
        limits = self.query(control)
        if limits is not None:
            self.put(control, limits.default)

    def automatic_exposure(self, enable):
        if not enable:
            self.put(EXPOSURE_AUTO, 1)
            return
        try:
            self.put(EXPOSURE_AUTO, 0)
        except OSError as error:
            if error.errno not in (errno.EINVAL, errno.ERANGE):
                raise
            # 部分 UVC 展台只将光圈优先模式用于自动曝光。
            self.put(EXPOSURE_AUTO, 3)

    def initialize(self):
        failed = []
        for control, name, value in (
            (BRIGHTNESS, "亮度", None),
            (CONTRAST, "对比度", None),
            (SATURATION, "饱和度", None),
            (SHARPNESS, "锐度", None),
            (EXPOSURE_AUTO, "曝光", None),
            (FOCUS_AUTO, "对焦", 1),
            (POWERLINE, "防频闪", 1),
        ):
            try:
                limits = self.query(control)
                if limits is None:
                    continue
                if control == EXPOSURE_AUTO:
                    self.automatic_exposure(True)
                else:
                    self.put(control, limits.default if value is None else value)
            except OSError as error:
                print("{}: {}".format(name, error), file=sys.stderr)
                failed.append(name)
        return failed

    def picture(self, mode, preset):
        if mode == "text":
            brightness, contrast = preset
            for control, value in ((BRIGHTNESS, brightness), (CONTRAST, contrast)):
                limits = self.query(control)
                if limits is not None:
                    self.put(control, limits.aligned(value))
        else:
            for control in (BRIGHTNESS, CONTRAST, SHARPNESS):
                self.default(control)
            if mode == "image":
                self.default(SATURATION)


TOUCH_LED_ON = b"\xaa\xbb\xcc\x03\x02\x01\x00\x01"
TOUCH_LED_OFF = b"\xaa\xbb\xcc\x03\x02\x01\x00\x00"
GET_LAMP = b"\xaa\xbb\xcc\x02"
GET_MCU = b"\xaa\xbb\xcc\x06"
HEARTBEAT = b"\xaa\xbb\xcc\x04\x00"
ACTIONS = {1: "zoom_in", 2: "zoom_out", 3: "minimize", 4: "rotate", 5: "capture"}


def report_lengths(descriptor, report_id):
    """获取指定 HID 报告编号的输入、输出有效载荷长度。"""
    globals_ = (0, 0, 0)  # 大小、数量、报告编号
    stack = []
    bits = {0x80: 0, 0x90: 0}
    index = 0
    while index < len(descriptor):
        prefix = descriptor[index]
        index += 1
        if prefix == 0xFE:  # 长项目
            if index + 2 > len(descriptor):
                break
            index += descriptor[index] + 2
            continue
        length = (0, 1, 2, 4)[prefix & 3]
        if index + length > len(descriptor):
            break
        value = int.from_bytes(descriptor[index:index + length], "little")
        index += length
        tag = prefix & 0xFC
        size, count, identifier = globals_
        if tag == 0x74:
            globals_ = value, count, identifier
        elif tag == 0x94:
            globals_ = size, value, identifier
        elif tag == 0x84:
            globals_ = size, count, value
        elif tag == 0xA4:
            stack.append(globals_)
        elif tag == 0xB4 and stack:
            globals_ = stack.pop()
        elif tag in bits and identifier == report_id:
            bits[tag] += size * count
    return tuple((bits[tag] + 7) // 8 for tag in (0x80, 0x90))


def hid_nodes(usb, root=HIDRAW_CLASS):
    for node in sorted(root.glob("hidraw[0-9]*")):
        if usb_device(node)[0] != usb:
            continue
        try:
            descriptor = (node / "device/report_descriptor").read_bytes()
        except OSError:
            # sysfs 的描述符权限可能比 hidraw 权限严格。
            descriptor = None
        yield node, descriptor


def hid_report_layout(descriptor):
    for report_id in (0xAA, 0):
        input_length, output_length = report_lengths(descriptor, report_id)
        header = bool(report_id)
        if not 5 - header <= input_length <= 4096 or output_length > 4096:
            continue
        if not header and output_length < 9:
            continue
        if 0 < output_length < 9 - header:
            continue
        # hidraw 写入时必须包含报告编号，未编号时写入零。
        return report_id, input_length + header, output_length + 1 if output_length else 0
    return None


def hid_output(report, report_id, output_length):
    if report_id == 0:
        report = b"\x00" + report
    if len(report) > output_length:
        raise ValueError("HID output report is too short")
    return report.ljust(output_length, b"\0")


def hid_event(report):
    if len(report) < 5 or report[:3] != b"\xaa\xbb\xcc":
        return None
    command, subcommand = report[3:5]
    if command == 1 and subcommand in ACTIONS:
        return "action", ACTIONS[subcommand]
    if command == 4 and subcommand == 1:
        return "heartbeat", None
    if command == 2 and len(report) > 9:
        return "light", (report[7] == 1, report[8] if report[8] in (25, 50) else 70)
    if command == 5 and len(report) >= 9:
        return "light", (report[7] == 1, None)
    if command == 6 and len(report) >= 13:
        return "version", report[7:11].hex().upper()
    return None


def next_light(lamp, on, level):
    if lamp == "ThreeLevel":
        return {0: 25, 25: 50, 50: 70, 70: 0}.get(level if on else 0, 0)
    return 0 if on else 50


def paired_usb(video, video_id, hid_id):
    """SC03 只匹配同一非根集线器下唯一的一对功能。"""
    hub = video.parent
    if not re.fullmatch(r"[0-9]+-[0-9]+(?:[.][0-9]+)*", hub.name):
        return None
    groups = {video_id: [], hid_id: []}
    try:
        for child in hub.iterdir():
            if not (child / "idVendor").is_file():
                continue
            key = ":".join((child / name).read_text().strip().lower()
                           for name in ("idVendor", "idProduct"))
            if key in groups:
                groups[key].append(child)
    except OSError:
        return None
    if groups[video_id] == [video] and len(groups[hid_id]) == 1:
        return groups[hid_id][0]
    return None


def open_hid(usb, usb_id):
    for node, descriptor in hid_nodes(usb):
        layout = hid_report_layout(descriptor) if descriptor is not None else None
        if descriptor is not None and layout is None:
            continue
        try:
            fd, writable = open_node(node, os.O_RDWR), True
        except OSError:
            try:
                fd, writable = open_node(node, os.O_RDONLY), False
            except OSError:
                continue
        try:
            bus, vendor, product = struct.unpack("=IHH", ioctl(fd, "H", 3, bytearray(8), 2))
            if bus != 3 or "%04x:%04x" % (vendor, product) != usb_id or usb_device(node)[0] != usb:
                continue
            if descriptor is None:
                count, = struct.unpack("=I", ioctl(fd, "H", 1, bytearray(4), 2))
                if not 0 < count <= 4096:
                    continue
                buf = bytearray(4100)
                struct.pack_into("=I", buf, 0, count)
                ioctl(fd, "H", 2, buf, 2)
                layout = hid_report_layout(buf[4:4 + count])
            if layout is not None:
                match, fd = fd, None
                return match, writable, layout
        except OSError:
            pass
        finally:
            if fd is not None:
                os.close(fd)
    return None


class HidWorker:
    """在同一线程中依次完成每次连接及断开握手。"""

    def __init__(self, event_callback, models):
        self.models = models
        self.callback = event_callback
        self.condition = Condition()
        self.target = None
        self.pending = False
        self.stopped = False
        self.thread = Thread(target=self.run, daemon=True)
        self.thread.start()

    def attach(self, target):
        with self.condition:
            self.target = target
            self.pending = False
            self.condition.notify()

    def toggle(self):
        with self.condition:
            self.pending = True
            self.condition.notify()

    def close(self):
        with self.condition:
            self.target = None
            self.stopped = True
            self.condition.notify()
        self.thread.join(timeout=1)

    def run(self):
        while True:
            with self.condition:
                self.condition.wait_for(lambda: self.stopped or self.target is not None)
                if self.stopped:
                    return
                target = self.target
            _, usb, usb_id = target
            hid_id = "1ff7:%04x" % self.models[usb_id]["hid_pid"]
            if hid_id != usb_id:
                usb = paired_usb(usb, usb_id, hid_id)
            connection = open_hid(usb, hid_id) if usb else None
            if connection is not None:
                try:
                    self.session(target, *connection)
                except OSError as error:
                    print("展台 HID: {}".format(error), file=sys.stderr)
                finally:
                    os.close(connection[0])
            self.callback(target, "ready", False)
            with self.condition:
                if self.target is target:
                    self.pending = False
                    self.condition.wait_for(lambda: self.target is not target, timeout=1)

    def session(self, target, fd, writable, layout):
        report_id, input_length, output_length = layout
        _, _, usb_id = target
        profile = self.models[usb_id]
        writable = writable and output_length > 0
        touched = False

        def send(report):
            data = hid_output(report, report_id, output_length)
            if os.write(fd, data) != len(data):
                raise OSError(errno.EIO, "HID short write")

        lamp_on, lamp_level = False, 0
        last_key, last_time = None, 0
        poller = select.poll()
        poller.register(fd, select.POLLIN)
        try:
            if writable:
                try:
                    send(TOUCH_LED_ON)
                    touched = True
                    if profile["lamp"] != "None":
                        send(GET_LAMP)
                    send(GET_MCU)
                except OSError as error:
                    print("展台 HID: {}".format(error), file=sys.stderr)
                    writable = False
            self.callback(target, "ready", writable)
            while True:
                with self.condition:
                    if self.target is not target:
                        return
                    pending, self.pending = self.pending, False
                if pending and writable and profile["lamp"] != "None":
                    lamp_level = next_light(profile["lamp"], lamp_on, lamp_level)
                    lamp_on = lamp_level > 0
                    send(b"\xaa\xbb\xcc\x02\x02\x02\x00" + bytes((lamp_on, lamp_level)))
                    self.callback(target, "light", lamp_on)
                for _, mask in poller.poll(100):
                    if mask & (select.POLLERR | select.POLLHUP | select.POLLNVAL):
                        return
                    try:
                        report = os.read(fd, input_length)
                    except BlockingIOError:
                        continue
                    if not report:
                        return
                    event = hid_event(report)
                    if profile["lens_cover"] and len(report) >= 9 and report[1:4] == bytes((187, 204, 12)) and report[7] in (0, 1):
                        event = ("action", "cover_open" if report[7] else "cover_closed")
                    if event is None:
                        continue
                    kind, value = event
                    if kind == "action":
                        now = monotonic()
                        debounce = 0.09 if value in ("zoom_in", "zoom_out") else 0.8
                        if value != last_key or now - last_time >= debounce:
                            self.callback(target, kind, value)
                            last_key, last_time = value, now
                    elif kind == "heartbeat" and writable:
                        send(HEARTBEAT)
                    elif kind == "light":
                        lamp_on, level = value
                        if level is not None:
                            lamp_level = level
                        self.callback(target, kind, lamp_on)
                    elif kind == "version":
                        print("展台 MCU " + value, file=sys.stderr)
        finally:
            if touched:
                try:
                    send(TOUCH_LED_OFF)
                except OSError:
                    pass


class DeviceControls:
    """当前 展台的 GTK 控制面板。"""

    def __init__(self, window, status_callback, on_action, models):
        self.models, self.profile = models, {}
        from gi.repository import GLib, Gtk

        self.window, self.status, self.on_action = window, status_callback, on_action
        self.gtk, self.glib = Gtk, GLib
        self.target = None
        self.video = None
        self.formats = []
        self.scene = "image"
        self.dialog = None
        self.lamp_button = None
        self.hid_ready = self.lamp_on = False
        self.hid = None

    def attach(self, device, key=None):
        if (self.target is not None and self.target[0] == device and
                usb_device(VIDEO_CLASS / Path(device).name) == self.target[1:] and
                key == "{}@{}".format(self.target[2], self.target[1].name)):
            return
        self.detach()
        if not device or not re.fullmatch(r"/dev/video[0-9]+", device):
            return
        node = VIDEO_CLASS / Path(device).name
        usb, usb_id = usb_device(node)
        if usb_id not in self.models or key != "{}@{}".format(usb_id, usb.name):
            return
        try:
            fd = open_node(node, os.O_RDWR)
            if usb_device(node) != (usb, usb_id):
                os.close(fd)
                return
        except OSError as error:
            self.status("无法读取展台设置：" + str(error))
            return
        self.target = (device, usb, usb_id)
        self.profile = self.models[usb_id]
        self.video = VideoControls(fd)
        try:
            self.formats = list(camera_formats(fd))
        except OSError as error:
            self.status("无法读取展台分辨率：" + str(error))
        try:
            failed = self.video.initialize()
            if failed:
                self.status("部分展台设置无法初始化：" + "、".join(failed))
        except OSError as error:
            self.status("无法初始化展台设置：" + str(error))
        if self.profile["hid_pid"] is not None:
            self.hid = self.hid or HidWorker(self.hid_event, self.models)
            self.hid.attach(self.target)

    def detach(self):
        self.profile = {}
        if self.dialog is not None:
            self.dialog.destroy()
        self.target = None
        self.hid_ready = self.lamp_on = False
        if self.hid is not None:
            self.hid.attach(None)
        if self.video is not None:
            os.close(self.video.fd)
            self.video = None
        self.formats = []
        self.scene = "image"

    def close(self):
        self.detach()
        if self.hid is not None:
            self.hid.close()
            self.hid = None

    def capture_caps(self, resolution=None, prefer_high_frame_rate=True):
        selected = choose_format(self.formats, resolution, prefer_high_frame_rate or not self.profile.get("rate_setting"),
                                 self.scene == "dynamic")
        if selected is None:
            return None
        media = "image/jpeg" if selected.subtype == b"MJPG" else "video/x-raw,format=YUY2"
        width, height = selected.resolution
        rate = selected.rate
        return f"{media},width={width},height={height},framerate={rate.numerator}/{rate.denominator}"

    def resolutions(self):
        return sorted({item.resolution for item in self.formats},
                      key=lambda size: (size[0] * size[1], size[0]), reverse=True)

    def hid_event(self, target, kind, value):
        def deliver():
            if self.target is target:
                if kind == "action":
                    self.on_action(value)
                elif kind == "ready":
                    self.hid_ready = value
                    self.update_lamp_button()
                elif kind == "light":
                    self.lamp_on = value
                    self.update_lamp_button()
            return False

        self.glib.idle_add(deliver)

    def update_lamp_button(self):
        if self.lamp_button is not None:
            self.lamp_button.set_sensitive(self.hid_ready)
            self.lamp_button.set_label("补光灯（开）" if self.lamp_on else "补光灯（关）")
            if not self.hid_ready:
                self.lamp_button.set_tooltip_text("无法写入展台的 HID 接口")
            else:
                self.lamp_button.set_tooltip_text(None)

    def open(self, *_):
        if self.dialog is not None:
            self.dialog.present()
            return
        if self.video is None:
            self.status("请先连接 展台。")
            return
        Gtk = self.gtk
        dialog = Gtk.Dialog(title="展台控制", transient_for=self.window)
        self.dialog = dialog
        dialog.add_button("关闭", Gtk.ResponseType.CLOSE)
        dialog.connect("response", lambda widget, _: widget.destroy())
        dialog.connect("destroy", self.dialog_closed)
        grid = Gtk.Grid(column_spacing=12, row_spacing=12, margin=16)
        dialog.get_content_area().add(grid)
        row = 0

        def add(label, widget):
            nonlocal row
            grid.attach(Gtk.Label(label=label, xalign=0), 0, row, 1, 1)
            grid.attach(widget, 1, row, 1, 1)
            row += 1

        def attempt(action):
            try:
                action()
                return True
            except OSError as error:
                message = "展台设置失败：" + str(error)
                self.status(message)
                feedback.set_text(message)
                return False

        feedback = Gtk.Label(xalign=0, wrap=True)
        scene = Gtk.ComboBoxText()
        for key, label in (("image", "图像"), ("text", "文本"), ("dynamic", "动态")):
            scene.append(key, label)
        scene.set_active_id(self.scene)
        brightness = None

        def change_scene(widget):
            mode = widget.get_active_id()
            if mode is None:
                return
            if attempt(lambda: self.video.picture(mode, self.profile["text"])):
                old_scene = self.scene
                self.scene = mode
                if brightness is not None:
                    attempt(lambda: brightness.set_value(self.video.get(BRIGHTNESS)))
                if (old_scene == "dynamic") != (mode == "dynamic"):
                    self.on_action("format_changed")

        scene.connect("changed", change_scene)
        if self.profile["text"]:
            add("情景模式", scene)
        try:
            limits = self.video.query(BRIGHTNESS)
            if limits is not None and limits.maximum > limits.minimum:
                brightness = Gtk.SpinButton.new_with_range(limits.minimum, limits.maximum,
                                                           max(1, limits.step))
                brightness.set_snap_to_ticks(True)
                brightness.set_value(self.video.get(BRIGHTNESS))
                brightness.connect("value-changed", lambda spin: attempt(
                    lambda: self.video.put(BRIGHTNESS, spin.get_value_as_int())))
                buttons = Gtk.Box(spacing=8)
                buttons.pack_start(brightness, True, True, 0)
                reset = Gtk.Button(label="自动亮度")
                brightness_default = limits.default

                def reset_brightness(*_):
                    if attempt(lambda: self.video.default(BRIGHTNESS)):
                        brightness.set_value(brightness_default)

                reset.connect("clicked", reset_brightness)
                buttons.pack_start(reset, False, False, 0)
                add("亮度", buttons)
            if self.video.query(FOCUS_AUTO) is not None:
                focus = Gtk.CheckButton(label="自动对焦")
                focus.set_active(bool(self.video.get(FOCUS_AUTO)))
                focus.connect("toggled", lambda widget: attempt(
                    lambda: self.video.put(FOCUS_AUTO, int(widget.get_active()))))
                add("对焦", focus)
            if self.video.query(EXPOSURE_AUTO) is not None:
                auto = Gtk.CheckButton(label="自动曝光")
                auto.set_active(self.video.get(EXPOSURE_AUTO) != 1)
                exposure = None
                limits = self.video.query(EXPOSURE_ABSOLUTE)
                if limits is not None and limits.maximum > limits.minimum:
                    exposure = Gtk.SpinButton.new_with_range(limits.minimum, limits.maximum,
                                                             max(1, limits.step))
                    exposure.set_snap_to_ticks(True)
                    exposure.set_sensitive(not auto.get_active())
                    if not auto.get_active():
                        exposure.set_value(self.video.get(EXPOSURE_ABSOLUTE))
                    exposure.connect("value-changed", lambda spin: attempt(
                        lambda: self.video.put(EXPOSURE_ABSOLUTE, spin.get_value_as_int())))

                def change_exposure(widget):
                    automatic = widget.get_active()
                    if attempt(lambda: self.video.automatic_exposure(automatic)) and exposure is not None:
                        exposure.set_sensitive(not automatic)
                        if not automatic:
                            attempt(lambda: exposure.set_value(self.video.get(EXPOSURE_ABSOLUTE)))

                auto.connect("toggled", change_exposure)
                add("曝光", auto)
                if exposure is not None:
                    add("手动曝光（0.1 毫秒）", exposure)
            if self.video.query(POWERLINE) is not None:
                frequency = Gtk.ComboBoxText()
                for value, label in ((0, "关闭"), (1, "50 Hz"), (2, "60 Hz"), (3, "自动")):
                    try:
                        v4l2(self.video.fd, 37, 44, POWERLINE, value)
                    except OSError:
                        continue
                    frequency.append(str(value), label)
                frequency.set_active_id(str(self.video.get(POWERLINE)))

                def change_frequency(widget):
                    active = widget.get_active_id()
                    if active is not None:
                        attempt(lambda: self.video.put(POWERLINE, int(active)))

                frequency.connect("changed", change_frequency)
                add("防频闪", frequency)
        except OSError as error:
            feedback.set_text("部分展台设置无法读取：" + str(error))

        if self.profile["lamp"] in ("Switch", "ThreeLevel"):
            self.lamp_button = Gtk.Button()
            self.lamp_button.connect("clicked", lambda *_: self.hid.toggle())
            self.update_lamp_button()
            add("照明", self.lamp_button)
        elif self.profile["lamp"] == "VideoProperty":
            lamp = Gtk.Button(label="切换补光灯")
            lamp.connect("clicked", lambda *_: attempt(
                lambda: self.video.put(BACKLIGHT, int(not self.video.get(BACKLIGHT)))))
            add("照明", lamp)
        if self.profile["trapezoid"]:
            tools = Gtk.Box(spacing=6)
            for label, action in (("用 A4 纸校正", "calibrate"), ("恢复原画", "reset_desk")):
                control = Gtk.Button(label=label)
                control.connect("clicked", lambda _, name=action: self.on_action(name))
                tools.pack_start(control, False, False, 0)
            add("梯形校正", tools)
            feedback.set_text("平放整张 A4 纸，四边留空。校正仅用于当前分辨率。")
        grid.attach(feedback, 0, row, 2, 1)
        dialog.show_all()

    def dialog_closed(self, *_):
        self.dialog = None
        self.lamp_button = None
