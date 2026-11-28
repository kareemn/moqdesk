#!/usr/bin/python3
"""Compare the native MoQDesk and TigerVNC viewers on an isolated Linux link."""

import argparse
from collections import defaultdict
from contextlib import ExitStack
import json
import math
import os
from pathlib import Path
import pwd
import random
import secrets
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import time

from Xlib import X, display
from Xlib.error import DisplayConnectionError


WIDTH, HEIGHT = 1280, 800
FPS = 10
MOQDESK_CAPTURE_FPS = 30
WARMUP = 3
DEADLINE = 1.0
MARK_X, MARK_Y, CELL = 16, 16, 16
HOST_IP, VIEW_IP = "192.0.2.1", "192.0.2.2"
LINK = "bench0"
PROFILES = (("Clean", ()), ("+50 ms RTT, 1% loss per direction", ("delay", "25ms", "loss", "1%")))
TICKS_PER_SECOND = os.sysconf("SC_CLK_TCK")


def run(*args, capture_output=False, **kwargs):
    return subprocess.run(args, check=True, timeout=10, capture_output=capture_output, **kwargs)


def setup_link(stack):
    host, view = (f"moqdesk-{os.getpid()}-{side}" for side in ("host", "view"))
    for ns in host, view:
        mask = signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGINT, signal.SIGTERM})
        try:
            run("ip", "netns", "add", ns)
            stack.callback(run, "ip", "netns", "del", ns)
        finally:
            signal.pthread_sigmask(signal.SIG_SETMASK, mask)
    run("ip", "-n", host, "link", "add", LINK, "type", "veth", "peer", "name", LINK, "netns", view)
    for ns, address in ((host, HOST_IP), (view, VIEW_IP)):
        run("ip", "netns", "exec", ns, "sysctl", "-eqw", "net.ipv6.conf.all.disable_ipv6=1")
        run("ip", "netns", "exec", ns, "ethtool", "-K", LINK,
            "tso", "off", "gso", "off", "gro", "off", "tx-udp-segmentation", "off")
        run("ip", "-n", ns, "addr", "add", f"{address}/30", "dev", LINK)
        for interface in "lo", LINK:
            run("ip", "-n", ns, "link", "set", interface, "up")
    return host, view


def link_bytes(namespace):
    result = run("ip", "-n", namespace, "-j", "-s", "link", "show", "dev", LINK, capture_output=True)
    stats = json.loads(result.stdout)[0]["stats64"]
    return stats["rx"]["bytes"] + stats["tx"]["bytes"]


def dropped_packets(namespace):
    result = run("ip", "netns", "exec", namespace, "tc", "-j", "-s",
                 "qdisc", "show", "dev", LINK, capture_output=True)
    return next(qdisc["drops"] for qdisc in json.loads(result.stdout) if qdisc["kind"] == "netem")


def cpu_seconds(*processes):
    ticks = 0
    for proc in processes:
        fields = Path(f"/proc/{proc.pid}/stat").read_text().rsplit(")", 1)[1].split()
        ticks += int(fields[11]) + int(fields[12])  # utime and stime
    return ticks / TICKS_PER_SECOND


def stop(proc):
    proc.terminate()
    try:
        proc.wait(timeout=3)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()


def endpoint(stack, user, home, auth, namespace, display_name, command):
    env = {
        "PATH": "/usr/bin:/bin",
        "HOME": str(home),
        "DISPLAY": display_name,
        "XAUTHORITY": str(auth),
        "WINIT_X11_SCALE_FACTOR": "1",
        "LANG": "C.UTF-8",
    }
    log = stack.enter_context(tempfile.TemporaryFile(mode="w+"))
    proc = subprocess.Popen(
        ["ip", "netns", "exec", namespace, "setpriv", "--reuid", str(user.pw_uid),
         "--regid", str(user.pw_gid), "--init-groups", "--no-new-privs", *command],
        env=env, stdin=subprocess.DEVNULL, stdout=log, stderr=log, start_new_session=True,
    )
    stack.callback(stop, proc)

    def check(show_log=False):
        code = proc.poll()
        if code is not None or show_log:
            log.seek(0)
            for line in log:
                if "moqdesk://" not in line:
                    print(line, end="", file=sys.stderr)
        if code is not None:
            raise RuntimeError(f"{Path(command[0]).name} exited with status {code}")

    return proc, check


def xserver(stack, user, home, auth, namespace):
    for _ in range(20):
        number = 100 + secrets.randbelow(900)
        if not Path(f"/tmp/.X{number}-lock").exists() and not Path(f"/tmp/.X11-unix/X{number}").exists():
            break
    else:
        raise RuntimeError("Could not find a free X display")
    name = f":{number}"
    run("xauth", "-q", "-f", auth, input=f"add {name} . {secrets.token_hex(16)}\n", text=True)
    os.chown(auth, user.pw_uid, user.pw_gid)
    process, check = endpoint(
        stack, user, home, auth, namespace, name,
        ["Xvfb", name, "-screen", "0", f"{WIDTH}x{HEIGHT}x24", "-dpi", "96",
         "-nolisten", "tcp", "-auth", str(auth)],
    )
    # Connect explicitly to the pathname socket shared across network namespaces.
    os.environ["XAUTHORITY"] = str(auth)
    until = time.monotonic() + 5
    while time.monotonic() < until:
        check()
        try:
            connection = display.Display(f"unix/{name}")
        except DisplayConnectionError:
            time.sleep(0.05)
        else:
            stack.callback(connection.close)
            return name, connection, process
    check(show_log=True)
    raise RuntimeError(f"Xvfb {name} did not start")


class Workload:
    def __init__(self, connection):
        self.connection = connection
        self.root = connection.screen().root
        self.canvas = self.root.create_pixmap(WIDTH, HEIGHT, 24)
        font = connection.open_font("fixed")
        self.bg = self.canvas.create_gc(foreground=0x172131)
        self.panel = self.canvas.create_gc(foreground=0x243247)
        self.text = self.canvas.create_gc(foreground=0xD6E2EF, font=font)
        self.black = self.canvas.create_gc(foreground=0)
        self.white = self.canvas.create_gc(foreground=0xFFFFFF)
        self.canvas.fill_rectangle(self.bg, 0, 0, WIDTH, HEIGHT)
        self.canvas.draw_text(self.text, 16, 68, "SYSTEM MONITOR  /  EVENT LOG")
        self.show(0)

    def show(self, serial):
        canvas = self.canvas
        canvas.fill_rectangle(self.panel, 16, 88, 880, 540)
        for row in range(28):
            event = serial + row
            canvas.draw_text(
                self.text, 36, 110 + row * 18,
                f"{event:06d}   worker-{event % 13:02d}   "
                f"{('scheduled', 'running', 'completed')[event % 3]:10s}   "
                f"queue={event * 7 % 89:02d}   duration={event * 11 % 251:03d} ms",
            )
        marker = 0xA000 | serial
        canvas.fill_rectangle(self.black, MARK_X, MARK_Y, CELL * 16, CELL)
        canvas.poly_fill_rectangle(
            self.white,
            [(MARK_X + bit * CELL, MARK_Y, CELL, CELL) for bit in range(16) if marker >> bit & 1],
        )
        x, y, w, h = (0, 0, WIDTH, HEIGHT) if serial == 0 else (16, 16, 880, 612)
        started = time.monotonic()
        self.root.copy_area(self.white, canvas, x, y, w, h, x, y)
        self.connection.flush()
        return started


def read_marker(root):
    image = root.get_image(MARK_X, MARK_Y + CELL // 2, CELL * 16, 1, X.ZPixmap, 0xFFFFFF)
    pixels = image.data
    # Xvfb's 24-bit TrueColor pixels occupy four bytes; summing is endian independent.
    marker = 0
    for bit in range(16):
        offset = (bit * CELL + CELL // 2) * 4
        marker |= (sum(pixels[offset:offset + 4]) > 384) << bit
    return marker & 0xFFF if marker >> 12 == 0xA else -1


def wait_for(predicate, checks, message, seconds=15):
    until = time.monotonic() + seconds
    while time.monotonic() < until:
        for check in checks:
            check()
        if predicate():
            return
        time.sleep(0.02)
    for check in checks:
        check(show_log=True)
    raise RuntimeError(message)


def probe_offsets(seconds):
    rng = random.Random(0)
    for second in range(seconds):
        # One probe in each capture-phase bin per second; shuffle to avoid tying
        # a phase to a particular workload update. Both viewers use this schedule.
        for slot, phase in enumerate(rng.sample(range(FPS), FPS)):
            yield second + slot / FPS + (phase + 0.5) / (FPS * MOQDESK_CAPTURE_FPS)


def measure(workload, screen, checks, sample, seconds):
    frames = seconds * FPS
    warmup_frames = WARMUP * FPS
    starts, latencies = {}, []
    serial, last_seen = 1, 0
    start = time.monotonic()
    offsets = probe_offsets(WARMUP + seconds)
    next_frame = start + next(offsets)
    baseline = finish = None
    while time.monotonic() < start + WARMUP + seconds + DEADLINE:
        for check in checks:
            check()
        now = time.monotonic()
        if baseline is None and now >= start + WARMUP:
            baseline = sample()
        if finish is None and now >= start + WARMUP + seconds:
            finish = sample()
        if now >= next_frame:
            if now - next_frame >= 1 / FPS:
                raise RuntimeError("Benchmark workload fell behind; rerun on an idle machine")
            shown = workload.show(serial)
            if serial > warmup_frames:
                starts[serial] = shown
            serial += 1
            next_frame = start + next(offsets, math.inf)
        seen = read_marker(screen)
        if seen > last_seen and seen in starts:
            elapsed = time.monotonic() - starts[seen]
            if elapsed <= DEADLINE:
                latencies.append(elapsed * 1000)
            last_seen = seen
        pause = min(0.005, next_frame - time.monotonic())
        if pause > 0:
            time.sleep(pause)
    if baseline is None or finish is None or len(starts) != frames:
        raise RuntimeError("Incomplete benchmark measurement")
    elapsed, wire, host, viewer = (end - begin for begin, end in zip(baseline, finish))
    return latencies, frames, wire * 8 / elapsed / 1e6, host * 100 / elapsed, viewer * 100 / elapsed


def trial(user, namespaces, binaries, protocol, port, seconds):
    host_ns, view_ns = namespaces
    with tempfile.TemporaryDirectory(prefix="moqdesk-bench-") as directory, ExitStack() as stack:
        work = Path(directory)
        work.chmod(0o711)
        auth = work / "Xauthority"
        auth.touch(mode=0o600)
        home = work / "home"
        home.mkdir(mode=0o700)
        os.chown(home, user.pw_uid, user.pw_gid)
        host_display, source, host_x = xserver(stack, user, home, auth, host_ns)
        view_display, sink, view_x = xserver(stack, user, home, auth, view_ns)
        workload = Workload(source)
        screen = sink.screen().root

        if protocol == "MoQDesk":
            ticket = home / "ticket"
            host_cmd = [binaries / "moqdesk-host", "--listen", f"{HOST_IP}:{port}", "--public-host",
                        HOST_IP, "--ticket-file", ticket, "--fps", str(MOQDESK_CAPTURE_FPS)]
        else:
            host_cmd = ["X0tigervnc", "-interface", HOST_IP, "-rfbport", str(port), "-SecurityTypes=TLSNone"]
        host, check_host = endpoint(stack, user, home, auth, host_ns, host_display, host_cmd)
        if protocol == "MoQDesk":
            wait_for(lambda: ticket.exists() and ticket.stat().st_size, [check_host], "No MoQDesk ticket")
            view_cmd = [binaries / "moqdesk-view", ticket.read_text().strip()]
        else:
            wait_for(
                lambda: run("ip", "netns", "exec", host_ns, "ss", "-Hlt", f"sport = :{port}",
                            capture_output=True).stdout,
                [check_host], "TigerVNC server did not listen",
            )
            view_cmd = ["xtigervncviewer", "-SecurityTypes=TLSNone", "-FullScreen=1", "-RemoteResize=0",
                        "-AutoSelect=0", "-PreferredEncoding=Tight", "-FullColor=1", f"{HOST_IP}::{port}"]
        viewer, check_viewer = endpoint(stack, user, home, auth, view_ns, view_display, view_cmd)
        checks = [check_host, check_viewer]
        wait_for(lambda: read_marker(screen) == 0, checks, f"{protocol} did not render the startup marker")

        def sample():
            return time.monotonic(), link_bytes(host_ns), cpu_seconds(host, host_x), cpu_seconds(viewer, view_x)

        return measure(workload, screen, checks, sample, seconds)


def percentile(values, fraction):
    return f"{values[math.ceil(len(values) * fraction) - 1]:.1f}" if values else "—"


def report(results):
    print("| Network | Viewer | p50 (ms) | p95 (ms) | Frames within 1 s | Wire (Mb/s) | Host CPU | Viewer CPU |")
    print("|---|---|---:|---:|---:|---:|---:|---:|")
    for (network, protocol), trials in results.items():
        delays, frames, wire, host, viewer = zip(*trials)
        delivered = sorted(delay for trial_delays in delays for delay in trial_delays)
        print(f"| {network} | {protocol} | {percentile(delivered, 0.50)} | {percentile(delivered, 0.95)} "
              f"| {len(delivered)}/{sum(frames)} | {statistics.mean(wire):.3f} "
              f"| {statistics.mean(host):.1f}% | {statistics.mean(viewer):.1f}% |")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--seconds", type=int, default=20, help="measured seconds per trial, 1–120 (default: 20)")
    parser.add_argument("--repeats", type=int, default=3, help="trials per protocol per network profile (default: 3)")
    parser.add_argument("--bin-dir", type=Path, default=Path(__file__).resolve().parents[1] / "target/release")
    args = parser.parse_args()
    if not 1 <= args.seconds <= 120 or args.repeats < 1:
        parser.error("use 1–120 seconds and at least one repeat")
    if os.geteuid() != 0 or not os.environ.get("SUDO_UID") or os.environ["SUDO_UID"] == "0":
        parser.error("run with sudo from a non-root account; only network setup and measurement run as root")
    user = pwd.getpwuid(int(os.environ["SUDO_UID"]))
    binaries = args.bin_dir.resolve()
    for name in ("ip", "tc", "ss", "setpriv", "sysctl", "ethtool", "xauth", "Xvfb",
                 "X0tigervnc", "xtigervncviewer", binaries / "moqdesk-host", binaries / "moqdesk-view"):
        if not shutil.which(name):
            parser.error(f"missing executable: {name}")
    results = defaultdict(list)
    with ExitStack() as stack:
        namespaces = setup_link(stack)
        port = 5900
        for network, netem in PROFILES:
            if netem:
                for ns in namespaces:
                    run("ip", "netns", "exec", ns, "tc", "qdisc", "add", "dev", LINK, "root", "netem", *netem)
            for repeat in range(args.repeats):
                protocols = ("MoQDesk", "TigerVNC")
                for protocol in protocols if repeat % 2 == 0 else reversed(protocols):
                    print(f"{network}: {protocol} (trial {repeat + 1}/{args.repeats})", file=sys.stderr)
                    results[network, protocol].append(trial(user, namespaces, binaries, protocol, port, args.seconds))
                    port = 5900 + (port - 5900 + 1) % 100
            if netem:
                host_drops, view_drops = map(dropped_packets, namespaces)
                print(f"netem drops (host/viewer egress): {host_drops}/{view_drops}", file=sys.stderr)
    report(results)


def interrupted(_signal, _frame):
    raise KeyboardInterrupt


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, interrupted)
    try:
        main()
    except KeyboardInterrupt:
        sys.exit("Benchmark interrupted")
    except (RuntimeError, OSError, subprocess.SubprocessError) as err:
        sys.exit(f"Benchmark failed: {err}")
