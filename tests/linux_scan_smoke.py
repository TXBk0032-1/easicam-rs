"""无需显示器或摄像头，验证 Linux 自动扫描和 JPEG 导出。"""

from pathlib import Path
import sys
from time import sleep, monotonic
from tempfile import TemporaryDirectory


sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
from linux_scan import GdkPixbuf, GLib, ScanController, DeskController
from linux_settings import SettingsStore


def document():
    width, height = 400, 300
    row_bytes = width * 3
    pixels = bytearray([24, 34, 39] * width * height)
    for y in range(48, 231):
        for x in range(70, 330):
            ink = 95 < x < 307 and 65 < y < 220 and y % 11 < 2
            offset = y * row_bytes + x * 3
            pixels[offset:offset + 3] = b"\x2d\x2d\x2d" if ink else b"\xe0\xe4\xd4"
    return GdkPixbuf.Pixbuf.new_from_bytes(GLib.Bytes.new(pixels),
        GdkPixbuf.Colorspace.RGB, False, 8, width, height, row_bytes)


def wait(controller, predicate, timeout):
    deadline = monotonic() + timeout
    while not predicate() and monotonic() < deadline:
        controller.tick()
        sleep(0.02)
    return predicate()


def test_desk(executable, folder, frame):
    store = SettingsStore(Path(folder) / "photos", Path(folder) / "config")
    messages = []
    desk = DeskController(executable, store, messages.append)

    def result(device):
        end = monotonic() + 8
        out = desk.tick(device, frame)
        while desk.future is not None and monotonic() < end:
            sleep(0.01)
            out = desk.tick(device, None) or out
        assert desk.future is None, messages
        return out

    try:
        assert result("A") == frame
        desk.request(False)
        for _ in range(3):
            result("A")
        assert "A@400x300" in store.settings["desk_calibration"], messages
        corrected = result("A")
        assert corrected is not None and corrected.get_width() == 400
        assert corrected.get_height() == 300 and corrected is not frame
        assert result("B") == frame
        assert desk.corners is None
        result("A")
        assert desk.corners
        desk.request(True)
        assert not store.settings["desk_calibration"]
        assert result("A") == frame
        desk.request(False)
        desk.tick("A", frame)
        desk.detach()
        assert result("B") == frame
        assert not store.settings["desk_calibration"]
    finally:
        desk.close()


def main():
    executable = Path(sys.argv[1]).resolve()
    serial, frame = 0, document()
    saved, messages, changes = [], [], []
    with TemporaryDirectory() as folder:
        test_desk(executable, folder, frame)
    with TemporaryDirectory() as folder:
        controller = ScanController(executable, Path(folder), lambda: (serial, frame),
                                    messages.append, changes.append, saved.append,
                                    orientation=lambda: (1, True))
        try:
            controller.start("text")
            assert not wait(controller, lambda: controller.status == "search", 0.5), messages
            serial += 1
            assert wait(controller, lambda: controller.status == "search", 7), messages
            assert not wait(controller, lambda: bool(saved), 0.5), messages
            serial += 1
            assert wait(controller, lambda: bool(saved), 8), messages
            assert controller.status == "finished", messages
            image = GdkPixbuf.Pixbuf.new_from_file(str(saved[0]))
            assert image.get_width() in range(181, 186), image.get_width()
            assert image.get_height() in range(258, 263), image.get_height()
            assert list(Path(folder).iterdir()) == saved
            controller.stop()
            assert controller.draw_frame(frame) is frame
            assert changes == [True, False]
            assert wait(controller, lambda: not controller.worker_running
                        and controller.future is None, 3)
        finally:
            controller.close()
    print("已用两个不同的摄像头帧完成扫描，并保存旋转后的 JPEG。")


if __name__ == "__main__":
    main()
