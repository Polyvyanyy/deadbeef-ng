#!/usr/bin/env python3
"""Exercise the real player and its CLI in a private desktop session."""

import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import math
import os
from pathlib import Path
import shutil
import signal
import struct
import subprocess
import tempfile
import threading
import time
import wave
import zlib


def assert_equal(actual, expected):
    if actual != expected:
        raise AssertionError(f"expected {expected!r}; got {actual!r}")


def make_audio(path, amplitude=2000):
    """Write slowly repeating 440 Hz stereo PCM with known frame counts."""
    rate = 44100
    second = bytearray()
    for frame in range(rate):
        sample = int(amplitude * math.sin(math.tau * 440 * frame / rate))
        second.extend(struct.pack("<hh", sample, -sample))
    with wave.open(str(path), "wb") as wav:
        wav.setnchannels(2)
        wav.setsampwidth(2)
        wav.setframerate(rate)
        for _ in range(10):
            wav.writeframesraw(second)


class Session:
    def __init__(self, binary, root, headless, long_ipc=False):
        self.command = [str(binary)]
        self.headless = headless
        self.long_ipc = long_ipc
        self.log = root / "player.log"
        self.environment = os.environ.copy()
        self.environment["LC_ALL"] = "C"
        for name in ("HOME", "XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME",
                     "XDG_DATA_HOME", "XDG_RUNTIME_DIR"):
            suffix = "-long-" + "q" * 100 if long_ipc and name == "XDG_RUNTIME_DIR" else ""
            directory = root / (name.lower() + suffix)
            directory.mkdir(mode=0o700)
            self.environment[name] = str(directory)
        self.socket = Path(self.environment["XDG_RUNTIME_DIR"]) / "deadbeef-rs/control.sock"
        self.player = None

    def call(self, *arguments, check=True, environment=None):
        return subprocess.run(
            self.command + list(arguments),
            env=self.environment if environment is None else environment,
            cwd=self.log.parent,
            capture_output=True,
            text=True,
            timeout=3,
            check=check,
        )

    def start(self):
        self.socket_absent()
        args = ["--output", "null"]
        if self.headless:
            args.append("--headless")
        with self.log.open("ab") as log:
            self.player = subprocess.Popen(
                self.command + args,
                env=self.environment,
                stdin=subprocess.DEVNULL,
                stdout=log,
                stderr=log,
                cwd=self.log.parent,
            )
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            if self.player.poll() is not None:
                raise RuntimeError(f"player exited during startup: {self.player.returncode}")
            # Check the documented runtime path as well as a live response.
            if ((self.long_ipc or self.socket.is_socket())
                    and self.call("--status", check=False).returncode == 0):
                return
            time.sleep(0.05)
        raise TimeoutError("player did not accept control commands")

    def status(self):
        return self.call("--status").stdout.strip()

    def socket_absent(self):
        if self.socket.exists() or self.socket.is_symlink():
            raise AssertionError(f"control socket still exists: {self.socket}")

    def wait_clean(self):
        assert_equal(self.player.wait(timeout=8), 0)
        self.socket_absent()
        if self.long_ipc and self.call("--status", check=False).returncode == 0:
            raise AssertionError("long-runtime fallback still replied after exit")
        log = self.log.read_text(encoding="utf-8", errors="replace").lower()
        if "we had a crash" in log or "previous session crashed" in log:
            raise AssertionError("unexpected crash warning after clean shutdown")

    def cleanup(self):
        if self.player is not None and self.player.poll() is None:
            self.player.terminate()
            try:
                self.player.wait(timeout=3)
            except subprocess.TimeoutExpired:
                self.player.kill()
                self.player.wait()


def run(binary, headless):
    with tempfile.TemporaryDirectory(prefix="ddb-e2e-") as tempdir:
        root = Path(tempdir)
        audio = root / "Stereo Exercise.wav"
        make_audio(audio)
        session = Session(binary, root, headless)
        try:
            if not session.call("--help").stdout.strip():
                raise AssertionError("--help produced no output")
            if "deadbeef-rs" not in session.call("--version").stdout.lower():
                raise AssertionError("--version should identify the app")
            if session.call("--status", check=False).returncode == 0:
                raise AssertionError("--status succeeded without a running player")
            if not headless:
                no_display = session.environment.copy()
                for variable in ("DISPLAY", "WAYLAND_DISPLAY"):
                    no_display.pop(variable, None)
                result = session.call("--output", "null", check=False, environment=no_display)
                if result.returncode == 0:
                    raise AssertionError("graphical launch unexpectedly succeeded without a display")
                session.socket_absent()
            session.start()
            assert_equal(session.status(), "stopped")
            session.call("--queue", "--", str(audio))
            assert_equal(session.status(), "stopped")
            session.call("--play")
            deadline = time.monotonic() + 4
            while time.monotonic() < deadline:
                title = session.call("--nowplaying-tf", "%title%", check=False)
                seek = session.call("--seek", "0.25", check=False)
                if title.returncode == 0 and "Stereo Exercise" in title.stdout and seek.returncode == 0:
                    break
                time.sleep(0.05)
            else:
                raise AssertionError("queued audio never appeared as the current track")
            session.call("--pause")
            assert_equal(session.status(), "paused")
            if not headless:
                denied = session.call("--output", "null", "--device", "not-the-null-endpoint", check=False)
                if denied.returncode == 0 or "named output" not in denied.stderr:
                    raise AssertionError(f"running player did not safely reject the wrong endpoint: {denied!r}")
                switched = session.call("--device", "null")
                assert_equal(switched.stdout.strip(), "Applied output null")
                assert_equal(session.status(), "paused")
                title = session.call("--nowplaying-tf", "%title%").stdout
                if "Stereo Exercise" not in title:
                    raise AssertionError("active CLI output switch replaced the selected track")
            session.player.send_signal(signal.SIGTERM)
            session.wait_clean()
            session.start()
            session.player.send_signal(signal.SIGINT)
            session.wait_clean()
            session.start()
            session.call("--quit")
            session.wait_clean()
        except Exception:
            if session.log.exists():
                print(session.log.read_text(encoding="utf-8", errors="replace"))
            raise
        finally:
            session.cleanup()


def make_color_png(path, color):
    size = 192

    def chunk(kind, value):
        return (struct.pack(">I", len(value)) + kind + value
                + struct.pack(">I", zlib.crc32(kind + value)))

    row = b"\0" + bytes(color) * size
    path.write_bytes(
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", struct.pack(">IIBBBBB", size, size, 8, 2, 0, 0, 0))
        + chunk(b"IDAT", zlib.compress(row * size))
        + chunk(b"IEND", b"")
    )


def capture_pixels(ffmpeg):
    display = os.environ["DISPLAY"]
    # The private Xvfb display has only this one cover-pane window. No
    # accessibility or in-process renderer hook can substitute for pixels.
    result = subprocess.run(
        [ffmpeg, "-v", "error", "-f", "x11grab", "-draw_mouse", "0",
         "-video_size", "640x480", "-i", display, "-frames:v", "1",
         "-threads", "1", "-pix_fmt", "rgb24", "-f", "rawvideo", "-"],
        capture_output=True, timeout=5,
    )
    if result.returncode:
        raise RuntimeError(f"Could not capture the Xvfb screen: {result.stderr.decode(errors='replace')}")
    frame = result.stdout
    assert_equal(len(frame), 640 * 480 * 3)
    return frame


def capture_swatches(ffmpeg, colors):
    frame = capture_pixels(ffmpeg)
    histogram = dict.fromkeys(colors, 0)
    for index in range(0, len(frame), 3):
        red, green, blue = frame[index:index + 3]
        # Allow for a compositor's tiny rounding, not GTK theme lookalikes.
        for name, (r, g, b) in colors.items():
            if abs(red - r) < 4 and abs(green - g) < 4 and abs(blue - b) < 4:
                histogram[name] += 1
    return histogram


def wait_for_cover(ffmpeg, colors, wanted, previous=None):
    deadline = time.monotonic() + 8
    swatches = {}
    while time.monotonic() < deadline:
        swatches = capture_swatches(ffmpeg, colors)
        if wanted is not None:
            matching = swatches[wanted] >= 4000
            not_stale = all(n < 80 for k, n in swatches.items() if k != wanted)
        else:
            matching = not_stale = all(n < 80 for n in swatches.values())
        if matching and not_stale:
            return
    raise AssertionError(
        f"inline Cover pane failed {previous or 'initial'} → {wanted or 'empty'}: "
        f"screen swatches {swatches}"
    )


def run_album_artwork(binary):
    ffmpeg = shutil.which("ffmpeg")
    if not ffmpeg:
        raise RuntimeError("the graphical album-art smoke needs FFmpeg with x11grab")
    colors = {
        "embedded": (244, 21, 43),
        "directory": (23, 244, 91),
        "parent": (38, 63, 246),
    }
    with tempfile.TemporaryDirectory(prefix="ddb-cover-e2e-") as tempdir:
        root = Path(tempdir)
        audio = root / "isolated" / "No artwork.wav"
        audio.parent.mkdir()
        make_audio(audio)
        album = root / "Album"
        disc = album / "Disc 1"
        disc.mkdir(parents=True)
        embedded = root / "embedded.png"
        make_color_png(embedded, colors["embedded"])
        make_color_png(disc / "cover.png", colors["directory"])
        make_color_png(album / "cover.png", colors["parent"])
        track = disc / "Red Green Blue.flac"
        subprocess.run(
            [ffmpeg, "-v", "error", "-i", str(audio), "-i", str(embedded),
             "-map", "0:a", "-map", "1:v", "-c:a", "flac", "-c:v", "copy",
             "-disposition:v:0", "attached_pic", "-metadata:s:v:0", "title=Front",
             "-metadata:s:v:0", "comment=Cover (front)", str(track)],
            check=True, timeout=8,
        )
        for preferred in colors:
            instance = root / f"test-{preferred}"
            instance.mkdir()
            session = Session(binary, instance, False)
            config = Path(session.environment["XDG_CONFIG_HOME"]) / "deadbeef-rs"
            config.mkdir()
            (config / "active-layout.json").write_text(
                json.dumps({"version": 1, "root": {"id": 1, "kind": {"type": "cover"}}}),
                encoding="utf-8",
            )
            order = [preferred] + [name for name in colors if name != preferred]
            (config / "preferences.json").write_text(
                json.dumps({"version": 1, "components": {"desktop": {"cover_priority": order}}}),
                encoding="utf-8",
            )
            try:
                session.start()
                assert_equal(session.status(), "stopped")
                session.call("--queue", "--", str(track), str(audio))
                session.call("--play")
                wait_for_cover(ffmpeg, colors, preferred)
                session.call("--next")
                deadline = time.monotonic() + 4
                while time.monotonic() < deadline:
                    title = session.call("--nowplaying-tf", "%title%", check=False)
                    if title.returncode == 0 and "No artwork" in title.stdout:
                        break
                    time.sleep(0.05)
                else:
                    raise AssertionError("the player did not advance to the coverless track")
                wait_for_cover(ffmpeg, colors, None, previous=preferred)
                session.call("--quit")
                session.wait_clean()
                print(f"inline Cover: {preferred} priority painted, then cleared on next track")
            except Exception:
                if session.log.exists():
                    print(session.log.read_text(encoding="utf-8", errors="replace"))
                raise
            finally:
                session.cleanup()


def waveform_changes(first, second):
    """Count richly differing pixels in the canvas, not text or chrome."""
    count = 0
    for y in range(135, 370):
        for x in range(48, 590):
            pos = (y * 640 + x) * 3
            if sum(abs(first[pos + i] - second[pos + i]) for i in range(3)) > 65:
                count += 1
    return count


def run_waveform(binary):
    ffmpeg = shutil.which("ffmpeg")
    if not ffmpeg:
        raise RuntimeError("the waveform smoke requires FFmpeg with x11grab")
    with tempfile.TemporaryDirectory(prefix="ddb-waveform-e2e-") as tempdir:
        root = Path(tempdir)
        audio = root / "Wide waveform.wav"
        make_audio(audio, amplitude=26000)
        session = Session(binary, root, False)
        config = Path(session.environment["XDG_CONFIG_HOME"]) / "deadbeef-rs"
        config.mkdir()
        (config / "active-layout.json").write_text(
            json.dumps({"version": 1, "root": {"id": 1, "kind": {"type": "waveform_seekbar"}}}),
            encoding="utf-8",
        )
        cache = Path(session.environment["XDG_CACHE_HOME"]) / "deadbeef-rs" / "waveform-peaks"
        try:
            session.start()
            assert_equal(session.status(), "stopped")
            # Wait for the actual window and initial empty drawing.
            time.sleep(0.5)
            empty = capture_pixels(ffmpeg)
            session.call("--queue", "--", str(audio))
            session.call("--play")
            deadline = time.monotonic() + 7
            observed = 0
            while time.monotonic() < deadline:
                observed = waveform_changes(empty, capture_pixels(ffmpeg))
                if observed > 4000 and any(p.stat().st_size > 1000 for p in cache.glob("*.peaks")):
                    break
            else:
                raise AssertionError(f"no rendered cached waveform overview: {observed} changed pixels")
            session.call("--stop")
            deadline = time.monotonic() + 4
            while time.monotonic() < deadline:
                if waveform_changes(empty, capture_pixels(ffmpeg)) < 1200:
                    break
            else:
                raise AssertionError("old waveform was still visible after stopping")
            session.call("--quit")
            session.wait_clean()
            print(f"Waveform Seekbar: painted {observed} changed pixels, cached peaks, then cleared")
        except Exception:
            if session.log.exists():
                print(session.log.read_text(encoding="utf-8", errors="replace"))
            raise
        finally:
            session.cleanup()


def run_long_ipc(binary):
    with tempfile.TemporaryDirectory(prefix="ddb-long-ipc-") as tempdir:
        root = Path(tempdir)
        audio = root / "Local URI Exercise.wav"
        make_audio(audio)
        playlist = root / "Linked Music - café.m3u8"
        playlist.write_text(f"#EXTM3U\n{audio}\n", encoding="utf-8")
        session = Session(binary, root, True, long_ipc=True)
        if len(os.fsencode(session.socket)) <= 108:
            raise AssertionError("fixture does not exceed the Linux Unix socket path limit")
        try:
            session.start()
            assert_equal(session.status(), "stopped")
            # This must route to the existing instance, then decode the escaped
            # file URI without mistaking it for a literal filesystem path.
            session.call(playlist.as_uri())
            title = session.call("--active-playlist").stdout
            if "Linked Music" not in title:
                raise AssertionError(f"file URI playlist was not selected: {title!r}")
            session.call("--play")
            deadline = time.monotonic() + 4
            while time.monotonic() < deadline:
                value = session.call("--nowplaying-tf", "%title%", check=False)
                if value.returncode == 0 and "Local URI Exercise" in value.stdout:
                    break
                time.sleep(0.05)
            else:
                raise AssertionError("opened file URI playlist did not play its track")
            session.call("--quit")
            session.wait_clean()
            print("long XDG runtime IPC and escaped file URI playlist passed")
        except Exception:
            if session.log.exists():
                print(session.log.read_text(encoding="utf-8", errors="replace"))
            raise
        finally:
            session.cleanup()


def run_network_import(binary):
    with tempfile.TemporaryDirectory(prefix="ddb-network-import-") as tempdir:
        root = Path(tempdir)
        audio = root / "Remote exercise.wav"
        make_audio(audio)
        payload = audio.read_bytes()
        waiting = threading.Event()
        unblock = threading.Event()
        requested_audio = threading.Event()

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def send_body(self, status, mime, body, headers=()):
                self.send_response(status)
                self.send_header("Content-Type", mime)
                self.send_header("Content-Length", str(len(body)))
                for key, value in headers:
                    self.send_header(key, value)
                self.end_headers()
                try:
                    self.wfile.write(body)
                except (BrokenPipeError, ConnectionResetError):
                    pass

            def do_GET(self):
                if self.path == "/playlist.m3u":
                    self.send_body(302, "text/plain", b"", (("Location", "/nested/actual.m3u"),))
                elif self.path == "/nested/actual.m3u":
                    waiting.set()
                    if unblock.wait(timeout=8):
                        self.send_body(200, "audio/x-mpegurl",
                                       b"#EXTM3U\n#EXTINF:10,Network IPC exercise\ntone.wav\n")
                    else:
                        self.send_error(504)
                elif self.path == "/nested/tone.wav":
                    requested_audio.set()
                    limits = self.headers.get("Range", "").removeprefix("bytes=")
                    if limits.endswith("-") and limits[:-1].isdigit():
                        offset = int(limits[:-1])
                        if offset >= len(payload):
                            self.send_error(416)
                            return
                        self.send_body(206, "audio/wav", payload[offset:], (
                            ("Accept-Ranges", "bytes"),
                            ("Content-Range", f"bytes {offset}-{len(payload)-1}/{len(payload)}"),
                        ))
                    else:
                        self.send_body(200, "audio/wav", payload, (("Accept-Ranges", "bytes"),))
                elif self.path == "/unsafe.m3u":
                    self.send_body(200, "audio/x-mpegurl", f"#EXTM3U\n{audio.as_uri()}\n".encode())
                else:
                    self.send_error(404)

        session = Session(binary, root, True)
        with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
            http = threading.Thread(target=server.serve_forever, daemon=True)
            http.start()
            origin = f"http://127.0.0.1:{server.server_port}"
            pending = None
            try:
                session.start()
                active = session.call("--active-playlist").stdout
                pending = subprocess.Popen(session.command + [f"{origin}/playlist.m3u"],
                                           env=session.environment, cwd=root,
                                           stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                if not waiting.wait(timeout=5):
                    raise AssertionError("HTTP playlist did not reach its redirected target")
                # The import remains pending longer than the previous 600 ms
                # reply budget. Other CLI commands must still be served.
                time.sleep(0.8)
                assert_equal(session.status(), "stopped")
                assert_equal(session.call("--active-playlist").stdout, active)
                if pending.poll() is not None:
                    raise AssertionError(f"import returned before its commit: {pending.communicate()!r}")
                unblock.set()
                out, err = pending.communicate(timeout=8)
                if pending.returncode:
                    raise AssertionError(f"HTTP playlist import failed: {(out, err)!r}")
                session.call("--play")
                if not requested_audio.wait(timeout=5):
                    raise AssertionError("relative item did not resolve against effective redirect URL")
                deadline = time.monotonic() + 4
                while time.monotonic() < deadline:
                    if session.status() == "playing":
                        break
                    time.sleep(0.05)
                else:
                    raise AssertionError("network playlist track did not start playing")
                before = session.call("--active-playlist").stdout
                denied = session.call(f"{origin}/unsafe.m3u", check=False)
                if denied.returncode == 0 or "HTTP(S) media" not in denied.stderr:
                    raise AssertionError(f"network playlist accepted a local file: {denied!r}")
                assert_equal(session.call("--active-playlist").stdout, before)
                session.call("--quit")
                session.wait_clean()
                print("HTTP import: slow redirect kept IPC responsive, relative audio played, local item rejected")
            except Exception:
                if session.log.exists():
                    print(session.log.read_text(encoding="utf-8", errors="replace"))
                raise
            finally:
                unblock.set()
                if pending is not None and pending.poll() is None:
                    pending.kill()
                    pending.communicate()
                session.cleanup()
                server.shutdown()
                http.join()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=lambda path: Path(path).resolve(strict=True))
    parser.add_argument("--headless", action="store_true")
    parser.add_argument("--album-artwork", action="store_true",
                        help="also test the actual inline Cover pane using private Xvfb")
    parser.add_argument("--waveform", action="store_true",
                        help="also verify painted and disk-cached waveform overview")
    parser.add_argument("--long-ipc", action="store_true",
                        help="also verify a long Unix runtime path and escaped file URI playlist")
    parser.add_argument("--network-import", action="store_true",
                        help="also verify a slow HTTP playlist, redirect and concurrent IPC")
    args = parser.parse_args()
    if args.headless and (args.album_artwork or args.waveform):
        parser.error("artwork and waveform tests require the graphical player")
    if not args.headless and not os.environ.get("DISPLAY"):
        parser.error("run the graphical test under xvfb-run")
    run(args.binary, args.headless)
    print("playback, seek, SIGTERM, SIGINT, restart and --quit passed")
    if args.album_artwork:
        run_album_artwork(args.binary)
    if args.waveform:
        run_waveform(args.binary)
    if args.long_ipc:
        run_long_ipc(args.binary)
    if args.network_import:
        run_network_import(args.binary)


if __name__ == "__main__":
    main()
