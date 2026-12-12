"""Exercise OMX model setup with local fixtures and an actual terminal.

Build with cargo build -p omx. Set OMX_TEST_BIN to test a different binary.
"""

import fcntl
import os
from pathlib import Path
import pty
import select
import struct
import subprocess
import tempfile
import termios
import time
import tomllib
from contextlib import contextmanager

BINARY = Path(os.environ.get("OMX_TEST_BIN", "target/debug/omx")).resolve()

class Terminal:
    def __init__(self, master, child):
        self.master = master
        self.child = child
        self.output = bytearray()
        self.pos = 0

    def expect(self, text):
        target = text.encode()
        end = time.monotonic() + 8
        while time.monotonic() < end:
            index = self.output.find(target, self.pos)
            if index >= 0:
                self.pos = index + len(target)
                return
            if select.select([self.master], [], [], 0.05)[0]:
                try:
                    data = os.read(self.master, 32768)
                except OSError:
                    break
                if not data:
                    break
                self.output.extend(data)
        raise AssertionError((text, self.child.poll(), self.output[-2400:].decode(errors="replace")))

    def send(self, text):
        self.pos = len(self.output)
        for char in text:
            os.write(self.master, char.encode())
            time.sleep(0.02)
            self.drain()

    def drain(self):
        while select.select([self.master], [], [], 0)[0]:
            try:
                data = os.read(self.master, 32768)
            except OSError:
                break
            if not data:
                break
            self.output.extend(data)

    def wait_for_exit(self):
        end = time.monotonic() + 8
        while self.child.poll() is None and time.monotonic() < end:
            self.drain()
            time.sleep(0.02)
        assert self.child.poll() == 0, self.output[-2400:].decode(errors="replace")


@contextmanager
def terminal(root, columns, *args):
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 32, columns, 0, 0))
    env = {
        "OMX_HOME": str(root / "profile"),
        "OPTIMUX_HOME": str(root / "absent"),
        "OMX_NO_BROWSER": "1",
        "NO_COLOR": "1",
        "TERM": "xterm-256color",
        "ANTHROPIC_API_KEY": "fake-key-used-only-for-setup",
        "PATH": f"{root}:{os.environ['PATH']}",
    }
    child = subprocess.Popen([BINARY, *args], cwd=root, env=env, stdin=slave, stdout=slave, stderr=slave)
    os.close(slave)
    try:
        yield Terminal(master, child)
    finally:
        if child.poll() is None:
            child.kill()
        child.wait()
        os.close(master)


def configure(root, columns):
    with terminal(root, columns, "init") as term:
        term.expect("Conductor model")
        term.send("j\r")
        term.expect("Done with this role")
        term.send("\r")
        term.expect("Simple model")
        term.send("j\r")
        term.expect("Installed Ollama model")
        term.send("\r")
        term.expect("Done with this role")
        term.send("\r")
        term.expect("Complex model")
        term.send("j\r")
        term.expect("Installed Ollama model")
        term.send("j\r")
        term.expect("Add model")
        term.send("j\r")
        term.expect("Complex model")
        # A signed-in Anthropic preset is last among the API providers.
        term.send("\r")
        term.expect("How should these models run?")
        term.send("j\r")
        term.expect("Read-only reviewer")
        term.send("\r")
        term.expect("Save model setup")
        time.sleep(0.1)
        term.send("\r")
        term.expect("Your router")
        term.wait_for_exit()


def verify_saved(root, path, columns):
    config = tomllib.loads(path.read_text())
    assert config["routing"] == {
        "conductor": "off", "simple": "ollama/qwen", "complex": "ollama/writer"
    }, config["routing"]
    agents = config["groups"]["complex"]["agents"]
    assert [config["agents"][name]["model"] for name in agents] == [
        "ollama/writer", "anthropic/claude-opus-5-5",
    ]
    previous = path.read_bytes()
    with terminal(root, columns) as term:
        term.expect("Writer · ollama/writer")
        term.expect("Read-only reviewer · anthropic/claude-opus-5-5")
        term.expect("Each role supports multiple models")
        term.expect("\x1b[?2004h")
        term.send("/route complex\r")
        term.expect("Complex models")
        term.send("\x1b")
        term.expect("Nothing changed")
        term.expect("\x1b[?2004h")
        term.send("\x04")
        term.wait_for_exit()
    assert path.read_bytes() == previous


for columns in (40, 80, 120):
    with tempfile.TemporaryDirectory(prefix="omx-model-picker-") as directory:
        root = Path(directory)
        ollama = root / "ollama"
        ollama.write_text("#!/bin/sh\nprintf '%s\\n' 'NAME ID SIZE MODIFIED' 'qwen 123 4GB today' 'writer 456 4GB today'\n")
        ollama.chmod(0o700)
        path = root / "profile" / "config.toml"
        configure(root, columns)
        verify_saved(root, path, columns)
        print(f"Passed setup, persistence and cancel at {columns} columns.")
