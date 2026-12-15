#!/usr/bin/env python3
"""Exercise the real player and its CLI in a private desktop session."""

import argparse
import math
import os
from pathlib import Path
import signal
import struct
import subprocess
import tempfile
import time
import wave


def assert_equal(actual, expected):
    if actual != expected:
        raise AssertionError(f"expected {expected!r}; got {actual!r}")


def make_audio(path):
    """Write slowly repeating 440 Hz stereo PCM with known frame counts."""
    rate = 44100
    second = bytearray()
    for frame in range(rate):
        sample = int(2000 * math.sin(math.tau * 440 * frame / rate))
        second.extend(struct.pack("<hh", sample, -sample))
    with wave.open(str(path), "wb") as wav:
        wav.setnchannels(2)
        wav.setsampwidth(2)
        wav.setframerate(rate)
        for _ in range(10):
            wav.writeframesraw(second)


class Session:
    def __init__(self, binary, root, headless):
        self.command = [str(binary)]
        self.headless = headless
        self.log = root / "player.log"
        self.environment = os.environ.copy()
        self.environment["LC_ALL"] = "C"
        for name in ("HOME", "XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME",
                     "XDG_DATA_HOME", "XDG_RUNTIME_DIR"):
            directory = root / name.lower()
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
            if self.socket.is_socket() and self.call("--status", check=False).returncode == 0:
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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=lambda path: Path(path).resolve(strict=True))
    parser.add_argument("--headless", action="store_true")
    args = parser.parse_args()
    if not args.headless and not os.environ.get("DISPLAY"):
        parser.error("run the graphical test under xvfb-run")
    run(args.binary, args.headless)
    print("playback, seek, SIGTERM, SIGINT, restart and --quit passed")


if __name__ == "__main__":
    main()
