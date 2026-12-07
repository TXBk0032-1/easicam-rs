"""验证同一窗口中拍摄、批注保存、播放源切换和定时器能配合工作。"""
from pathlib import Path
import sys
import tempfile
import time
from types import SimpleNamespace

import gi
gi.require_version("GdkPixbuf", "2.0")
gi.require_version("Gtk", "3.0")
gi.require_version("Gst", "1.0")
from gi.repository import GdkPixbuf, GLib, Gst, Gtk

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
from linux_settings import SettingsStore
from linux_window import Presenter


def wait_until(predicate):
    end = time.monotonic() + 12
    while not predicate():
        if time.monotonic() > end:
            raise AssertionError("等待窗口动作超时")
        GLib.MainContext.default().iteration(False)
        time.sleep(0.005)


def run(directory):
    store = SettingsStore(directory / "photos", root=directory / "config")
    args = SimpleNamespace(mode="demo", debug=False, smoke_photo=None)
    view = Presenter(store, sys.argv[1], args, set(), lambda: (), lambda: None, lambda _: None)
    try:
        wait_until(lambda: view.last is not None)
        assert view.canvas.set_frozen(True)
        original_size = view.last.get_width(), view.last.get_height()
        view.canvas.rotate()
        view.canvas.mirror()
        assert view.capture()
        wait_until(lambda: view.photo_job is None)
        first, = store.managed_photos()
        image = GdkPixbuf.Pixbuf.new_from_file(str(first))
        assert (image.get_width(), image.get_height()) == original_size[::-1]
        view.media.restore(["live", str(first)])
        wait_until(lambda: len(view.canvas.keys) == 2)
        assert view.capture(annotated=True)
        wait_until(lambda: view.photo_job is None)
        view.media.show_live()
        view.canvas.set_frozen(False)
        view.timed_capture(1)
        wait_until(lambda: len(store.managed_photos()) == 3)
        view.hardware_action("rotate")
        view.hardware_action("zoom_in")
        assert view.canvas.pictures["live"].turns == 0
        assert view.canvas.pictures["live"].zoom > 1
    finally:
        view.close()


if __name__ == "__main__":
    Gst.init(None)
    if not Gtk.init_check(None)[0]:
        raise SystemExit("需要 GTK 图形会话")
    with tempfile.TemporaryDirectory() as folder:
        run(Path(folder))
