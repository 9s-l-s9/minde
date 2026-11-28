#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise browser discovery and both wire protocols using local peers only."""
import base64
from contextlib import ExitStack
import hashlib
import io
import json
import os
import runpy
import signal
import socket
import socketserver
import stat
import struct
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

HELPER = Path(__file__).resolve().parents[1] / "scripts" / "minde-browser"
engine = runpy.run_path(str(HELPER))
TITLE = "Résumé ☕"
PAGE = {"targetId": "page-1", "type": "page", "title": TITLE, "url": "about:blank"}
TEXT = "ß" * 380


def json_bytes(value):
    return json.dumps(value, ensure_ascii=False).encode("utf-8")


def codepoints(string):
    return "(" + " ".join(str(ord(c)) for c in string) + ")"


class IdentityPeer(socketserver.StreamRequestHandler):
    def handle(self):
        fixture = self.server.fixture
        request = self.rfile.read().decode()
        fixture.ipc_calls.append(request)
        if request.strip() == "(wm-session-locked?)":
            reply = "#t" if fixture.locked else "#f"
        elif fixture.locked:
            reply = "locked"
        elif "(desktop-snapshot)" in request:
            reply = "(" + " ".join(map(str, fixture.windows)) + ")"
        elif not fixture.pid:
            reply = "#f"
        elif "(focused-window-id)" in request and f"(eqv? (focused-window-id) {fixture.focused_window})" not in request:
            reply = "unfocused"
        else:
            reply = f"({fixture.pid} {codepoints(fixture.title)} {codepoints(fixture.app_id)})"
        self.wfile.write(f"(ok {reply})\n".encode())


def marionette_reply(writer, obj):
    data = json_bytes(obj)
    writer.write(str(len(data)).encode() + b":")
    writer.write(data)


class MarionettePeer(socketserver.StreamRequestHandler):
    def handle(self):
        fixture = self.server.fixture
        marionette_reply(self.wfile, {"applicationType": "gecko", "marionetteProtocol": 3})
        while True:
            length = b""
            while True:
                byte = self.rfile.read(1)
                if not byte:
                    fixture.disconnected.set()
                    return
                if byte == b":":
                    break
                length += byte
            kind, number, method, params = json.loads(self.rfile.read(int(length)))
            assert kind == 0
            fixture.commands.append((method, params))
            if method == "WebDriver:ExecuteScript" and params.get("sandbox") == "minde-target":
                assert "document.hasFocus()" in params["script"] and params["newSandbox"]
                marionette_reply(self.wfile, [1, number, None, {"value": fixture.active_target == "tab"}])
                continue
            result = {
                "WebDriver:NewSession": {"sessionId": "test", "capabilities": {}},
                "WebDriver:GetWindowRect": fixture.window_rect,
                "WebDriver:GetWindowHandle": {"value": "tab"},
                "WebDriver:GetWindowHandles": ["tab"],
                "WebDriver:SwitchToWindow": {},
                "WebDriver:GetTitle": {"value": TITLE},
                "WebDriver:GetCurrentURL": {"value": PAGE["url"]},
                "WebDriver:DeleteSession": {},
                "WebDriver:ExecuteScript": {"value": fixture.page_reply},
            }[method]
            marionette_reply(self.wfile, [1, number, None, result])


def read_client_frame(reader):
    header = reader.read(2)
    if not header:
        return 8, b""
    first, second = header
    assert second & 128, "client frames must be masked"
    size = second & 127
    if size == 126:
        size = struct.unpack("!H", reader.read(2))[0]
    elif size == 127:
        size = struct.unpack("!Q", reader.read(8))[0]
    mask = reader.read(4)
    data = bytes(val ^ mask[i % 4] for i, val in enumerate(reader.read(size)))
    return first & 15, data


def server_frame(opcode, data, final=True):
    first = opcode | (128 if final else 0)
    if len(data) < 126:
        return bytes([first, len(data)]) + data
    return bytes([first, 126]) + struct.pack("!H", len(data)) + data


class CDPPeer(socketserver.StreamRequestHandler):
    def handle(self):
        fixture = self.server.fixture
        request_line = self.rfile.readline()
        if not request_line:
            return
        _, path, _ = request_line.split()
        headers = {}
        while (line := self.rfile.readline().strip()):
            key, value = line.decode().split(":", 1)
            headers[key.lower()] = value.strip()
        if path == b"/json/version":
            port = fixture.advertised_port or self.server.server_address[1]
            data = json_bytes({"webSocketDebuggerUrl":
                               f"ws://127.0.0.1:{port}/devtools/browser/test"})
            self.wfile.write(f"HTTP/1.1 200 OK\r\nContent-Length: {len(data)}\r\n\r\n".encode() + data)
            return
        assert path == b"/devtools/browser/test"
        guid = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
        digest = hashlib.sha1((headers["sec-websocket-key"] + guid).encode()).digest()
        accept = base64.b64encode(digest)
        self.wfile.write(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n"
                         b"Connection: Upgrade\r\nSec-WebSocket-Accept: " + accept + b"\r\n\r\n")
        while True:
            opcode, body = read_client_frame(self.rfile)
            if opcode == 8:
                return
            if opcode == 10:
                fixture.pongs.append(body)
                continue
            assert opcode == 1
            req = json.loads(body)
            method = req["method"]
            params = req.get("params", {})
            fixture.commands.append((method, params))
            if method == "Target.getTargets":
                result = {"targetInfos": fixture.targets}
            elif method == "Target.attachToTarget":
                assert params == {"targetId": PAGE["targetId"], "flatten": True}
                result = {"sessionId": "session"}
            elif method == "Page.getFrameTree":
                assert req["sessionId"] == "session"
                result = {"frameTree": {"frame": {"id": "main"}}}
            elif method == "Page.createIsolatedWorld":
                assert req["sessionId"] == "session"
                assert params == {"frameId": "main", "worldName": "minde-target"}
                result = {"executionContextId": 73}
            elif method == "Page.getLayoutMetrics":
                assert req["sessionId"] == "session"
                result = {"cssVisualViewport": {"zoom": 1.25}}
            elif method == "Runtime.evaluate":
                assert req["sessionId"] == "session"
                if "contextId" in params:
                    assert params["contextId"] == 73 and "document.hasFocus()" in params["expression"]
                    fixture.on_verify()
                    value = fixture.active_target == PAGE["targetId"]
                else:
                    fixture.on_page_command()
                    value = fixture.page_reply
                result = {"result": {"value": value}}
            elif method == "Target.detachFromTarget":
                result = {}
            else:
                raise AssertionError(f"Unexpected CDP command {method}")
            reply = {"id": req["id"], "result": result}
            if "sessionId" in req:
                reply["sessionId"] = req["sessionId"]
            data = json_bytes(reply)
            # Interleaved ping while a fragmented text frame is in progress.
            self.wfile.write(server_frame(1, data[:7], final=False) +
                             server_frame(9, b"ping") + server_frame(0, data[7:]))


class BrowserTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.ipc = self.root / "control.sock"
        self.pid = 0
        self.windows = [7, 12]
        self.focused_window = 7
        self.title = TITLE
        self.app_id = "chromium"
        self.locked = False
        self.commands, self.pongs, self.ipc_calls = [], [], []
        self.targets = [dict(PAGE)]
        self.active_target = PAGE["targetId"]
        self.on_verify = self.on_page_command = lambda: None
        self.advertised_port = None
        self.page_reply = TEXT
        self.window_rect = {"x": -1, "y": -1, "width": 1162, "height": 730}
        self.disconnected = threading.Event()
        self.server(socketserver.UnixStreamServer, str(self.ipc), IdentityPeer)

    def server(self, cls, address, handler):
        server = cls(address, handler)
        server.fixture = self
        # Preserve errors in worker threads so an assertion surfaces in this test.
        errors = []
        server.handle_error = lambda *args: errors.append(sys.exc_info()[1])
        thread = threading.Thread(target=server.serve_forever, args=(0.01,), daemon=True)
        thread.start()

        def clean():
            server.shutdown()
            server.server_close()
            thread.join(2)
            if errors:
                raise errors[0]

        self.addCleanup(clean)
        return server

    def browser(self, protocol="cdp", inherit=True, opted_in=True, explicit_port=False):
        """Give a real child PID the announced listener's inode via pass_fds."""
        is_cdp = protocol == "cdp"
        server = self.server(socketserver.TCPServer, ("127.0.0.1", 0), CDPPeer if is_cdp else MarionettePeer)
        port = server.server_address[1]
        profile = self.root / "profile"
        profile.mkdir()
        if is_cdp:
            (profile / "DevToolsActivePort").write_text(f"{port}\n/devtools/browser/test\n")
            flags = [f"--remote-debugging-port={port if explicit_port else 0}", f"--user-data-dir={profile}"]
        else:
            self.app_id = "firefox"
            self.active_target = "tab"
            (profile / "MarionetteActivePort").write_text(str(port))
            flags = ["-marionette", "-profile", str(profile)]
        child = subprocess.Popen([self.app_id, "-c", "import sys; sys.stdin.buffer.read()",
                                  *(flags if opted_in else flags[1:])],
                                 executable=sys.executable, stdin=subprocess.PIPE,
                                 pass_fds=(server.fileno(),) if inherit else ())
        self.addCleanup(child.wait, 4)
        self.addCleanup(child.stdin.close)
        self.pid = child.pid

    def invoke_raw(self, command, *args, batch=None, target=True):
        env = dict(os.environ, XDG_RUNTIME_DIR=str(self.root), PYTHONDONTWRITEBYTECODE="1",
                   MINDE_A11Y_DAEMON="0", AT_SPI_BUS_ADDRESS="unix:path=" + str(self.root / "unused"))
        return subprocess.run([sys.executable, str(HELPER), command, "--ipc-socket", str(self.ipc),
                               *(["--window", "7"] if target else []), *args], env=env,
                              input=json_bytes(batch) if batch is not None else b"", timeout=8, capture_output=True)

    def invoke(self, command, *args, batch=None, success=True, target=True):
        process = self.invoke_raw(command, *args, batch=batch, target=target)
        self.assertEqual(process.returncode == 0, success, (process.stdout, process.stderr))
        reply = json.loads(process.stdout)
        self.assertIs(reply["ok"], success, reply)
        return reply

    def page_calls(self, method="Runtime.evaluate"):
        return [params for name, params in self.commands if name == method
                and "contextId" not in params and "sandbox" not in params]

    def test_cdp_batch_masking_fragmentation_and_byte_lengths(self):
        self.browser()
        expression = repr("ü" * 180)
        ops = [{"op": "text"}, {"op": "eval", "expression": expression}]
        result = self.invoke("batch", batch=ops)
        self.assertEqual(result["results"], [TEXT, TEXT])
        methods = [m for m, _ in self.commands]
        self.assertEqual(methods.count("Target.attachToTarget"), 1)
        self.assertEqual(methods.count("Page.createIsolatedWorld"), 2)
        self.assertEqual(len(self.page_calls()), 2)
        self.assertIn(b"ping", self.pongs)
        self.assertTrue(all("wm-session-locked?" in call for call in self.ipc_calls))

    def test_cdp_tabs(self):
        self.browser()
        result = self.invoke("tabs")["result"]
        self.assertEqual(result, [{"id": "page-1", "title": TITLE, "url": "about:blank"}])

    def test_lock_between_batch_operations(self):
        self.browser()
        self.on_page_command = lambda: setattr(self, "locked", True)
        ops = [{"op": "text"}, {"op": "eval", "expression": "1"}]
        result = self.invoke("batch", batch=ops, success=False)
        self.assertEqual(result["failed_index"], 1)
        self.assertEqual(result["completed"], [TEXT])
        self.assertEqual(result["error"], "locked")
        self.assertEqual(len(self.page_calls()), 1)

    def test_reject_cross_port_websocket_url(self):
        self.browser(explicit_port=True)
        foreign = self.server(socketserver.TCPServer, ("127.0.0.1", 0), CDPPeer)
        self.advertised_port = foreign.server_address[1]
        self.assertEqual(self.invoke("tabs", success=False)["error"], "unsafe-endpoint")
        self.assertEqual(self.commands, [])

    def test_invalid_batch_operation_stops_before_next_command(self):
        self.browser()
        ops = [{"op": "text"}, {"op": "fill", "value": "missing selector"}, {"op": "text"}]
        result = self.invoke("batch", batch=ops, success=False)
        self.assertEqual(result["failed_index"], 1)
        self.assertEqual(result["completed"], [TEXT])
        self.assertEqual(result["error"], "invalid-arguments")
        self.assertEqual(len(self.page_calls()), 1)

    def test_ambiguous_tab_title(self):
        self.browser()
        self.targets.append(dict(PAGE, targetId="page-2"))
        reply = self.invoke("eval", "--expression", "1", success=False)
        self.assertEqual(reply["error"], "ambiguous")
        self.assertNotIn("Runtime.evaluate", [m for m, _ in self.commands])

    def test_unique_title_cannot_select_a_background_page(self):
        self.browser()
        self.active_target = "page-2"
        self.targets.append(dict(PAGE, targetId="page-2", title="Other window"))
        reply = self.invoke("click", "--selector", "button", success=False)
        self.assertEqual(reply["error"], "unverified-target")
        self.assertEqual(self.page_calls(), [])

    def test_page_from_another_compositor_window_is_refused(self):
        self.browser()
        self.focused_window = 12
        reply = self.invoke("eval", "--expression", "1", success=False)
        self.assertEqual(reply["error"], "unverified-target")
        self.assertEqual(self.commands, [])

    def test_batch_refuses_same_title_tab_switch(self):
        self.browser()

        def switch():
            self.targets.append(dict(PAGE, targetId="page-2"))
            self.active_target = "page-2"

        self.on_page_command = switch
        reply = self.invoke("batch", batch=[{"op": "text"}, {"op": "click", "selector": "button"}], success=False)
        self.assertEqual((reply["error"], reply["failed_index"], reply["completed"]), ("ambiguous", 1, [TEXT]))
        self.assertEqual(len(self.page_calls()), 1)

    def test_batch_does_not_retarget_if_original_tab_disappears(self):
        self.browser()

        def replace():
            self.targets[:] = [dict(PAGE, targetId="page-2")]
            self.active_target = "page-2"

        self.on_page_command = replace
        reply = self.invoke("batch", batch=[{"op": "text"}, {"op": "tabs"}], success=False)
        self.assertEqual((reply["error"], reply["failed_index"], reply["completed"]), ("target-changed", 1, [TEXT]))

    def test_lock_during_target_verification_refuses_mutation(self):
        self.browser()
        self.on_verify = lambda: setattr(self, "locked", True)
        reply = self.invoke("batch", batch=[{"op": "eval", "expression": "1"}], success=False)
        self.assertEqual((reply["error"], reply["completed"], self.page_calls()), ("locked", [], []))

    def test_marionette_unicode_and_session_cleanup(self):
        self.browser("marionette")
        for _ in range(2):
            self.disconnected.clear()
            result = self.invoke("eval", "--expression", "'☕'")["result"]
            self.assertEqual(result, TEXT)
            self.assertTrue(self.disconnected.wait(1), "client left the TCP session open")
        methods = [m for m, _ in self.commands]
        self.assertEqual(methods.count("WebDriver:NewSession"), 2)
        self.assertEqual(len(self.page_calls("WebDriver:ExecuteScript")), 2)

    def test_cdp_find_requests_page_zoom_before_bounds(self):
        self.browser()
        bounds = {"x": 143.75, "y": 233.75, "width": 75, "height": 43.75, "space": "window"}
        self.page_reply = {"value": {"bounds": bounds}}
        self.assertEqual(self.invoke("find", "--selector", "#hit")["result"]["bounds"], bounds)
        methods = [m for m, _ in self.commands]
        self.assertLess(methods.index("Page.getLayoutMetrics"), methods.index("Runtime.evaluate", methods.index("Page.getLayoutMetrics")))
        expressions = [params["expression"] for params in self.page_calls()]
        self.assertIn("1.25", expressions[0])

    def test_marionette_find_refuses_uncalibrated_viewport(self):
        self.browser("marionette")
        self.page_reply = {"error": "viewport-unavailable"}
        result = self.invoke("find", "--selector", "#hit", success=False)
        self.assertEqual(result["error"], "viewport-unavailable")
        self.assertNotIn("result", result)
        methods = [m for m, _ in self.commands]
        self.assertLess(methods.index("WebDriver:GetWindowRect"), methods.index("WebDriver:ExecuteScript", methods.index("WebDriver:GetWindowRect")))
        scripts = [p["script"] for p in self.page_calls("WebDriver:ExecuteScript")]
        self.assertIn(str(self.window_rect["width"]), scripts[0])
        self.assertIn(str(self.window_rect["height"]), scripts[0])

    def test_foreign_listener_rejected(self):
        self.browser(inherit=False)
        self.assertEqual(self.invoke("text", success=False)["error"], "unowned-endpoint")
        self.assertEqual(self.commands, [])

    def test_profile_file_without_opt_in(self):
        self.browser(opted_in=False)
        self.assertEqual(self.invoke("text", success=False)["error"], "debug-unavailable")
        self.assertEqual(self.commands, [])

    def test_password_manager_denied_before_attach(self):
        self.browser()
        for app_id in ("com.bitwarden.desktop", "org.keepassxc.KeePassXC"):
            with self.subTest(app_id=app_id):
                self.app_id = app_id
                self.assertEqual(self.invoke("text", success=False)["error"], "denied-app")
        self.assertEqual(self.commands, [])

    def test_lock_and_unknown_window(self):
        self.browser()
        self.locked = True
        self.assertEqual(self.invoke("tabs", success=False)["error"], "locked")
        self.locked = False
        self.pid = 0
        self.assertEqual(self.invoke("tabs", success=False)["error"], "unknown-window")
        self.assertEqual(self.commands, [])

    def test_pipe_broker(self):
        # The fake chromium executable implements the two inherited pipe FDs
        # and shares neither an HTTP endpoint nor the compositor's IPC socket.
        executable = self.root / "chromium"
        executable.write_text(f"#!{sys.executable}\n" + r"""
import json
import os
import sys

if "--remote-debugging-pipe" not in sys.argv:
    raise SystemExit(1)
while True:
    payload = bytearray()
    while True:
        byte = os.read(3, 1)
        if not byte:
            raise SystemExit(0)
        if byte == b"\0":
            break
        payload.extend(byte)
    req = json.loads(payload)
    if req["method"] == "Target.getTargets":
        result = {"targetInfos": [{"targetId": "probe", "type": "page",
                                   "url": "about:blank", "title": "Pipe"}]}
    else:
        raise SystemExit("unexpected command: " + req["method"])
    os.write(4, json.dumps({"id": req["id"], "result": result}).encode() + b"\0")
""")
        executable.chmod(0o700)
        env = dict(os.environ, PATH=str(self.root) + os.pathsep + os.environ["PATH"],
                   XDG_RUNTIME_DIR=str(self.root), PYTHONDONTWRITEBYTECODE="1",
                   MINDE_A11Y_DAEMON="0", AT_SPI_BUS_ADDRESS="unix:path=" + str(self.root / "unused"))
        proc = subprocess.Popen([str(HELPER.with_name("mindectl")), "browser", "broker", "--chromium",
                                 "--user-data-dir", str(self.root / "browser-profile"),
                                 "--", "--headless"], env=env, start_new_session=True,
                                stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)

        def stop():
            try:
                os.killpg(proc.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            proc.wait(timeout=3)
            proc.stderr.close()

        self.addCleanup(stop)
        deadline = time.monotonic() + 4
        while time.monotonic() < deadline:
            if proc.poll() is not None:
                self.fail(proc.stderr.read().decode())
            paths = list((self.root / "minde").glob("chromium-*.sock"))
            if paths:
                break
            time.sleep(0.01)
        else:
            self.fail("broker did not publish its socket")
        path, = paths
        self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)
        self.assertEqual(stat.S_IMODE(path.parent.stat().st_mode) & 0o077, 0)
        self.pid = int(path.stem.split("-")[1])
        self.title = "Pipe"
        self.assertEqual(self.invoke("tabs")["result"], [
            {"id": "probe", "url": "about:blank", "title": "Pipe"}])

    def test_surface_window_arguments_and_enumeration(self):
        self.browser()
        for args in (("7",), ("7", "--json"), ("--window", "7")):
            with self.subTest(args=args):
                rows = self.invoke("surfaces", *args, target=False)["result"]
                self.assertEqual([row["name"] for row in rows], ["native", "cdp", "a11y", "visual"])
        for args in ((), ("--json",)):
            with self.subTest(args=args):
                result = self.invoke("surfaces", *args, target=False)["result"]
                self.assertEqual([entry["window"] for entry in result], self.windows)
                for entry in result:
                    command = entry["surfaces"][1]["command"]
                    self.assertEqual(command[command.index("--window") + 1], str(entry["window"]))
        self.windows.clear()
        self.assertEqual(self.invoke("surfaces", target=False)["result"], [])
        self.locked = True
        self.assertEqual(self.invoke("surfaces", target=False, success=False)["error"], "locked")

    def test_reject_duplicate_target_options(self):
        for option in ("--window=12", "--ipc-socket=/another.sock"):
            with self.subTest(option=option):
                result = self.invoke_raw("tabs", option)
                self.assertEqual(result.returncode, 2, result)
                self.assertIn(b"only once", result.stderr)
        self.assertEqual(self.ipc_calls, [])

    def test_surfaces_rejects_page_options_with_or_without_window(self):
        for target in (True, False):
            for option in ("--selector", "--expression", "--value"):
                with self.subTest(target=target, option=option):
                    result = self.invoke_raw("surfaces", option, "unused", target=target)
                    self.assertEqual(result.returncode, 2, result)
                    self.assertIn(b"do not apply to surfaces", result.stderr)
        self.assertEqual(self.ipc_calls, [])

    def test_ordered_surfaces_with_commands(self):
        self.browser()
        rows = self.invoke("surfaces")["result"]
        self.assertEqual([row["name"] for row in rows], ["native", "cdp", "a11y", "visual"])
        self.assertTrue(rows[1]["ready"])
        for row in rows:
            self.assertIsInstance(row["ready"], bool)
            self.assertIsInstance(row["command"], list)
            self.assertTrue(all(isinstance(arg, str) for arg in row["command"]))
        for row in rows:
            self.assertIn(str(self.ipc), row["command"])
        self.assertIn("wm-screenshot", " ".join(rows[-1]["command"]))
        self.assertIn("7", rows[1]["command"])


class WebSocketTest(unittest.TestCase):
    def receiver(self, data):
        ws = object.__new__(engine["WebSocket"])
        ws.reader = io.BytesIO(data)
        ws.send = Mock()
        return ws

    def test_control_frames_do_not_consume_message_budget(self):
        message = b'["123456"]'
        ws = self.receiver(server_frame(1, message[:-1], final=False) + server_frame(9, b"ping") +
                           server_frame(10, b"pong") + server_frame(0, message[-1:]))
        with patch.dict(ws.receive.__globals__, MAX_FRAME=len(message)):
            self.assertEqual(ws.receive(), ["123456"])
        ws.send.assert_called_once_with(b"ping", 10)

    def test_reject_noncanonical_extended_lengths(self):
        for marker, length in ((126, 125), (127, 65535), (127, 1 << 63)):
            with self.subTest(marker=marker, length=length):
                ws = self.receiver(bytes([0x81, marker]) + struct.pack("!H" if marker == 126 else "!Q", length))
                with self.assertRaises(engine["Failure"]) as caught:
                    ws.receive()
                self.assertEqual(caught.exception.code, "invalid-frame")


class BrokerTest(unittest.TestCase):
    def test_discard_buffered_and_multichunk_frames_through_their_delimiter(self):
        for length in (1000, 70000):
            payload = b'a' * length + b'b' * 1000
            frames = engine["NullFrames"](io.BytesIO(b'{}\0' + payload + b'\0[]\0'))
            with self.subTest(length=length), patch.dict(frames.receive.__globals__, MAX_FRAME=2):
                self.assertEqual(frames.receive(), {})
                with self.assertRaises(engine["Failure"]) as caught:
                    frames.receive()
                self.assertEqual(caught.exception.code, "frame-limit")
                self.assertEqual(caught.exception.head, payload[:512])
                self.assertEqual(caught.exception.tail, payload[-512:])
                self.assertEqual(frames.receive(), [])

    def test_oversized_chromium_reply_fails_only_its_call(self):
        with ExitStack() as stack:
            broker, chromium = socket.socketpair()
            stack.enter_context(broker)
            stack.enter_context(chromium)
            reader = stack.enter_context(broker.makefile("rb"))
            replies = engine["PipeReplies"](reader)
            stack.enter_context(patch.dict(replies.reader.receive.__globals__, MAX_FRAME=100))
            drain = threading.Thread(target=replies.drain)
            drain.start()
            stack.callback(drain.join, 2)
            stack.callback(chromium.shutdown, socket.SHUT_RDWR)

            def exchange(wire):
                # Queue the response only after Chromium receives the command.
                def respond():
                    chromium.recv(1024)
                    chromium.sendall(wire)

                peer = threading.Thread(target=respond)
                peer.start()
                try:
                    return replies.exchange(broker.fileno(), {"id": 7, "method": "Runtime.evaluate"})
                finally:
                    peer.join(2)

            large = b"x" * 70000
            self.assertEqual(exchange(b'{"result":{"value":"' + large + b'"},"id":1}\0'),
                             {"id": 7, "error": {"message": "CDP pipe message too large"}})
            # Ignore both the large event and the late first reply. The second
            # reply shares the same read buffer as the discarded frame's NUL.
            self.assertEqual(exchange(b'{"method":"Log.entryAdded","params":{"id":2,"text":"' +
                                      large + b'"}}\0{"result":"' + large + b'","id":1}\0' +
                                      b'{"id":2,"result":"ok"}\0'), {"id": 7, "result": "ok"})

    def test_stalled_pipe_write_respects_deadline_and_poisoned_frame(self):
        reader, writer = os.pipe()
        with ExitStack() as stack:
            stack.callback(os.close, reader)
            stack.callback(os.close, writer)
            os.set_blocking(writer, False)
            replies = engine["PipeReplies"](io.BytesIO())
            request = {"id": 4, "method": "Runtime.evaluate", "params": {"expression": "x" * (1024 * 1024)}}
            start = time.monotonic()
            with self.assertRaisesRegex(TimeoutError, "write timed out"):
                replies.exchange(writer, request, deadline=start + 0.05)
            self.assertLess(time.monotonic() - start, 0.5)
            with self.assertRaisesRegex(EOFError, "pipe is unusable"):
                replies.exchange(writer, request)

    def test_reply_uses_deadline_left_after_write(self):
        replies = engine["PipeReplies"](io.BytesIO())
        poll = Mock()
        clock = Mock(side_effect=[100, 100.1, 100.5, 100.75])
        with patch.object(time, "monotonic", clock), patch.object(engine["select"], "poll", return_value=poll), \
                patch.object(os, "write", side_effect=lambda _fd, data: len(data)), \
                patch.object(replies.condition, "wait_for", return_value=False) as wait, \
                patch.dict(replies.exchange.__globals__, TIMEOUT=1):
            with self.assertRaisesRegex(TimeoutError, "CDP pipe timed out"):
                replies.exchange(10, {"id": 1, "method": "Target.getTargets"})
        self.assertEqual(wait.call_args.args[1], 0.25)

    def test_failed_detach_stays_tracked_and_cleanup_attempts_every_session(self):
        requests = [dict(id=i, method="Target.attachToTarget") for i in (1, 2, 3)]
        requests += [dict(id=i, method="Target.detachFromTarget", params=dict(sessionId=session))
                     for i, session in ((4, "1"), (5, "3"))]
        client = Mock()
        client.makefile.return_value = io.BytesIO(b"\0".join(map(json_bytes, requests)) + b"\0")
        cleanup = []

        def exchange(_writer, request, *, deadline=None):
            number = request["id"]
            if request["method"] == "Target.attachToTarget":
                return {"id": number, "result": {"sessionId": str(number)}}
            if number == 4:
                return {"id": number, "error": {"message": "detach failed"}}
            if not number:
                self.assertGreater(deadline, time.monotonic())
                cleanup.append(request["params"]["sessionId"])
                if len(cleanup) == 1:
                    raise TimeoutError("cleanup failed")
            return {"id": number, "result": {}}

        with self.assertRaises(EOFError):
            engine["relay"](client, SimpleNamespace(exchange=exchange), 10)
        self.assertCountEqual(cleanup, ["1", "2"])

    def test_setup_failure_terminates_child_and_closes_parent_fds(self):
        broker = engine["broker"]
        pipe = os.pipe
        fds = []

        def track_pipe():
            ends = pipe()
            fds.extend(ends)
            return ends

        child = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"])
        try:
            with tempfile.TemporaryDirectory() as path, \
                    patch.dict(broker.__globals__, broker_directory=lambda **_: Path(path)), \
                    patch.object(os, "pipe", side_effect=track_pipe), \
                    patch.object(os, "posix_spawnp", return_value=child.pid), \
                    patch.object(os, "set_blocking", side_effect=OSError("setup failed")):
                with self.assertRaisesRegex(OSError, "setup failed"):
                    broker(SimpleNamespace(args=[], user_data_dir=path))
            with self.assertRaises(ChildProcessError):
                os.waitpid(child.pid, os.WNOHANG)
            self.assertEqual(len(fds), 4)
            for fd in fds:
                with self.assertRaises(OSError):
                    os.fstat(fd)
        finally:
            child.poll()
            if child.returncode is None:
                child.kill()
                child.wait(timeout=2)

    def test_child_ignoring_sigterm_is_killed_and_reaped(self):
        child = subprocess.Popen([sys.executable, "-c",
                                  "import signal; signal.signal(signal.SIGTERM, signal.SIG_IGN); "
                                  "print('ready', flush=True); signal.pause()"], stdout=subprocess.PIPE)
        try:
            self.assertEqual(child.stdout.readline(), b"ready\n")
            start = time.monotonic()
            engine["stop_chromium"](child.pid)
            self.assertLess(time.monotonic() - start, 1.5)
            with self.assertRaises(ChildProcessError):
                os.waitpid(child.pid, os.WNOHANG)
        finally:
            child.stdout.close()
            child.poll()
            if child.returncode is None:
                child.kill()
                child.wait(timeout=2)


if __name__ == "__main__":
    unittest.main()
