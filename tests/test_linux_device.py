import errno
from fractions import Fraction
from pathlib import Path
import struct
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
import linux_device as device


def camera_format(width, height, fps, subtype=b"MJPG"):
    return device.CaptureFormat(subtype, width, height, Fraction(fps))


class CaptureFormats(unittest.TestCase):
    def test_high_rate_skips_slow_1080p(self):
        modes = [camera_format(1920, 1080, 10), camera_format(1280, 720, 30)]
        self.assertEqual(device.choose_format(modes), modes[1])
        self.assertEqual(device.choose_format(modes, (1920, 1080)), modes[0])
        self.assertEqual(device.choose_format(modes, prefer_high_frame_rate=False), modes[0])

    def test_high_resolution_only_prefers_live_stream(self):
        for size in [(2400, 2096), (3264, 2448), (2560, 1440)]:
            modes = [camera_format(4224, 3120, 5), camera_format(*size, 20)]
            for high in (True, False):
                self.assertEqual(device.choose_format(modes, None, high), modes[1])
                self.assertEqual(device.choose_format(modes, (4224, 3120), high), modes[0])

    def test_low_rate_still_avoids_stuttering_mjpeg(self):
        modes = [camera_format(3264, 2448, 5), camera_format(3264, 2448, 10, b"YUYV")]
        for size in (None, (3264, 2448)):
            self.assertEqual(device.choose_format(modes, size, False), modes[1])

    def test_preview_and_explicit_preferences(self):
        formats = [
            camera_format(2592, 1944, 20),
            camera_format(1920, 1080, 5),
            camera_format(1280, 720, 20, b"YUYV"),
            camera_format(1280, 720, 10),
            camera_format(1280, 720, 20),
        ]
        self.assertEqual(device.choose_format(formats), formats[-1])
        self.assertEqual(device.choose_format(formats, (2592, 1944)), formats[0])
        self.assertEqual(device.choose_format(formats, [640, 480], False), formats[3])
        self.assertEqual(device.choose_format(formats, (2592, 1944), False, True), formats[4])
        self.assertEqual(device.choose_format(formats[:2], dynamic=True), formats[1])

    def test_rate_uses_nearest_frame_interval_and_prefers_mjpeg(self):
        formats = [
            camera_format(1920, 1080, 20, b"YUYV"),
            camera_format(1920, 1080, 30),
            camera_format(1920, 1080, 15),
        ]
        self.assertEqual(device.choose_format(formats), formats[1])
        self.assertEqual(device.choose_format(formats, prefer_high_frame_rate=False), formats[2])

    def test_v4l2_interval_is_in_seconds_per_frame(self):
        pixel_format = struct.unpack("=I", b"MJPG")[0]

        def ioctl(fd, kind, action, data, direction=3):
            self.assertEqual((fd, kind, direction), (1, "V", 3))
            index, _, = struct.unpack_from("=II", data)
            if index:
                raise OSError(errno.EINVAL, "end of enumeration")
            if action == 2:
                self.assertEqual(len(data), 64)
                struct.pack_into("=I", data, 44, pixel_format)
            elif action == 74:
                self.assertEqual(len(data), 44)
                struct.pack_into("=III", data, 8, 1, 1280, 720)
            elif action == 75:
                self.assertEqual(len(data), 52)
                self.assertEqual(struct.unpack_from("=IIII", data), (0, pixel_format, 1280, 720))
                struct.pack_into("=III", data, 16, 1, 1001, 30000)
            else:
                self.fail("Unexpected ioctl: {}".format(action))
            return data

        with patch.object(device, "ioctl", ioctl):
            self.assertEqual(list(device.camera_formats(1)),
                             [camera_format(1280, 720, Fraction(30000, 1001))])


class HidTests(unittest.TestCase):
    def test_sc03_rejects_ambiguous_pairing(self):
        with tempfile.TemporaryDirectory() as folder:
            hub = Path(folder) / "1-2"

            def port(name, ids):
                node = hub / name
                node.mkdir(parents=True)
                for key, value in zip(("idVendor", "idProduct"), ids.split(":")):
                    (node / key).write_text(value)
                return node

            video = port("1-2.1", "15aa:1555")
            hid = port("1-2.2", "1ff7:0f16")
            self.assertEqual(device.paired_usb(video, "15aa:1555", "1ff7:0f16"), hid)
            port("1-2.3", "1ff7:0f16")
            self.assertIsNone(device.paired_usb(video, "15aa:1555", "1ff7:0f16"))


    def test_reads_and_pads_the_presenter_report(self):
        descriptor = bytes.fromhex("06 00 ff 85 aa 75 08 95 3f 81 02 91 02")
        self.assertEqual(device.hid_report_layout(descriptor), (0xAA, 64, 64))
        response = device.hid_output(device.HEARTBEAT, 0xAA, 64)
        self.assertEqual(len(response), 64)
        self.assertEqual(response[:5], b"\xaa\xbb\xcc\x04\x00")
        self.assertEqual(response[5:], bytes(59))
        self.assertEqual(device.hid_event(b"\xaa\xbb\xcc\x01\x05"), ("action", "capture"))
        self.assertEqual(device.hid_event(b"\xaa\xbb\xcc\x04\x01"), ("heartbeat", None))
        self.assertEqual(device.hid_event(b"\xaa\xbb\xcc\x02\x01\x00\x00\x01\x32\x00"),
                         ("light", (True, 50)))
        self.assertIsNone(device.hid_event(b"\xaa\xbb\xcc\x05\x00"))
        self.assertIsNone(device.hid_event(b"\x00\xbb\xcc\x01\x05"))

    def test_input_only_presenter_and_unrelated_reports(self):
        presenter = bytes.fromhex("85 aa 75 08 95 3f 81 02")
        keyboard = bytes.fromhex("75 08 95 08 81 02 95 01 91 02")
        self.assertEqual(device.hid_report_layout(presenter), (0xAA, 64, 0))
        self.assertIsNone(device.hid_report_layout(keyboard))
        self.assertIsNone(device.hid_report_layout(bytes.fromhex("fe 04")))

    def test_hid_selection_uses_physical_usb_path(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            nodes = root / "class"
            nodes.mkdir()
            for n in range(2):
                usb = root / f"usb{n}"
                raw = usb / "interface" / f"hidraw{n}"
                raw.mkdir(parents=True)
                (usb / "idVendor").write_text("1ff7\n")
                (usb / "idProduct").write_text("0f51\n")
                (nodes / raw.name).symlink_to(raw)
            self.assertEqual([(node.name, descriptor) for node, descriptor in
                              device.hid_nodes(root / "usb1", nodes)], [("hidraw1", None)])

    def test_lamp_cycles_by_model(self):
        self.assertEqual(device.next_light("Switch", False, 0), 50)
        self.assertEqual(device.next_light("Switch", True, 50), 0)
        self.assertEqual([device.next_light("ThreeLevel", True, level)
                          for level in (0, 25, 50, 70)], [25, 50, 70, 0])


class VideoControlsTests(unittest.TestCase):
    def test_auto_exposure_falls_back_to_aperture_priority_and_manual(self):
        video = device.VideoControls(0)
        with patch.object(video, "put", side_effect=[OSError(errno.ERANGE, ""), None, None]) as put:
            video.automatic_exposure(True)
            video.automatic_exposure(False)
        self.assertEqual([call[0] for call in put.call_args_list],
                         [(device.EXPOSURE_AUTO, mode) for mode in (0, 3, 1)])

    def test_text_preset_differs_by_model_and_clamps_to_control_range(self):
        video = device.VideoControls(0)
        with patch.object(video, "query", return_value=device.ControlRange(0, 85, 5, 50)):
            with patch.object(video, "put") as put:
                video.picture("text", (90, 80))
                video.picture("text", (20, 76))
        self.assertEqual([call[0] for call in put.call_args_list],
                         [(device.BRIGHTNESS, 85), (device.CONTRAST, 80),
                          (device.BRIGHTNESS, 20), (device.CONTRAST, 75)])


if __name__ == "__main__":
    unittest.main()
