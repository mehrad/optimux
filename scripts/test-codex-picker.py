"""Run after cargo build -p omx with OMX_TEST_BIN pointing at the debug binary."""

import fcntl
import os
from pathlib import Path
import pty
import select
import struct
import subprocess
import tempfile
import termios
import threading
import time
import tomllib

binary = Path(os.environ.get('OMX_TEST_BIN', 'target/debug/omx')).resolve()
with tempfile.TemporaryDirectory(prefix='omx-codex-menu-') as directory:
    root = Path(directory).resolve()
    profile = root / 'profile'
    profile.mkdir()
    executable = root / 'codex'
    executable.write_text("""#!/bin/sh
while IFS= read -r line; do
    case "$line" in
        *'"method":"initialize"'*) printf '%s\\n' '{"id":1,"result":{}}' ;;
        *'"method":"account/read"'*) printf '%s\\n' '{"id":2,"result":{"account":{"type":"chatgpt","planType":"plus"}}}' ;;
        *'"method":"model/list"'*) printf '%s\\n' '{"id":3,"result":{"data":[{"model":"gpt-6.3-astra"},{"model":"gpt-6.2-sol"}],"nextCursor":null}}' ;;
    esac
done
""")
    executable.chmod(0o700)
    env = {'OMX_HOME': str(profile), 'OPTIMUX_HOME': str(root/'absent'), 'OMX_NO_BROWSER':'1', 'NO_COLOR':'1', 'PATH':f'{root}:/usr/bin:/bin','TERM':'xterm-256color'}
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 34, 100, 0, 0))
    proc = subprocess.Popen([binary, 'init'], cwd=root, env=env, stdin=slave, stdout=slave, stderr=slave)
    output = bytearray()
    def read():
        while proc.poll() is None:
            if select.select([master], [], [], 0.1)[0]:
                try: output.extend(os.read(master, 32768))
                except OSError: return
    thread = threading.Thread(target=read, daemon=True)
    thread.start()
    def wait_for(fragment, start=0):
        end = time.monotonic()+5
        while fragment not in output[start:] and time.monotonic()<end:
            time.sleep(.03)
        if fragment not in output[start:]:
            raise AssertionError((fragment, proc.poll(), bytes(output[-1300:]).decode(errors='replace')))
    def send(data):
        for ch in data:
            os.write(master,bytes([ch]))
            time.sleep(.015)
    try:
        wait_for(b'Conductor model')
        send(b'jjjj\r')
        wait_for(b'2/3 Simple')
        send(b'jjjj\r')
        wait_for(b'Installed Ollama model')
        send(b'qwen3:4b-instruct\r')
        wait_for(b'3/3 Complex')
        send(b'jjjj\r')
        wait_for(b'ChatGPT model')
        time.sleep(0.2)
        send(b'j\r')
        wait_for(b'Save model setup')
        send(b'\r')
        assert proc.wait(timeout=5) == 0
        routing = tomllib.loads((profile/'config.toml').read_text())['routing']
        assert routing == {'conductor':'off','simple':'ollama/qwen3:4b-instruct','complex':'codex/gpt-6.2-sol'}, routing
        print('Installed-model setup saved all roles.')
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        thread.join()
        os.close(master)
        os.close(slave)
