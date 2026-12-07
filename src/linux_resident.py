"""Linux 常驻实例的本地控制。"""

import fcntl
import json
import os
from pathlib import Path
import socket
import stat
import struct
import time


COMMANDS = {"show", "show-debug", "status", "release", "quit"}
COMMAND_LIMIT = 32
REPLY_LIMIT = 4096
CLIENT_LIMIT = 16
CLIENT_TIMEOUT = 1.0
REQUEST_TIMEOUT = 5.0


class ResidentError(Exception):
    pass


def _check_directory(path):
    info = path.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
        raise ResidentError(f"目录必须归当前用户所有，且仅当前用户可访问：{path}")


def _socket_path():
    runtime = os.environ.get("XDG_RUNTIME_DIR")
    if runtime:
        root = Path(runtime)
        if not root.is_absolute():
            raise ResidentError("XDG_RUNTIME_DIR 必须为绝对路径")
        _check_directory(root)
        directory = root / "easicam"
    else:
        directory = Path("/tmp") / f"easicam-{os.getuid()}"
    directory.mkdir(mode=0o700, exist_ok=True)
    _check_directory(directory)
    path = directory / "control.sock"
    if len(os.fsencode(path)) >= 108:
        raise ResidentError("常驻控制套接字路径过长，请检查 XDG_RUNTIME_DIR")
    return path


def _check_socket(path):
    info = path.lstat()
    if not stat.S_ISSOCK(info.st_mode) or info.st_uid != os.getuid():
        raise ResidentError(f"常驻控制路径不是当前用户的套接字：{path}")


def _check_file(descriptor, path):
    info = os.fstat(descriptor)
    if (not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid()
            or info.st_mode & 0o077 or info.st_nlink != 1):
        raise ResidentError(f"文件必须归当前用户独占：{path}")


def _unlink_socket(path):
    try:
        _check_socket(path)
        path.unlink()
    except FileNotFoundError:
        pass


def _peer_is_owner(client):
    credentials = client.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, struct.calcsize("3i"))
    _, uid, _ = struct.unpack("3i", credentials)
    return uid == os.getuid()


def _connect(client, path):
    try:
        _check_socket(path)
        client.connect(str(path))
    except (FileNotFoundError, ConnectionRefusedError):
        return False
    if not _peer_is_owner(client):
        raise ResidentError("常驻控制连接与当前用户不匹配")
    return True


def request(command, wait=False):
    """向 GTK 主循环发送命令；实例不存在时返回 None。"""
    if command not in COMMANDS:
        raise ValueError(command)
    path = _socket_path()
    deadline = time.monotonic() + REQUEST_TIMEOUT
    while True:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
            try:
                client.settimeout(max(0.001, deadline - time.monotonic()))
                if _connect(client, path):
                    client.sendall(command.encode("ascii") + b"\n")
                    with client.makefile("rb") as replies:
                        result = _read_reply(replies)
                        if command == "quit" and result["ok"]:
                            client.settimeout(max(0.001, deadline - time.monotonic()))
                            if replies.read(1):
                                raise ResidentError("常驻进程返回了多余的响应")
                    return result
            except (socket.timeout, ConnectionResetError, BrokenPipeError) as error:
                raise ResidentError("常驻进程未响应，请检查或关闭该进程后再试") from error
        if not wait or time.monotonic() >= deadline:
            return None
        time.sleep(0.05)


def _read_reply(replies):
    reply = replies.readline(REPLY_LIMIT + 1)
    if len(reply) > REPLY_LIMIT or not reply.endswith(b"\n"):
        raise ResidentError("常驻进程未返回完整响应")
    try:
        result = json.loads(reply)
        if not isinstance(result, dict) or not isinstance(result.get("ok"), bool):
            raise ValueError
    except (ValueError, RecursionError) as error:
        raise ResidentError("常驻进程返回了无效响应") from error
    return result


class Resident:
    def __init__(self, path, lock, listener):
        self.path = path
        self.lock = lock
        self.listener = listener
        self.clients = {}
        self.quitting = None

    @classmethod
    def acquire(cls):
        """锁贯穿启动、GTK 运行和清理；只有持锁者可以移除失效套接字。"""
        path = _socket_path()
        lock_path = path.with_name("instance.lock")
        lock = os.open(lock_path, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)
        listener = None
        bound = False
        acquired = False
        try:
            _check_file(lock, lock_path)
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                return None

            try:
                _check_socket(path)
            except FileNotFoundError:
                pass
            else:
                with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as probe:
                    probe.settimeout(CLIENT_TIMEOUT)
                    if _connect(probe, path):
                        return None
                _unlink_socket(path)

            listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            listener.bind(str(path))
            bound = True
            path.chmod(0o600)
            listener.listen(CLIENT_LIMIT)
            listener.setblocking(False)
            resident = cls(path, lock, listener)
            acquired = True
            return resident
        finally:
            if not acquired:
                try:
                    if listener is not None:
                        listener.close()
                    if bound:
                        _unlink_socket(path)
                finally:
                    os.close(lock)

    def __enter__(self):
        return self

    def __exit__(self, *_):
        try:
            self.listener.close()
            _unlink_socket(self.path)
        finally:
            os.close(self.lock)
            for client in self.clients:
                client.close()

    def poll(self, handler):
        """在 GTK 线程派发命令，只进行有界的非阻塞 I/O。"""
        now = time.monotonic()
        while len(self.clients) < CLIENT_LIMIT:
            try:
                client, _ = self.listener.accept()
            except (BlockingIOError, ConnectionAbortedError):
                break
            client.setblocking(False)
            if not _peer_is_owner(client):
                client.close()
                break
            self.clients[client] = (now + CLIENT_TIMEOUT, bytearray())

        for client, (deadline, command) in list(self.clients.items()):
            if client is self.quitting:
                continue
            keep = False
            try:
                if now < deadline:
                    keep = self._read_command(client, command, handler)
            except OSError:
                pass
            if not keep:
                client.close()
                del self.clients[client]
        return True

    def _read_command(self, client, command, handler):
        try:
            data = client.recv(COMMAND_LIMIT + 1 - len(command))
        except BlockingIOError:
            return True
        if not data:
            return False
        command.extend(data)
        if len(command) <= COMMAND_LIMIT and b"\n" not in command:
            return True
        name = command[:-1].decode("ascii", errors="replace")
        if self.quitting is not None:
            result = {"ok": False, "error": "常驻进程正在退出"}
        elif command.endswith(b"\n") and name in COMMANDS:
            try:
                result = handler(name)
            except (OSError, ValueError, RuntimeError) as error:
                result = {"ok": False, "error": str(error)}
            if name == "quit" and result.get("ok"):
                self.quitting = client
        else:
            result = {"ok": False, "error": "未知的常驻控制命令"}
        reply = json.dumps(result, ensure_ascii=False).encode("utf-8") + b"\n"
        if len(reply) > REPLY_LIMIT:
            reply = '{"ok":false,"error":"常驻响应过大"}\n'.encode("utf-8")
        client.sendall(reply)
        return client is self.quitting
