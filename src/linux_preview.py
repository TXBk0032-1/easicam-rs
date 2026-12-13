"""Linux 展台入口。控制命令也可在无图形会话的终端使用。"""

import argparse
import json
from contextlib import ExitStack
import logging
from logging.handlers import RotatingFileHandler
import os
from pathlib import Path
import platform
import sys
import tempfile

# -I 模式下只加入与此入口一同安装的模块。
sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))

from linux_resident import Resident, ResidentError, request


def video_nodes(root=Path("/sys/class/video4linux")):
    for node in sorted(root.glob("video*")):
        try:
            for parent in node.resolve().parents:
                if (parent / "idVendor").exists():
                    vid = (parent / "idVendor").read_text().strip()
                    pid = (parent / "idProduct").read_text().strip()
                    yield node.name, (vid + ":" + pid).lower(), (node / "index").read_text().strip()
                    break
        except OSError:
            continue


def setup_log():
    state = Path(os.getenv("XDG_STATE_HOME") or Path.home() / ".local/state")
    directory = state / "easicam/logs"
    try:
        directory.mkdir(mode=0o700, parents=True, exist_ok=True)
        log = RotatingFileHandler(str(directory / "current.log"), maxBytes=5*1024*1024,
                                  backupCount=1, encoding="utf-8")
        log.setFormatter(logging.Formatter("%(asctime)s %(levelname)s %(message)s"))
        logging.getLogger().addHandler(log)
        logging.getLogger().setLevel(logging.INFO)
    except OSError as error:
        print("无法创建诊断日志：", error, file=sys.stderr)


def reply(result):
    if result is None:
        print("not running")
        return 0
    print(result.get("message") or result.get("error") or "ok")
    return 0 if result.get("ok") else 1


def main():
    supported = {"%04x:%04x" % tuple(p["video"]): p for p in json.loads(sys.argv[1])}
    executable = sys.argv[2]
    parser = argparse.ArgumentParser(prog="easicam", description="Linux 教学展台")
    parser.add_argument("mode", choices=["show", "resident", "demo", "diagnose", "status",
                                         "release", "quit"], default="show", nargs="?")
    parser.add_argument("--debug", action="store_true", help="记录预览帧率")
    parser.add_argument("--smoke-photo", metavar="DIRECTORY", help="模拟画面拍照后退出")
    args = parser.parse_args(sys.argv[3:])
    if args.smoke_photo and args.mode != "demo":
        parser.error("--smoke-photo 需要 demo 模式")
    if args.mode in ("status", "release", "quit"):
        return reply(request(args.mode))
    with ExitStack() as stack:
        resident = None
        if args.mode in ("show", "resident"):
            resident = Resident.acquire()
            if resident is None:
                command = ("show-debug" if args.debug else "show") if args.mode == "show" else "status"
                result = request(command, wait=True)
                if result is not None:
                    return reply(result)
                resident = Resident.acquire()
                if resident is None:
                    raise ResidentError("已有展台进程尚未响应")
            stack.enter_context(resident)
        try:
            import gi
            gi.require_version("Gtk", "3.0")
            gi.require_version("Gst", "1.0")
            from gi.repository import GLib, Gst, Gtk
            import cairo
        except (ImportError, ValueError) as error:
            sys.exit("缺少 GTK3、GStreamer 或 Python 图形组件：" + str(error))
        Gst.init(None)
        if args.mode == "diagnose":
            print("架构:", platform.machine(), "内核:", platform.release())
            for line in Path("/etc/os-release").read_text().splitlines():
                if line.startswith("PRETTY_NAME="):
                    print(line)
            print("桌面会话:", os.getenv("XDG_SESSION_TYPE", "未知"))
            print(Gst.version_string(), "GTK", Gtk.get_major_version(), Gtk.get_minor_version(),
                  "Cairo", cairo.cairo_version_string())
            for name, usb_id, index in video_nodes():
                print("/dev/" + name, usb_id, "接口索引", index,
                      supported.get(usb_id, {}).get("name", "未启用"))
        missing = [name for name in ("v4l2src", "decodebin", "jpegdec", "videoconvert",
                                     "videoscale", "gdkpixbufsink", "videotestsrc", "playbin")
                   if not Gst.ElementFactory.find(name)]
        if missing:
            sys.exit("缺少 GStreamer 插件：" + ", ".join(missing))
        if args.mode == "diagnose":
            return 0
        if not Gtk.init_check(None)[0]:
            sys.exit("无法连接桌面，请在大屏的图形会话中启动。")

        from linux_settings import SettingsStore
        from linux_window import Presenter
        setup_log()
        pictures = GLib.get_user_special_dir(GLib.UserDirectory.DIRECTORY_PICTURES)
        temporary = None
        photo_root = Path(pictures or Path.home() / "Pictures") / "EasiCam"
        if args.smoke_photo:
            temporary = Path(stack.enter_context(tempfile.TemporaryDirectory())) / "config"
        elif args.mode == "demo":
            temporary = Path(os.getenv("XDG_CONFIG_HOME") or Path.home() / ".config") / "easicam-demo" / "settings"
            photo_root = photo_root / "演示"
        store = SettingsStore(photo_root, root=temporary)
        view = None
        outcome = 1 if args.smoke_photo else 0

        def close():
            nonlocal view
            if view:
                view.close()
                view = None
            if not resident:
                Gtk.main_quit()

        def finished(ok):
            nonlocal outcome
            outcome = 0 if ok else 1
            Gtk.main_quit()

        def control(command):
            nonlocal view
            if command == "show-debug":
                args.debug = True
                command = "show"
            if command == "show":
                if view is None:
                    view = Presenter(store, executable, args, supported, video_nodes, close, finished)
                view.present()
            elif command == "release":
                close()
            elif command == "quit":
                close()
                GLib.idle_add(Gtk.main_quit)
            return {"ok": True, "message": {"show": "shown", "release": "released",
                    "quit": "quitting", "status": "alive" if view else "resident"}[command]}

        if resident:
            GLib.timeout_add(80, resident.poll, control)
        if args.mode != "resident":
            control("show")
        try:
            Gtk.main()
        finally:
            if view:
                view.close()
        return outcome


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (ResidentError, OSError) as error:
        sys.exit(str(error))
