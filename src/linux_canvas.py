"""Linux 触控画布、独立批注与画面变换。"""

from collections import OrderedDict, deque
from math import hypot, isfinite, pi
from time import monotonic

import cairo
import gi

gi.require_version("Gdk", "3.0")
gi.require_version("Gtk", "3.0")
gi.require_version("PangoCairo", "1.0")
gi.require_foreign("cairo")
from gi.repository import Gdk, GLib, Gtk, Pango, PangoCairo


class Stroke:
    def __init__(self, color, width, points, pressures=None):
        self.color = color
        self.width = width
        self.points = points
        self.pressures = pressures


class Picture:
    def __init__(self, pixbuf=None, marks=None, zoom=1.0, pan_x=0.0, pan_y=0.0,
                 turns=0, mirrored=False):
        self.pixbuf = pixbuf
        self.marks = [] if marks is None else marks
        self.zoom = zoom
        self.pan_x = pan_x
        self.pan_y = pan_y
        self.turns = turns
        self.mirrored = mirrored


class Contact:
    def __init__(self, key, point, role, stroke, device, tap_ready):
        self.key = key
        self.point = point
        self.start = point
        self.started = monotonic()
        self.travel = 0.0
        self.role = role
        self.stroke = stroke
        self.device = device
        self.tap_ready = tap_ready
        self.samples = deque(maxlen=6) if device == "pen" and role == "pen" else None
        self.arrived = self.started


class Canvas:
    """用 Gtk.DrawingArea 显示实时或静态来源，在 GTK 主线程操作。"""

    MIN_ZOOM = 0.35
    MAX_ZOOM = 8.0
    CACHE_PICTURES = 16
    CACHE_POINTS = 250000
    PINCH_START_SECONDS = 0.15
    PINCH_START_TRAVEL = 24
    HOLD_MS = 550
    HOLD_TOLERANCE = 12
    DOUBLE_TAP_SECONDS = 0.32
    PALM_PRECEDES_PEN_SECONDS = 1.0
    PREDICTION_STALE_SECONDS = 0.045
    MOUSE = object()

    def __init__(self, area, current_frame):
        self.area = area
        self.current_frame = current_frame
        self.pictures = {}
        self.inactive = OrderedDict()
        self.keys = []
        self.selected = None
        self.maximized = False
        self.contacts = {}
        self.tool = "pen"
        self.color = (1.0, 0.22, 0.32, 1.0)
        self.width = 4.0
        self.frozen_frame = None
        self.freeze_button = None
        self.controls = None
        self.revision = 0
        self.frame_transform = None
        self.on_overlay = None
        self._hide_ink = False
        self.size = None
        self.hold_timer = 0
        self.hold_pointer = None
        self.drag_pointer = None
        self.drag_target = None
        self.last_tap = None
        self.prediction_timer = 0
        area.set_can_focus(True)
        area.add_events(
            Gdk.EventMask.BUTTON_PRESS_MASK
            | Gdk.EventMask.BUTTON_RELEASE_MASK
            | Gdk.EventMask.POINTER_MOTION_MASK
            | Gdk.EventMask.SCROLL_MASK
            | Gdk.EventMask.SMOOTH_SCROLL_MASK
            | Gdk.EventMask.TOUCH_MASK
        )
        area.connect("draw", self._draw)
        area.connect("button-press-event", self._mouse_down)
        area.connect("button-release-event", self._mouse_up)
        area.connect("motion-notify-event", self._mouse_move)
        area.connect("touch-event", self._touch)
        area.connect("scroll-event", self._scroll)
        area.connect("grab-broken-event", self._grab_broken)
        area.connect("key-press-event", self._key)
        area.connect("size-allocate", self._resized)
        area.connect("destroy", self._destroyed)
        self.set_sources([("live", None)])

    def set_sources(self, sources):
        """显示一至四个来源；live 键读取实时帧，其他空来源等待图像。"""
        sources = list(sources)
        keys = [key for key, _ in sources]
        if (
            not 1 <= len(keys) <= 4
            or not all(isinstance(key, str) and key for key in keys)
            or len(set(keys)) != len(keys)
        ):
            raise ValueError("需要一至四个具有不同键的画面")
        changed = set(keys) != set(self.keys)
        if changed:
            self._cancel_contacts()
            self.revision += 1
        else:
            keys = self.keys
        # 离开画面后保留近期的批注和变换，立即释放其原始像素。
        for key, picture in self.pictures.items():
            if key not in keys:
                picture.pixbuf = None
                self.inactive[key] = picture
        pictures = {}
        for key, pixbuf in sources:
            picture = self.pictures.get(key)
            if picture is None:
                picture = self.inactive.pop(key, None)
                if picture is None:
                    picture = Picture()
            picture.pixbuf = pixbuf
            pictures[key] = picture
        self.pictures = pictures
        self.keys = keys
        if self.selected not in self.pictures:
            self.selected = self.keys[0]
            self.maximized = False
        if len(keys) == 1:
            self.maximized = False
        self._trim_inactive()
        self.queue_draw()

    def _trim_inactive(self):
        sizes = [
            sum(len(mark.points) for mark in picture.marks)
            for picture in self.inactive.values()
        ]
        size = sum(sizes)
        for points in sizes:
            if len(self.inactive) <= self.CACHE_PICTURES and size <= self.CACHE_POINTS:
                break
            self.inactive.popitem(last=False)
            size -= points

    def queue_draw(self):
        self.area.queue_draw()

    @property
    def hide_ink(self):
        return self._hide_ink

    @hide_ink.setter
    def hide_ink(self, value):
        if self._hide_ink != value:
            self._hide_ink = value
            self._cancel_contacts()
            self.queue_draw()

    def set_frozen(self, frozen):
        """冻结或恢复实时帧。当前无实时帧时返回 False。"""
        was_frozen = self.frozen_frame is not None
        if frozen and self.frozen_frame is None:
            self.frozen_frame = self.current_frame()
        elif not frozen:
            self.frozen_frame = None
        is_frozen = self.frozen_frame is not None
        if was_frozen != is_frozen:
            self.revision += 1
        if self.freeze_button is not None and self.freeze_button.get_active() != is_frozen:
            self.freeze_button.set_active(is_frozen)
        self.queue_draw()
        return is_frozen

    def build_controls(self):
        if self.controls is not None:
            return self.controls
        bar = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=6)
        group = None
        for label, tool in (("画笔", "pen"), ("橡皮", "erase"), ("移动", "pan")):
            button = Gtk.RadioButton.new_with_label_from_widget(group, label)
            button.set_mode(False)
            button.connect("toggled", self._set_tool, tool)
            bar.pack_start(button, False, False, 0)
            if group is None:
                group = button

        color = Gtk.ColorButton()
        color.set_title("批注颜色")
        color.set_tooltip_text("批注颜色")
        color.set_rgba(Gdk.RGBA(*self.color))
        color.connect("color-set", self._set_color)
        bar.pack_start(color, False, False, 0)
        width = Gtk.ComboBoxText()
        width.set_tooltip_text("笔宽")
        for pixels, label in (("2", "细笔"), ("4", "中笔"), ("8", "粗笔")):
            width.append(pixels, label)
        width.set_active_id("4")
        width.connect("changed", self._set_width)
        bar.pack_start(width, False, False, 0)
        for label, action in (
            ("撤销", self.undo),
            ("清屏", self._confirm_clear),
            ("旋转", self.rotate),
            ("镜像", self.mirror),
            ("复位", self.reset_view),
        ):
            button = Gtk.Button(label=label)
            button.connect("clicked", lambda _, run=action: run())
            bar.pack_start(button, False, False, 0)
        for icon, hint, action in (
            ("go-previous-symbolic", "将当前对比画面前移", lambda: self.reorder(-1)),
            ("go-next-symbolic", "将当前对比画面后移", lambda: self.reorder(1)),
            ("view-fullscreen-symbolic", "放大或恢复当前对比画面", self.toggle_maximize),
        ):
            button = Gtk.Button.new_from_icon_name(icon, Gtk.IconSize.BUTTON)
            button.set_tooltip_text(hint)
            button.connect("clicked", lambda _, run=action: run())
            bar.pack_start(button, False, False, 0)
        self.freeze_button = Gtk.ToggleButton(label="冻结")
        self.freeze_button.set_active(self.frozen_frame is not None)
        self.freeze_button.connect("toggled", lambda button: self.set_frozen(button.get_active()))
        bar.pack_start(self.freeze_button, False, False, 0)
        self.controls = bar
        return bar

    def _set_tool(self, button, tool):
        if button.get_active():
            self._cancel_hold()
            self.drag_pointer = self.drag_target = self.last_tap = None
            for pointer in list(self.contacts):
                self._end(pointer)
            self.tool = tool

    def _set_color(self, button):
        rgba = button.get_rgba()
        self.color = (rgba.red, rgba.green, rgba.blue, rgba.alpha)

    def _set_width(self, combo):
        if combo.get_active_id() is not None:
            self.width = float(combo.get_active_id())

    def undo(self):
        marks = self.pictures[self.selected].marks
        if marks:
            marks.pop()
            self.revision += 1
            self.queue_draw()

    def _confirm_clear(self):
        if not self._visible_marks(self.pictures[self.selected].marks):
            return
        dialog = Gtk.MessageDialog(
            transient_for=self.area.get_toplevel(),
            modal=True,
            message_type=Gtk.MessageType.QUESTION,
            buttons=Gtk.ButtonsType.NONE,
            text="清除当前画面的批注？",
        )
        dialog.add_button("取消", Gtk.ResponseType.CANCEL)
        dialog.add_button("清除", Gtk.ResponseType.ACCEPT)
        dialog.set_default_response(Gtk.ResponseType.CANCEL)
        answer = dialog.run()
        dialog.destroy()
        if answer == Gtk.ResponseType.ACCEPT:
            self.clear_ink()

    def clear_ink(self):
        """清除当前画面的批注，可通过撤销恢复。"""
        picture = self.pictures[self.selected]
        if self._visible_marks(picture.marks):
            self._cancel_contacts()
            picture.marks.append(Stroke(None, 1.0, []))
            self.revision += 1
            self.queue_draw()

    @staticmethod
    def _visible_marks(marks):
        for index in range(len(marks) - 1, -1, -1):
            if not marks[index].points:
                return marks[index + 1:]
        return marks

    def _change_view(self):
        self._cancel_contacts()
        self.revision += 1
        self.queue_draw()
        return self.pictures[self.selected]

    def rotate(self, direction=1):
        picture = self._change_view()
        picture.turns = (picture.turns + direction) % 4

    def mirror(self):
        picture = self._change_view()
        picture.mirrored = not picture.mirrored

    def zoom(self, factor):
        """以当前画面的中心为锚点，按给定倍率缩放。"""
        if not isfinite(factor) or factor <= 0:
            return
        x, y, w, h = self._boxes()[self.selected]
        centre = (x + w / 2, y + h / 2)
        self._zoom(self.selected, centre, centre, factor)
        self.queue_draw()

    def reset_view(self):
        picture = self._change_view()
        picture.zoom = 1.0
        picture.pan_x = picture.pan_y = 0.0
        picture.turns = 0
        picture.mirrored = False

    def reorder(self, offset):
        """把当前画面和相邻位置交换。"""
        index = self.keys.index(self.selected)
        target = index + offset
        if target == index or not 0 <= target < len(self.keys):
            return False
        self.keys[index], self.keys[target] = self.keys[target], self.keys[index]
        self._change_view()
        return True

    def toggle_maximize(self):
        """单独放大当前对比画面，再次调用时恢复对比布局。"""
        if len(self.keys) < 2:
            return False
        self.maximized = not self.maximized
        self._change_view()
        return self.maximized

    def _live(self):
        return self.frozen_frame if self.frozen_frame is not None else self.current_frame()

    def export_state(self):
        """导出可写入 JSON 的布局、选择、批注和视图变换。"""
        return {
            "version": 1,
            "keys": list(self.keys),
            "selected": self.selected,
            "maximized": self.maximized,
            "pictures": {
                key: {
                    "zoom": picture.zoom,
                    "pan": [picture.pan_x, picture.pan_y],
                    "turns": picture.turns,
                    "mirrored": picture.mirrored,
                    "marks": [
                        [list(mark.color) if mark.color is not None else None, mark.width,
                         [list(point) for point in mark.points],
                         list(mark.pressures) if mark.pressures is not None else None]
                        for mark in picture.marks
                    ],
                }
                for key, picture in list(self.inactive.items()) + list(self.pictures.items())
            },
        }

    def restore_state(self, data):
        """恢复已经设置来源的画面。数据无效时返回 False。"""
        def number(value, lower, upper):
            if type(value) not in (int, float) or not lower <= value <= upper:
                raise ValueError("无效的画布数值")
            return float(value)

        def position(value):
            x, y = value
            return number(x, -1e7, 1e7), number(y, -1e7, 1e7)

        def stroke(value):
            color, width, points, *pressure_data = value
            if color is not None:
                red, green, blue, alpha = color
                color = tuple(number(n, 0, 1) for n in (red, green, blue, alpha))
            points = [position(point) for point in points]
            if not points and color is not None:
                raise ValueError("画笔轨迹为空")
            pressures = pressure_data[0] if pressure_data else None
            if pressures is not None:
                pressures = [number(p, 0, 1) for p in pressures]
                if len(pressures) != len(points) or color is None:
                    raise ValueError("画笔压感无效")
            return Stroke(color, number(width, 0.001, 1e5), points, pressures)

        try:
            if data["version"] != 1 or not isinstance(data["pictures"], dict):
                return False
            restored = {}
            inactive = OrderedDict()
            for key, entry in data["pictures"].items():
                if not isinstance(key, str) or not key:
                    return False
                current = self.pictures.get(key)
                pan_x, pan_y = position(entry["pan"])
                turns, mirrored = entry["turns"], entry["mirrored"]
                if type(turns) is not int or turns not in range(4) or type(mirrored) is not bool:
                    return False
                picture = Picture(
                    pixbuf=current.pixbuf if current is not None else None,
                    marks=[stroke(mark) for mark in entry["marks"]],
                    zoom=number(entry["zoom"], self.MIN_ZOOM, self.MAX_ZOOM),
                    pan_x=pan_x,
                    pan_y=pan_y,
                    turns=turns,
                    mirrored=mirrored,
                )
                if current is None:
                    inactive[key] = picture
                else:
                    restored[key] = picture
            selected = data["selected"]
            if not isinstance(selected, str):
                return False
            order = data["keys"]
            if not isinstance(order, list) or not all(isinstance(key, str) for key in order):
                return False
            if len(order) != len(set(order)):
                return False
            maximized = data.get("maximized", False)
            if type(maximized) is not bool:
                return False
        except (KeyError, TypeError, ValueError):
            return False
        self.pictures.update(restored)
        self.inactive = inactive
        self._trim_inactive()
        self.keys = [key for key in order if key in self.pictures] + [
            key for key in self.keys if key not in order
        ]
        if selected in self.pictures:
            self.selected = selected
        self.maximized = maximized and len(self.keys) > 1 and selected in self.pictures
        self._change_view()
        return True

    def _boxes(self, width=None, height=None):
        width = self.area.get_allocated_width() if width is None else width
        height = self.area.get_allocated_height() if height is None else height
        n = len(self.keys)
        if self.maximized:
            return {self.selected: (0, 0, width, height)}
        if n == 1:
            return {self.keys[0]: (0, 0, width, height)}
        gap = 4
        mid_x = (width - gap) // 2
        mid_y = (height - gap) // 2 if n > 2 else height
        boxes = [
            (0, 0, mid_x, mid_y),
            (mid_x + gap, 0, width - mid_x - gap, mid_y),
            (0, mid_y + gap, width if n == 3 else mid_x, height - mid_y - gap),
            (mid_x + gap, mid_y + gap, width - mid_x - gap, height - mid_y - gap),
        ]
        return dict(zip(self.keys, boxes))

    def _hit(self, point):
        px, py = point
        for key, (x, y, w, h) in self._boxes().items():
            if x <= px < x + w and y <= py < y + h:
                return key
        return None

    @staticmethod
    def _matrix(picture, box, pixbuf):
        x, y, w, h = box
        iw, ih = (pixbuf.get_width(), pixbuf.get_height()) if pixbuf else (1280, 720)
        fw, fh = (ih, iw) if picture.turns % 2 else (iw, ih)
        scale = max(0.001, min(w / fw, h / fh) * picture.zoom)
        matrix = cairo.Matrix()
        matrix.translate(x + w / 2 + picture.pan_x, y + h / 2 + picture.pan_y)
        matrix.scale(-scale if picture.mirrored else scale, scale)
        matrix.rotate(picture.turns * pi / 2)
        matrix.translate(-iw / 2, -ih / 2)
        return matrix, scale

    def _ink_point(self, key, point):
        picture = self.pictures[key]
        pixbuf = self._live() if key == "live" else picture.pixbuf
        matrix, scale = self._matrix(picture, self._boxes()[key], pixbuf)
        matrix.invert()
        return matrix.transform_point(*point), scale

    @staticmethod
    def _paint_stroke(ctx, mark):
        if mark.color is None:
            ctx.set_operator(cairo.OPERATOR_CLEAR)
        else:
            ctx.set_operator(cairo.OPERATOR_OVER)
            ctx.set_source_rgba(*mark.color)
        points = iter(mark.points)
        x, y = next(points)
        width = mark.width
        if mark.pressures is not None:
            width *= 0.3 + 0.7 * mark.pressures[0]
        if len(mark.points) == 1:
            ctx.arc(x, y, width / 2, 0, 2 * pi)
            ctx.fill()
            return
        ctx.set_line_cap(cairo.LINE_CAP_ROUND)
        ctx.set_line_join(cairo.LINE_JOIN_ROUND)
        if mark.pressures is not None:
            last_width = width
            for (next_x, next_y), pressure in zip(points, mark.pressures[1:]):
                width = mark.width * (0.3 + 0.7 * pressure)
                ctx.set_line_width((last_width + width) / 2)
                ctx.move_to(x, y)
                ctx.line_to(next_x, next_y)
                ctx.stroke()
                x, y, last_width = next_x, next_y, width
            return
        ctx.set_line_width(width)
        ctx.move_to(x, y)
        for point in points:
            ctx.line_to(*point)
        ctx.stroke()

    def _paint(self, ctx, width, height, *, active_only=False, predict=False):
        ctx.set_source_rgb(0.075, 0.09, 0.11)
        ctx.paint()
        boxes = self._boxes(width, height)
        if active_only:
            clip = boxes[self.selected]
            ctx.translate(-clip[0], -clip[1])
            boxes = {self.selected: clip}
        live = None
        if "live" in boxes:
            live = self._live()
            if self.frame_transform is not None:
                live = self.frame_transform(live)
        for key, box in boxes.items():
            x, y, w, h = box
            if w <= 0 or h <= 0:
                continue
            picture = self.pictures[key]
            pixbuf = live if key == "live" else picture.pixbuf
            matrix, _ = self._matrix(picture, box, pixbuf)
            ctx.save()
            ctx.rectangle(x, y, w, h)
            ctx.clip()
            ctx.set_source_rgb(0.11, 0.135, 0.16)
            ctx.paint()
            ctx.save()
            ctx.transform(matrix)
            if pixbuf is not None:
                Gdk.cairo_set_source_pixbuf(ctx, pixbuf, 0, 0)
                ctx.paint()
                if key == "live" and self.on_overlay is not None:
                    ctx.save()
                    self.on_overlay(ctx)
                    ctx.restore()
            marks = [] if self.hide_ink else self._visible_marks(picture.marks) + [
                c.stroke for c in self.contacts.values()
                if c.key == key and c.stroke is not None
            ]
            if predict and not self.hide_ink:
                pen = self.contacts.get(self.MOUSE)
                if pen is not None and pen.key == key:
                    projected = self._predicted_point(pen)
                    if projected is not None:
                        matrix.invert()
                        mark = pen.stroke
                        tip = matrix.transform_point(*projected)
                        pressure = [mark.pressures[-1]] * 2 if mark.pressures else None
                        marks.append(Stroke(mark.color, mark.width, [mark.points[-1], tip], pressure))
            # 橡皮只清除批注层，底下的画面继续可见。
            erased = any(mark.color is None for mark in marks)
            if erased:
                ctx.push_group()
            for mark in marks:
                self._paint_stroke(ctx, mark)
            if erased:
                ctx.pop_group_to_source()
                ctx.set_operator(cairo.OPERATOR_OVER)
                ctx.paint()
            ctx.restore()
            if pixbuf is None:
                ctx.set_source_rgb(0.75, 0.80, 0.85)
                layout = PangoCairo.create_layout(ctx)
                layout.set_font_description(Pango.FontDescription.from_string("Sans 13"))
                layout.set_text("等待画面", -1)
                label_width, label_height = layout.get_pixel_size()
                ctx.move_to(x + (w - label_width) / 2, y + (h - label_height) / 2)
                PangoCairo.show_layout(ctx, layout)
            dragging_here = predict and self.drag_pointer is not None and key == self.drag_target
            selected = len(boxes) > 1 and key == self.selected
            if selected or dragging_here:
                ctx.set_source_rgb(*(0.99, 0.71, 0.28) if dragging_here else (0.22, 0.76, 0.72))
                inset = 3 if dragging_here else 1
                ctx.set_line_width(2 * inset)
                ctx.rectangle(x + inset, y + inset, w - 2 * inset, h - 2 * inset)
                ctx.stroke()
            ctx.restore()

    def _draw(self, area, ctx):
        self._paint(ctx, area.get_allocated_width(), area.get_allocated_height(), predict=True)
        return False

    def _resized(self, _area, allocation):
        size = (allocation.width, allocation.height)
        if self.size != size:
            self.size = size
            self._cancel_hold()
            self.drag_pointer = self.drag_target = self.last_tap = None
            for pointer in list(self.contacts):
                self._end(pointer, cancel=True)

    def snapshot(self, active_only=False):
        """把可见画面与批注合成 Pixbuf。active_only 仅截取当前画面。"""
        width = self.area.get_allocated_width()
        height = self.area.get_allocated_height()
        _, _, out_width, out_height = self._boxes(width, height)[self.selected]
        if not active_only:
            out_width, out_height = width, height
        if out_width <= 0 or out_height <= 0:
            return None
        surface = cairo.ImageSurface(cairo.FORMAT_ARGB32, out_width, out_height)
        self._paint(cairo.Context(surface), width, height, active_only=active_only)
        return Gdk.pixbuf_get_from_surface(surface, 0, 0, out_width, out_height)

    def _cancel_hold(self):
        if self.hold_timer:
            GLib.source_remove(self.hold_timer)
        self.hold_pointer = None
        self.hold_timer = 0

    def _cancel_contacts(self):
        self._cancel_hold()
        if self.prediction_timer:
            GLib.source_remove(self.prediction_timer)
            self.prediction_timer = 0
        self.contacts.clear()
        self.drag_pointer = self.drag_target = self.last_tap = None

    def _destroyed(self, _area):
        self._cancel_contacts()

    def _arm_drag(self, pointer):
        self.hold_timer = 0
        self.hold_pointer = None
        contact = self.contacts.get(pointer)
        if contact is not None and contact.role == "pan" and len(self.contacts) == 1:
            self.drag_pointer = pointer
            self.drag_target = contact.key
            self.last_tap = None
            self.queue_draw()
        return False

    def _double_tap(self, contact):
        now = monotonic()
        previous = self.last_tap
        if (
            previous is not None and contact.key == previous[0]
            and now - previous[1] <= self.DOUBLE_TAP_SECONDS
            and hypot(contact.point[0] - previous[2][0], contact.point[1] - previous[2][1]) <= 32
        ):
            self.toggle_maximize()
        else:
            self.last_tap = (contact.key, now, contact.point)

    def _begin(self, pointer, point, *, is_touch=False, tool=None, pressure=None,
               device="mouse", stamp=None):
        key = self._hit(point)
        if key is None or self.hide_ink:
            return False
        if key != self.selected:
            self.selected = key
            self.revision += 1
        mode = tool or self.tool
        tap_ready = False
        if self.contacts:
            self._cancel_hold()
            for contact in self.contacts.values():
                contact.tap_ready = False
            self.drag_pointer = self.drag_target = None
        if is_touch:
            device = "touch"
            mouse = self.contacts.get(self.MOUSE)
            if (
                mouse is not None and mouse.key == key
                and mouse.device == "pen" and mouse.stroke is not None
            ):
                # GTK 3 未提供手指接触面积。写字时忽略同一画面的手指，并处理设备取消。
                self.contacts[pointer] = Contact(key, point, "rest", None, device, False)
                return True
            others = [
                contact for identity, contact in self.contacts.items()
                if identity is not self.MOUSE and contact.key == key
            ]
            now = monotonic()
            joining = [
                contact for contact in others
                if contact.role == "pinch"
                or mode == "pan" and contact.role == "pan"
                or mode == "pen" and contact.role == "pen"
                and now - contact.started <= self.PINCH_START_SECONDS
                and contact.travel < self.PINCH_START_TRAVEL
            ]
            if joining:
                for contact in joining:
                    contact.role = "pinch"
                    contact.stroke = None
                # 同一画面上已经写出的笔画收笔，原触点抬起前不再续写。
                for contact in others:
                    if contact.role == "pen" and contact.stroke is not None:
                        self.pictures[key].marks.append(contact.stroke)
                        self.revision += 1
                        contact.role = "rest"
                        contact.stroke = None
                mode = "pinch"
            tap_ready = mode == "pan" and len(self.keys) > 1 and not self.contacts
        elif device == "pen" and mode in ("pen", "erase"):
            for contact in self.contacts.values():
                if (
                    contact.device == "touch" and contact.key == key
                    and monotonic() - contact.started <= self.PALM_PRECEDES_PEN_SECONDS
                ):
                    contact.role = "rest"
                    contact.stroke = None
        stroke = None
        if mode in ("pen", "erase"):
            q, scale = self._ink_point(key, point)
            width = (self.width if mode == "pen" else 32) / scale
            pressures = [pressure] if mode == "pen" and pressure is not None else None
            stroke = Stroke(self.color if mode == "pen" else None, width, [q], pressures)
        contact = Contact(key, point, mode, stroke, device, tap_ready)
        self.contacts[pointer] = contact
        self._pen_sample(contact, stamp, point)
        if tap_ready and not self.maximized:
            self.hold_pointer = pointer
            self.hold_timer = GLib.timeout_add(self.HOLD_MS, self._arm_drag, pointer)
        self.queue_draw()
        return True

    @staticmethod
    def _centre(points):
        n = len(points)
        x = sum(p[0] for p in points) / n
        y = sum(p[1] for p in points) / n
        spread = sum(hypot(px - x, py - y) for px, py in points) / n
        return (x, y), spread

    def _zoom(self, key, old, new, factor):
        picture = self.pictures[key]
        x, y, w, h = self._boxes()[key]
        zoom = min(self.MAX_ZOOM, max(self.MIN_ZOOM, picture.zoom * factor))
        ratio = zoom / picture.zoom
        ox, oy = x + w / 2, y + h / 2
        picture.pan_x = new[0] - ox - (old[0] - ox - picture.pan_x) * ratio
        picture.pan_y = new[1] - oy - (old[1] - oy - picture.pan_y) * ratio
        picture.zoom = zoom
        self.revision += 1

    def _pen_sample(self, contact, stamp, point):
        samples = contact.samples
        if samples is None or stamp is None:
            return
        if samples:
            elapsed = (stamp - samples[-1][0]) & 0xffffffff
            if elapsed == 0:
                return
            if elapsed > 20:
                samples.clear()
        samples.append((stamp, point))
        contact.arrived = monotonic()
        if len(samples) >= 4 and not self.prediction_timer:
            self.prediction_timer = GLib.timeout_add(
                int(self.PREDICTION_STALE_SECONDS * 1000), self._expire_prediction
            )

    def _predicted_point(self, contact):
        # 保留 Windows 预测的快速启动、方向和距离约束，只补屏幕上的短笔尖。
        samples = contact.samples
        if (
            contact.stroke is None or not samples or len(samples) < 4
            or monotonic() - contact.arrived >= self.PREDICTION_STALE_SECONDS
        ):
            return None
        early_time, (early_x, early_y) = samples[0]
        before_time, (before_x, before_y) = samples[-2]
        last_time, (x, y) = samples[-1]
        span = (last_time - early_time) & 0xffffffff
        last_step = (last_time - before_time) & 0xffffffff
        dx, dy = x - early_x, y - early_y
        recent_x, recent_y = x - before_x, y - before_y
        distance = hypot(dx, dy)
        recent = hypot(recent_x, recent_y)
        if (
            recent == 0 or distance / span < 0.15
            or dx * recent_x + dy * recent_y < 0.5 * distance * recent
        ):
            return None
        lead = min(12.0, distance / span * 12.0, recent / last_step * 18.0)
        if lead < 0.5:
            return None
        return x + dx * lead / distance, y + dy * lead / distance

    def _expire_prediction(self):
        self.prediction_timer = 0
        self.queue_draw()
        pen = self.contacts.get(self.MOUSE)
        if pen is not None and self._predicted_point(pen) is not None:
            remaining_ms = int(1000 * (
                self.PREDICTION_STALE_SECONDS - (monotonic() - pen.arrived)
            ))
            self.prediction_timer = GLib.timeout_add(max(1, remaining_ms), self._expire_prediction)
        return False

    def _move(self, pointer, point, pressure=None, stamp=None):
        contact = self.contacts.get(pointer)
        if contact is None:
            return False
        self._pen_sample(contact, stamp, point)
        if contact.point == point:
            if contact.samples is not None:
                self.queue_draw()
            return True
        before = contact.point
        contact.point = point
        contact.travel += hypot(point[0] - before[0], point[1] - before[1])
        if pointer == self.drag_pointer:
            self.drag_target = self._hit(point)
            self.queue_draw()
            return True
        if contact.role == "pinch":
            others = [
                c.point for identity, c in self.contacts.items()
                if identity != pointer and c.key == contact.key and c.role == "pinch"
            ]
            old, old_spread = self._centre([before, *others])
            new, new_spread = self._centre([point, *others])
            factor = new_spread / old_spread if others and old_spread > 1 else 1
            self._zoom(contact.key, old, new, factor)
        elif contact.role == "pan":
            if contact.tap_ready:
                dx, dy = point[0] - contact.start[0], point[1] - contact.start[1]
                if hypot(dx, dy) < self.HOLD_TOLERANCE:
                    return True
                contact.tap_ready = False
                self.last_tap = None
                self._cancel_hold()
                before = contact.start
            self._zoom(contact.key, before, point, 1)
        elif contact.stroke is not None:
            q, _ = self._ink_point(contact.key, point)
            stroke = contact.stroke
            if stroke.color is not None and pressure is not None and stroke.pressures is None:
                stroke.pressures = [pressure] * len(stroke.points)
            if stroke.pressures is not None:
                stroke.pressures.append(stroke.pressures[-1] if pressure is None else pressure)
            stroke.points.append(q)
        self.queue_draw()
        return True

    def _end(self, pointer, point=None, *, cancel=False, pressure=None, stamp=None):
        if pointer not in self.contacts:
            return False
        if point is not None and not cancel:
            self._move(pointer, point, pressure, stamp)
        contact = self.contacts.pop(pointer)
        if pointer is self.MOUSE and self.prediction_timer:
            GLib.source_remove(self.prediction_timer)
            self.prediction_timer = 0
        if pointer == self.hold_pointer:
            self._cancel_hold()
        if pointer == self.drag_pointer:
            target = self.drag_target
            self.drag_pointer = self.drag_target = None
            if not cancel and target is not None and target != contact.key:
                start = self.keys.index(contact.key)
                end = self.keys.index(target)
                self.keys[start], self.keys[end] = self.keys[end], self.keys[start]
                self.revision += 1
        elif (
            not cancel and contact.tap_ready and not self.contacts
            and monotonic() - contact.started <= self.DOUBLE_TAP_SECONDS
        ):
            self._double_tap(contact)
        if contact.stroke is not None and not cancel:
            self.pictures[contact.key].marks.append(contact.stroke)
            self.revision += 1
        self.queue_draw()
        return True

    def _mouse_down(self, area, event):
        if event.get_pointer_emulated() or event.button not in (1, 2):
            return False
        if (
            event.type == Gdk.EventType.DOUBLE_BUTTON_PRESS and event.button == 1
            and self.tool == "pan" and self._hit((event.x, event.y)) is not None
        ):
            self.toggle_maximize()
            return True
        if event.type != Gdk.EventType.BUTTON_PRESS:
            return True
        area.grab_focus()
        source = event.get_source_device()
        tool = "pan" if event.button == 2 else None
        source = source.get_source() if source is not None else None
        if source == Gdk.InputSource.ERASER:
            tool = "erase"
        device = "pen" if source in (Gdk.InputSource.PEN, Gdk.InputSource.ERASER) else "mouse"
        return self._begin(
            self.MOUSE, (event.x, event.y), tool=tool, pressure=self._pressure(event),
            device=device, stamp=event.time,
        )

    def _mouse_move(self, _area, event):
        return not event.get_pointer_emulated() and self._move(
            self.MOUSE, (event.x, event.y), self._pressure(event), event.time
        )

    def _mouse_up(self, _area, event):
        return (
            not event.get_pointer_emulated() and event.button in (1, 2)
            and self._end(self.MOUSE, (event.x, event.y), pressure=self._pressure(event),
                          stamp=event.time)
        )

    @staticmethod
    def _pressure(event):
        source = event.get_source_device()
        if source is None or source.get_source() != Gdk.InputSource.PEN:
            return None
        available, pressure = event.get_axis(Gdk.AxisUse.PRESSURE)
        return min(1.0, pressure) if available and pressure > 0 else None

    def _touch(self, area, event):
        sequence = event.get_event_sequence()
        if sequence is None:
            return False
        if event.type == Gdk.EventType.TOUCH_CANCEL:
            return self._end(sequence, cancel=True)
        point = (event.x, event.y)
        if event.type == Gdk.EventType.TOUCH_BEGIN:
            area.grab_focus()
            return self._begin(sequence, point, is_touch=True)
        if event.type == Gdk.EventType.TOUCH_UPDATE:
            return self._move(sequence, point)
        return self._end(sequence, point)

    def _grab_broken(self, _area, _event):
        self._cancel_contacts()
        self.queue_draw()
        return False

    def _scroll(self, _area, event):
        point = (event.x, event.y)
        key = self._hit(point)
        if key is None or self.hide_ink:
            return False
        if event.direction == Gdk.ScrollDirection.SMOOTH:
            _, _, dy = event.get_scroll_deltas()
        elif event.direction == Gdk.ScrollDirection.UP:
            dy = -1
        elif event.direction == Gdk.ScrollDirection.DOWN:
            dy = 1
        else:
            return False
        if key != self.selected:
            self.selected = key
            self.revision += 1
        factor = 1.14 ** (-max(-8, min(dy, 8)))
        self._zoom(key, point, point, factor)
        self.queue_draw()
        return True

    def _key(self, _area, event):
        if event.state & Gdk.ModifierType.CONTROL_MASK and event.keyval == Gdk.KEY_z:
            self.undo()
            return True
        if event.keyval == Gdk.KEY_Escape and self.maximized:
            self.toggle_maximize()
            return True
        return False
