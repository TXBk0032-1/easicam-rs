import concurrent.futures
import json
import os
from pathlib import Path
import socket
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))
import linux_resident


@unittest.skipUnless(sys.platform.startswith("linux"), "仅在 Linux 上运行")
class ResidentTests(unittest.TestCase):
    def setUp(self):
        runtime = tempfile.TemporaryDirectory(prefix="easicam-test-")
        self.addCleanup(runtime.cleanup)
        self.runtime = Path(runtime.name)
        environment = patch.dict(os.environ, {"XDG_RUNTIME_DIR": runtime.name})
        environment.start()
        self.addCleanup(environment.stop)
        self.socket = self.runtime / "easicam" / "control.sock"

    def poll_until(self, resident, finished, handler):
        deadline = time.monotonic() + 2
        while not finished():
            self.assertLess(time.monotonic(), deadline, "常驻命令未在期限内处理")
            resident.poll(handler)
            time.sleep(0.001)

    def test_single_instance_and_commands(self):
        visible = False

        def handle(command):
            nonlocal visible
            if command == "show":
                visible = True
            elif command == "release":
                visible = False
            return {"ok": True, "visible": visible}

        self.assertIsNone(linux_resident.request("status"))
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as client:
            with linux_resident.Resident.acquire() as resident:
                self.assertIsNone(linux_resident.Resident.acquire())
                self.assertEqual(self.socket.parent.stat().st_mode & 0o777, 0o700)
                self.assertEqual(self.socket.stat().st_mode & 0o777, 0o600)
                for command, expected in [("status", False), ("show", True),
                                          ("release", False), ("show", True)]:
                    result = client.submit(linux_resident.request, command)
                    self.poll_until(resident, result.done, handle)
                    self.assertEqual(result.result(), {"ok": True, "visible": expected})
        self.assertIsNone(linux_resident.request("status"))

    def test_startup_wait_and_quit_after_cleanup(self):
        commands = []

        def handle(command):
            commands.append(command)
            return {"ok": True}

        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as client:
            show = client.submit(linux_resident.request, "show", True)
            with linux_resident.Resident.acquire() as resident:
                self.poll_until(resident, show.done, handle)
                self.assertTrue(show.result()["ok"])
                quit_result = client.submit(linux_resident.request, "quit")
                self.poll_until(resident, lambda: "quit" in commands, handle)
                self.assertFalse(quit_result.done())
                self.assertIsNone(linux_resident.Resident.acquire())
            self.assertTrue(quit_result.result(timeout=1)["ok"])
        with linux_resident.Resident.acquire():
            self.assertTrue(self.socket.exists())

    def test_unresponsive_instance_keeps_its_lock(self):
        with linux_resident.Resident.acquire():
            with patch.object(linux_resident, "REQUEST_TIMEOUT", 0.02):
                with self.assertRaises(linux_resident.ResidentError):
                    linux_resident.request("show")
            self.assertIsNone(linux_resident.Resident.acquire())

    def test_stale_socket_and_foreign_files(self):
        self.socket.parent.mkdir(mode=0o700)
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as stale:
            stale.bind(str(self.socket))
        with linux_resident.Resident.acquire():
            self.assertIsNone(linux_resident.Resident.acquire())
        target = self.runtime / "keep"
        target.write_text("保留", encoding="utf-8")
        self.socket.symlink_to(target)
        with self.assertRaises(linux_resident.ResidentError):
            linux_resident.Resident.acquire()
        self.assertTrue(self.socket.is_symlink())
        self.assertEqual(target.read_text(encoding="utf-8"), "保留")

    def test_rejects_shared_runtime_path(self):
        self.runtime.chmod(0o755)
        with self.assertRaises(linux_resident.ResidentError):
            linux_resident.Resident.acquire()
        self.assertFalse(self.socket.parent.exists())

    def test_incomplete_client_does_not_block_status(self):
        with linux_resident.Resident.acquire() as resident:
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as partial:
                partial.connect(str(self.socket))
                partial.sendall(b"rel")
                with concurrent.futures.ThreadPoolExecutor(max_workers=1) as client:
                    result = client.submit(linux_resident.request, "status")
                    self.poll_until(resident, result.done, lambda command: {"ok": command == "status"})
                    self.assertTrue(result.result()["ok"])

    def test_protocol_handles_fragmented_and_unknown_commands(self):
        resident = linux_resident.Resident(None, None, None)
        left, right = socket.socketpair()
        with left, right:
            command = bytearray()

            def handle(name):
                return {"ok": True, "command": name}

            left.sendall(b"sta")
            self.assertTrue(resident._read_command(right, command, handle))
            left.sendall(b"tus\n")
            self.assertFalse(resident._read_command(right, command, handle))
            self.assertEqual(json.loads(left.recv(256)), {"ok": True, "command": "status"})
            left.sendall(b"unknown\n")
            self.assertFalse(resident._read_command(right, bytearray(), handle))
            self.assertFalse(json.loads(left.recv(256))["ok"])


if __name__ == "__main__":
    unittest.main()
