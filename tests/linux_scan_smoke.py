"""无需显示器或摄像头，验证 Linux 自动扫描和 JPEG 导出。"""

from pathlib import Path
import sys
from tempfile import TemporaryDirectory
from time import monotonic, sleep

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
from linux_scan import GdkPixbuf, GLib, ScanController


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


def main():
    executable = Path(sys.argv[1]).resolve()
    serial, frame = 0, document()
    saved, messages, changes = [], [], []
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
