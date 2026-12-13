"""验证拍照方向和相册、拍照共用的白板命令，不连接真实白板。"""

import subprocess
import sys
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

import gi

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))


class MediaHelpers(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        gi.require_version("GdkPixbuf", "2.0")
        gi.require_version("Gtk", "3.0")
        gi.require_version("Gst", "1.0")
        import linux_media

        cls.media = linux_media

    def test_rotation_and_mirror_match_preview(self):
        media = self.media
        pixels = bytes(component for i in range(6) for component in (i, 32, 127, 255))
        source = media.GdkPixbuf.Pixbuf.new_from_bytes(
            media.GLib.Bytes.new(pixels), media.GdkPixbuf.Colorspace.RGB, True, 8, 3, 2, 12
        )
        self.assertIs(media.orient_photo(source, 4, False), source)
        for turns, rows in enumerate([
            [[0, 1, 2], [3, 4, 5]],
            [[3, 0], [4, 1], [5, 2]],
            [[5, 4, 3], [2, 1, 0]],
            [[2, 5], [1, 4], [0, 3]],
        ]):
            for mirror in (False, True):
                frame = media.orient_photo(source, turns, mirror)
                expected = [value for row in rows for value in (row[::-1] if mirror else row)]
                self.assertEqual(list(frame.get_pixels()[::4]), expected)
                self.assertEqual((frame.get_width(), frame.get_height()), (len(rows[0]), len(rows)))
        instrumented = Mock()
        media.orient_photo(instrumented, -1, False)
        instrumented.rotate_simple.assert_called_once_with(media.GdkPixbuf.PixbufRotation.COUNTERCLOCKWISE)

    def test_whiteboard_keeps_paths_separate_and_reports_errors(self):
        with patch.object(self.media.subprocess, "run") as run:
            run.return_value = subprocess.CompletedProcess([], 0)
            self.media.run_whiteboard("app", "whiteboard-check")
            self.assertEqual(run.call_args[1]["timeout"], 12)
            self.media.run_whiteboard("app", "whiteboard-send", "作业 1.jpg", "2.jpg", timeout=8)
            self.assertEqual(run.call_args[0][0], ["app", "whiteboard-send", "作业 1.jpg", "2.jpg"])
            self.assertEqual(run.call_args[1]["timeout"], 8)
            for message, expected in [(" 白板未启动\n", "白板未启动"), ("", "希沃白板未响应")]:
                run.return_value = subprocess.CompletedProcess([], 1, stderr=message)
                with self.assertRaisesRegex(OSError, expected):
                    self.media.run_whiteboard("app", "whiteboard-check")
