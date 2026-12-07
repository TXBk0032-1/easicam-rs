"""在带 GTK3、GStreamer 和图形会话的 Linux 环境测试展台相册。"""

from pathlib import Path
import sys
import tempfile
import threading
import time
from unittest.mock import patch

import gi

gi.require_version("Gtk", "3.0")
gi.require_version("Gst", "1.0")
gi.require_version("GdkPixbuf", "2.0")
from gi.repository import GdkPixbuf, GLib, Gst, Gtk

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
from linux_media import Media, copy_media
from linux_settings import SettingsStore


def wait_for(predicate):
    context = GLib.MainContext.default()
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        while context.pending():
            context.iteration(False)
        if predicate():
            return
        time.sleep(0.01)
    raise AssertionError("等待媒体任务超时")


def write_video(path):
    pipeline = Gst.parse_launch(
        "videotestsrc num-buffers=90 ! video/x-raw,width=128,height=72,framerate=30/1 "
        "! vp8enc deadline=1 ! webmmux ! filesink name=fixture"
    )
    pipeline.get_by_name("fixture").set_property("location", str(path))
    try:
        pipeline.set_state(Gst.State.PLAYING)
        message = pipeline.get_bus().timed_pop_filtered(
            10 * Gst.SECOND, Gst.MessageType.ERROR | Gst.MessageType.EOS
        )
        assert message is not None
        if message.type == Gst.MessageType.ERROR:
            raise AssertionError(message.parse_error())
    finally:
        pipeline.set_state(Gst.State.NULL)


def smoke(root):
    photo = root / "照片.png"
    video = root / "短片.webm"
    pixbuf = GdkPixbuf.Pixbuf.new(GdkPixbuf.Colorspace.RGB, False, 8, 200, 100)
    pixbuf.fill(0x229944FF)
    pixbuf.savev(str(photo), "png", [], [])
    write_video(video)

    store = SettingsStore(root / "相册", root / "data")
    window = Gtk.Window()
    status = []
    updates = []
    media = Media(window, store.photo_directory, updates.append, status.append, "/bin/false",
                  store=store)
    try:
        assert media._import_paths([photo, video, photo])
        wait_for(lambda: not media.busy)
        assert status[-1] == "已导入 3 项", status
        paths = {path.name: path for path in store.managed_photos()}
        assert set(paths) == {"照片.png", "照片-2.png", "短片.webm"}
        assert paths["照片.png"].read_bytes() == photo.read_bytes()

        gallery = []

        def inspect_gallery():
            gallery.extend(row[1] for row in media.rows)
            media.dialog.response(Gtk.ResponseType.CLOSE)
            return False

        GLib.idle_add(inspect_gallery)
        media.open()
        assert set(gallery) == set(paths)

        comparison = [str(paths["照片.png"]), "live", str(paths["短片.webm"])]
        assert media.restore(comparison)
        assert not updates
        wait_for(lambda: not media.busy)
        assert len(updates) == 1
        assert [key for key, _ in updates[-1]] == comparison
        assert updates[-1][1][1] is None and updates[-1][2][1] is not None

        playback = paths["短片.webm"]
        assert media._open_sources([playback], play_video=True)
        wait_for(lambda: updates[-1][0][0] == str(playback) and updates[-1][0][1] is not None)
        media._toggle()
        assert not media.playing
        media._seek(1.0)
        media.volume.set_value(0.2)
        assert abs(media.player.get_property("volume") - 0.2) < 1e-6
        media.show_live()
        assert updates[-1] == [("live", None)] and media.player is None

        started, proceed = threading.Event(), threading.Event()

        def slow_reader(*_):
            started.set()
            assert proceed.wait(5)

        with patch("linux_media.read_image", slow_reader):
            assert media._import_paths([photo])
            assert started.wait(5)
            media.close()
            proceed.set()
            wait_for(lambda: not media.busy)
        assert set(store.managed_photos()) == set(paths.values())
        checks = iter([False, True])
        try:
            copy_media(photo, store.photo_directory(), lambda: next(checks))
        except InterruptedError:
            pass
        else:
            raise AssertionError("取消后仍然导入了照片")
        assert set(store.photo_directory().iterdir()) == set(paths.values())
    finally:
        media.close()
        window.destroy()


if __name__ == "__main__":
    if not Gtk.init_check(None)[0]:
        raise SystemExit("需要可连接的 GTK 图形会话")
    Gst.init(None)
    with tempfile.TemporaryDirectory() as directory:
        smoke(Path(directory))
    print("Linux 相册测试通过")
