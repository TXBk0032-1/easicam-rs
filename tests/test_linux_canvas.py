"""在无显示服务器的环境中验证 GTK 画布的交互和实际像素输出。"""

import json
from pathlib import Path
import sys
import time
import unittest

import cairo

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
from linux_canvas import Canvas, Gdk, GLib
from gi.repository import GdkPixbuf


class DrawingArea:
    def get_allocated_width(self):
        return 400

    def get_allocated_height(self):
        return 200

    def set_can_focus(self, _enable):
        pass

    def add_events(self, _events):
        pass

    def connect(self, _signal, _handler):
        pass

    def grab_focus(self):
        pass

    def queue_draw(self):
        pass


BACKGROUND = (20, 40, 70)


def frame(rgb=BACKGROUND):
    result = GdkPixbuf.Pixbuf.new(GdkPixbuf.Colorspace.RGB, False, 8, 400, 200)
    r, g, b = rgb
    result.fill((r << 24) | (g << 16) | (b << 8) | 255)
    return result


def pixel(pixbuf, x, y):
    size = pixbuf.get_n_channels()
    offset = y * pixbuf.get_rowstride() + x * size
    return tuple(pixbuf.get_pixels()[offset:offset + 3])


def draw(canvas, start, end, tool="pen"):
    canvas._begin(canvas.MOUSE, start, tool=tool)
    canvas._end(canvas.MOUSE, end)


class CanvasTests(unittest.TestCase):
    def setUp(self):
        self.frames = [frame()]
        self.canvas = Canvas(DrawingArea(), lambda: self.frames[0])
        self.addCleanup(self.canvas._cancel_contacts)

    def test_mouse_ink_and_eraser_undo_preserve_live_frame(self):
        press_event = Gdk.Event.new(Gdk.EventType.BUTTON_PRESS)
        press = press_event.button
        press.button = 1
        press.x, press.y = 100, 100
        release_event = Gdk.Event.new(Gdk.EventType.BUTTON_RELEASE)
        release = release_event.button
        release.button = 1
        release.x, release.y = 200, 100
        self.assertTrue(self.canvas._mouse_down(self.canvas.area, press))
        self.assertTrue(self.canvas._mouse_up(self.canvas.area, release))
        self.assertGreater(pixel(self.canvas.snapshot(), 150, 100)[0], 200)

        draw(self.canvas, (150, 80), (150, 120), "erase")
        self.assertEqual(pixel(self.canvas.snapshot(), 150, 100), BACKGROUND)
        self.assertGreater(pixel(self.canvas.snapshot(), 175, 100)[0], 200)
        self.canvas.undo()
        self.assertGreater(pixel(self.canvas.snapshot(), 150, 100)[0], 200)
        self.canvas.undo()
        self.assertEqual(pixel(self.canvas.snapshot(), 150, 100), BACKGROUND)

    def test_clear_is_undoable_and_roundtrips(self):
        canvas = self.canvas
        draw(canvas, (100, 100), (200, 100))
        canvas.clear_ink()
        self.assertEqual(pixel(canvas.snapshot(), 150, 100), BACKGROUND)
        state = json.loads(json.dumps(canvas.export_state()))
        self.assertTrue(canvas.restore_state(state))
        canvas.undo()
        self.assertGreater(pixel(canvas.snapshot(), 150, 100)[0], 200)

    def test_pen_rejects_hand_touches_but_not_other_panes(self):
        canvas = self.canvas
        canvas.set_sources([("live", None), ("photo", frame())])
        canvas._begin(1, (60, 60), is_touch=True)
        canvas._begin(canvas.MOUSE, (90, 100), device="pen")
        self.assertEqual(canvas.contacts[1].role, "rest")
        canvas._begin(2, (65, 65), is_touch=True)
        self.assertEqual(canvas.contacts[2].role, "rest")
        canvas._begin(3, (300, 100), is_touch=True)
        self.assertEqual(canvas.contacts[3].role, "pen")
        for pointer, end in [(1, (85, 60)), (2, (85, 65)), (3, (340, 100)),
                             (canvas.MOUSE, (130, 100))]:
            canvas._end(pointer, end)
        self.assertEqual(len(canvas.pictures["live"].marks), 1)
        self.assertEqual(len(canvas.pictures["photo"].marks), 1)

    def test_visual_pen_prediction_is_bounded_and_never_saved(self):
        canvas = self.canvas
        canvas._begin(canvas.MOUSE, (100, 100), device="pen", stamp=10)
        for x, stamp in [(110, 18), (120, 26), (130, 34)]:
            canvas._move(canvas.MOUSE, (x, 100), stamp=stamp)
        pen = canvas.contacts[canvas.MOUSE]
        self.assertEqual(canvas._predicted_point(pen), (142, 100))
        surface = cairo.ImageSurface(cairo.FORMAT_ARGB32, 400, 200)
        canvas._paint(cairo.Context(surface), 400, 200, predict=True)
        screen = Gdk.pixbuf_get_from_surface(surface, 0, 0, 400, 200)
        self.assertGreater(pixel(screen, 139, 100)[0], 200)
        self.assertEqual(pixel(canvas.snapshot(), 139, 100), BACKGROUND)
        canvas._end(canvas.MOUSE)
        self.assertEqual(canvas.export_state()["pictures"]["live"]["marks"][0][2][-1],
                         [130, 100])
        self.assertEqual(pixel(canvas.snapshot(), 139, 100), BACKGROUND)

    def test_two_touch_contacts_pinch_about_their_center(self):
        canvas = self.canvas
        canvas._begin(1, (100, 100), is_touch=True)
        canvas._begin(2, (300, 100), is_touch=True)
        canvas._move(1, (50, 100))
        canvas._move(2, (350, 100))
        canvas._end(1)
        canvas._end(2)
        picture = canvas.pictures["live"]
        self.assertAlmostEqual(picture.zoom, 1.5)
        self.assertAlmostEqual(picture.pan_x, 0)
        self.assertAlmostEqual(picture.pan_y, 0)
        self.assertFalse(picture.marks)

    def test_pinch_ends_an_established_touch_stroke(self):
        canvas = self.canvas
        canvas._begin(1, (40, 60), is_touch=True)
        canvas._move(1, (80, 60))
        canvas._begin(2, (240, 100), is_touch=True)
        canvas._begin(3, (320, 100), is_touch=True)
        self.assertEqual(canvas.contacts[1].role, "rest")
        canvas._move(2, (260, 100))
        canvas._move(3, (340, 100))
        picture = canvas.pictures["live"]
        self.assertAlmostEqual(picture.pan_x, 20)
        self.assertAlmostEqual(picture.zoom, 1)
        canvas._move(1, (120, 60))
        canvas._end(2)
        canvas._end(3)
        canvas._end(1, (160, 60))
        self.assertEqual(len(picture.marks), 1)
        self.assertEqual(picture.marks[0].points, [(40, 60), (80, 60)])
        canvas._begin(1, (160, 60), is_touch=True)
        self.assertEqual(canvas.contacts[1].role, "pen")

    def test_established_touch_strokes_and_pen_pressure(self):
        canvas = self.canvas
        canvas.width = 12
        canvas._begin(1, (60, 60), is_touch=True)
        canvas.contacts[1].started -= 1
        canvas._begin(2, (60, 140), is_touch=True)
        canvas._end(1, (320, 60))
        canvas._end(2, (320, 140))
        self.assertEqual(len(canvas.pictures["live"].marks), 2)
        canvas._begin(canvas.MOUSE, (100, 100), pressure=0.1)
        canvas._move(canvas.MOUSE, (160, 100), pressure=0.1)
        canvas._move(canvas.MOUSE, (240, 100), pressure=1.0)
        canvas._end(canvas.MOUSE, (310, 100))
        result = canvas.snapshot()
        self.assertEqual(pixel(result, 130, 104), BACKGROUND)
        self.assertGreater(pixel(result, 270, 104)[0], 200)

    def test_compare_ink_rotation_freeze_and_json_recovery(self):
        canvas = self.canvas
        photo = frame((40, 60, 90))
        canvas.set_sources([("live", None), ("photo", photo)])
        draw(canvas, (75, 100), (120, 100))
        draw(canvas, (300, 100), (350, 100))
        self.assertGreater(pixel(canvas.snapshot(), 95, 100)[0], 200)
        self.assertGreater(pixel(canvas.snapshot(), 320, 100)[0], 200)
        self.assertEqual(canvas.snapshot(active_only=True).get_width(), 198)
        canvas.rotate()
        canvas.mirror()
        canvas.zoom(1.5)
        self.assertTrue(canvas.set_frozen(True))
        self.frames[0] = frame((110, 20, 90))
        self.assertEqual(pixel(canvas.snapshot(), 50, 100), BACKGROUND)
        canvas.set_frozen(False)
        self.assertEqual(pixel(canvas.snapshot(), 50, 100), (110, 20, 90))

        data = json.loads(json.dumps(canvas.export_state()))
        restored = Canvas(DrawingArea(), lambda: self.frames[0])
        restored.set_sources([("live", None), ("photo", photo)])
        self.assertTrue(restored.restore_state(data))
        self.assertEqual(restored.export_state(), data)
        self.assertGreater(restored.revision, 1)
        previous = restored.export_state()
        data["pictures"]["photo"]["zoom"] = float("nan")
        self.assertFalse(restored.restore_state(data))
        self.assertEqual(restored.export_state(), previous)
        restored.undo()
        self.assertEqual(len(restored.pictures["live"].marks), 1)
        self.assertFalse(restored.pictures["photo"].marks)

    def test_compare_controls_and_closed_photo_ink(self):
        canvas = self.canvas
        photo = frame((80, 90, 130))
        canvas.set_sources([("live", None), ("photo", photo), ("movie", None)])
        draw(canvas, (280, 35), (330, 35))
        self.assertTrue(canvas.reorder(-1))
        self.assertEqual(canvas.keys, ["photo", "live", "movie"])
        self.assertTrue(canvas.toggle_maximize())
        self.assertEqual(canvas.snapshot().get_width(), 400)
        self.assertEqual(pixel(canvas.snapshot(), 50, 100), (80, 90, 130))
        state = canvas.export_state()
        canvas.set_sources([("live", None)])
        self.assertIsNone(canvas.inactive["photo"].pixbuf)
        canvas.set_sources([("live", None), ("photo", photo), ("movie", None)])
        self.assertEqual(len(canvas.pictures["photo"].marks), 1)
        self.assertTrue(canvas.restore_state(state))
        self.assertEqual(canvas.keys, ["photo", "live", "movie"])
        self.assertTrue(canvas.maximized)
        self.assertFalse(canvas.toggle_maximize())
        self.assertEqual(pixel(canvas.snapshot(), 15, 175), (28, 34, 40))

    def test_compare_touch_hold_drags_and_double_tap_maximizes(self):
        canvas = self.canvas
        canvas.set_sources([("live", None), ("photo", frame())])
        canvas.tool = "pan"
        canvas.HOLD_MS = 1
        canvas._begin(1, (100, 100), is_touch=True)
        context = GLib.MainContext.default()
        deadline = time.monotonic() + 0.5
        while canvas.drag_pointer is None and time.monotonic() < deadline:
            context.iteration(False)
            time.sleep(0.001)
        self.assertEqual(canvas.drag_pointer, 1)
        canvas._end(1, (300, 100))
        self.assertEqual(canvas.keys, ["photo", "live"])
        self.assertEqual(canvas.pictures["live"].pan_x, 0)
        for _ in range(2):
            canvas._begin(2, (300, 100), is_touch=True)
            canvas._end(2, (300, 100))
        self.assertTrue(canvas.maximized)
        for _ in range(2):
            canvas._begin(2, (300, 100), is_touch=True)
            canvas._end(2, (300, 100))
        self.assertFalse(canvas.maximized)

        canvas._begin(3, (300, 100), is_touch=True)
        canvas._move(3, (270, 100))
        canvas._move(3, (300, 100))
        self.assertEqual(canvas.hold_timer, 0)
        self.assertIsNone(canvas.drag_pointer)
        canvas._end(3)

    def test_scan_overlay_uses_frame_coordinates_and_ignores_ink(self):
        canvas = self.canvas
        draw(canvas, (175, 100), (225, 100))
        canvas.hide_ink = True

        def overlay(ctx):
            ctx.set_source_rgb(0, 1, 0)
            ctx.rectangle(185, 85, 30, 30)
            ctx.fill()

        canvas.frame_transform = lambda live: live
        canvas.on_overlay = overlay
        self.assertEqual(pixel(canvas.snapshot(), 200, 100), (0, 255, 0))
        self.assertEqual(pixel(canvas.snapshot(), 180, 100), BACKGROUND)
        self.assertFalse(canvas._begin(canvas.MOUSE, (200, 100)))


if __name__ == "__main__":
    unittest.main()
