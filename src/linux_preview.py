"""Linux 实验版：由 Rust 入口传入展台的 USB 标识，使用系统桌面组件。"""

import argparse
import os
from pathlib import Path
import platform
import sys
import tempfile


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


def main():
    supported = set(sys.argv[1].split(","))
    parser = argparse.ArgumentParser(prog="easicam", description="Linux 实验展台")
    parser.add_argument("mode", choices=["show", "demo", "diagnose"], default="show", nargs="?")
    parser.add_argument("--smoke-photo", metavar="DIRECTORY", help="模拟画面保存一张照片后退出")
    args = parser.parse_args(sys.argv[2:])
    if args.smoke_photo and args.mode != "demo":
        parser.error("--smoke-photo 需要 demo 模式")
    if args.mode == "diagnose":
        print("架构:", platform.machine(), "内核:", platform.release())
        for line in Path("/etc/os-release").read_text().splitlines():
            if line.startswith("PRETTY_NAME="):
                print(line)
        print("桌面会话:", os.getenv("XDG_SESSION_TYPE", "未知"))
        for name, usb_id, index in video_nodes():
            print("/dev/" + name, usb_id, "接口索引", index,
                  "已识别展台" if usb_id in supported else "未启用")
    try:
        import gi
        gi.require_version("Gtk", "3.0")
        gi.require_version("Gst", "1.0")
        from gi.repository import Gdk, GLib, Gst, Gtk
        import cairo
    except (ImportError, ValueError) as error:
        sys.exit("缺少 GTK3、GStreamer 或 Python 图形组件：" + str(error))
    Gst.init(None)
    missing = [name for name in ("v4l2src", "decodebin", "jpegdec", "videoconvert",
                                 "videoscale", "gdkpixbufsink", "videotestsrc")
               if not Gst.ElementFactory.find(name)]
    if missing:
        sys.exit("缺少 GStreamer 插件：" + ", ".join(missing))
    if args.mode == "diagnose":
        print(Gst.version_string(), "GTK", Gtk.get_major_version(), Gtk.get_minor_version())
        return 0
    if not Gtk.init_check(None)[0]:
        sys.exit("无法连接桌面，请在大屏的图形会话中启动。")

    window = Gtk.Window(title="EasiCam · Linux 实验版")
    window.set_default_size(960, 600)
    layout = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6)
    window.add(layout)
    area = Gtk.DrawingArea()
    layout.pack_start(area, True, True, 0)
    bar = Gtk.Box(spacing=8)
    layout.pack_start(bar, False, False, 4)
    status = Gtk.Label()
    status.set_line_wrap(True)
    pipeline = sink = bus = None
    outcome = 1 if args.smoke_photo else 0

    def stop():
        nonlocal pipeline, sink, bus
        if pipeline is not None:
            bus.remove_signal_watch()
            pipeline.set_state(Gst.State.NULL)
            pipeline = sink = bus = None
        area.queue_draw()

    def failed(message):
        stop()
        status.set_text(message)
        print(message, file=sys.stderr)
        if args.smoke_photo:
            Gtk.main_quit()

    def event(current_bus, message):
        if current_bus != bus:
            return
        if message.type == Gst.MessageType.ERROR:
            failed(str(message.parse_error()[0]))
        elif message.type == Gst.MessageType.EOS:
            failed("视频流已结束，请重连展台。")

    def start(*_):
        nonlocal pipeline, sink, bus
        stop()
        source = "videotestsrc is-live=true pattern=ball"
        if args.mode != "demo":
            device = next((name for name, usb_id, index in video_nodes()
                           if usb_id in supported and index == "0"), None)
            if device is None:
                status.set_text("未发现支持的 USB 展台，接入后点“重连”。")
                return
            source = "v4l2src name=camera"
        try:
            pipeline = Gst.parse_launch(source + " ! decodebin ! queue max-size-buffers=1 "
                "max-size-bytes=0 max-size-time=0 leaky=downstream ! videoconvert ! videoscale "
                "! video/x-raw,width=(int)[1,1280],height=(int)[1,720],pixel-aspect-ratio=1/1 "
                "! gdkpixbufsink name=preview post-messages=false sync=false")
            if args.mode != "demo":
                pipeline.get_by_name("camera").set_property("device", "/dev/" + device)
            sink = pipeline.get_by_name("preview")
            bus = pipeline.get_bus()
            bus.add_signal_watch()
            bus.connect("message", event)
            if pipeline.set_state(Gst.State.PLAYING) == Gst.StateChangeReturn.FAILURE:
                failed("无法打开视频源，请检查设备是否被占用或缺少访问权限。")
                return
            status.set_text("模拟画面" if args.mode == "demo" else "/dev/" + device)
        except GLib.Error as error:
            failed(str(error))

    def draw(widget, context):
        context.set_source_rgb(0.08, 0.08, 0.08)
        context.paint()
        frame = sink.get_property("last-pixbuf") if sink else None
        if frame:
            w, h = widget.get_allocated_width(), widget.get_allocated_height()
            scale = min(w / frame.get_width(), h / frame.get_height())
            context.translate((w - scale * frame.get_width()) / 2,
                              (h - scale * frame.get_height()) / 2)
            context.scale(scale, scale)
            Gdk.cairo_set_source_pixbuf(context, frame, 0, 0)
            context.paint()

    def save(*_):
        frame = sink.get_property("last-pixbuf") if sink else None
        if not frame:
            status.set_text("还没有可拍摄的画面。")
            return False
        pictures = GLib.get_user_special_dir(GLib.UserDirectory.DIRECTORY_PICTURES)
        directory = (Path(args.smoke_photo) if args.smoke_photo else
                     Path(pictures or Path.home() / "Pictures") / "EasiCam")
        path = None
        try:
            directory.mkdir(parents=True, exist_ok=True)
            with tempfile.NamedTemporaryFile(prefix="展台-", suffix=".jpg", dir=directory,
                                             delete=False) as photo:
                path = photo.name
            frame.savev(path, "jpeg", ["quality"], ["92"])
            status.set_text("已保存 " + path)
            return True
        except (GLib.Error, OSError) as error:
            if path:
                Path(path).unlink()
            status.set_text(str(error))
            print(error, file=sys.stderr)
            return False

    def tick():
        nonlocal outcome
        area.queue_draw()
        if args.smoke_photo and sink and sink.get_property("last-pixbuf"):
            outcome = 0 if save() else 1
            Gtk.main_quit()
            return False
        return True

    area.connect("draw", draw)
    for title, action in [("拍照", save), ("重连", start), ("退出", lambda *_: window.close())]:
        button = Gtk.Button(label=title)
        button.set_size_request(88, 52)
        button.connect("clicked", action)
        bar.pack_start(button, False, False, 0)
    bar.pack_start(status, True, True, 4)
    window.connect("destroy", lambda *_: Gtk.main_quit())
    window.show_all()
    GLib.idle_add(start)
    GLib.timeout_add(33, tick)
    if args.smoke_photo:
        GLib.timeout_add_seconds(15, Gtk.main_quit)
    Gtk.main()
    stop()
    return outcome


if __name__ == "__main__":
    sys.exit(main())
