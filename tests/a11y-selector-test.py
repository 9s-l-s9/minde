#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""AT-SPI target selection, cached traversal, batch gating and daemon transport."""
import contextlib
import enum
import io
import json
import os
import runpy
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

HELPER = Path(__file__).resolve().parents[1] / "scripts/minde-a11y"
bridge = runpy.run_path(str(HELPER))


def accessible(name, role, *children):
    node = Mock()
    node.get_name.return_value = name
    node.get_role_name.return_value = role
    node.get_child_count.return_value = len(children)
    node.get_child_at_index.side_effect = children.__getitem__
    return node


class TargetTest(unittest.TestCase):
    def check_refusal(self, windows, code, within_name=None):
        api = Mock()
        api.init.return_value = 0
        app = accessible("app", "application", *windows)
        app.get_process_id.return_value = 23
        api.get_desktop.return_value = accessible("desktop", "desktop", app)
        args = SimpleNamespace(operation="click", pid=23, title="Properties",
                               role="push-button", name="OK", within_name=within_name, within_role=None)
        with self.assertRaises(bridge["Failure"]) as caught:
            bridge["request"](api, args)
        self.assertEqual(caught.exception.code, code)
        api.Action.do_action.assert_not_called()

    def test_duplicate_window(self):
        self.check_refusal([accessible("Properties", "frame"),
                            accessible("Properties", "dialog")], "ambiguous")

    def test_disabled_button_with_stale_enabled_state(self):
        button = accessible("OK", "push button")
        button.get_state_set.return_value.contains.side_effect = lambda _: not button.clear_cache_single.called
        self.check_refusal([accessible("Properties", "frame", button)], "disabled")

    def test_duplicate_button(self):
        self.check_refusal([accessible("Properties", "dialog",
                                       accessible("OK", "push button"),
                                       accessible("OK", "push button"))], "ambiguous")

    def test_duplicate_parent(self):
        self.check_refusal([accessible("Properties", "dialog",
                                       accessible("Section", "panel", accessible("OK", "push button")),
                                       accessible("Section", "panel"))], "ambiguous", "Section")

    def test_other_window_button(self):
        self.check_refusal([accessible("Unrelated", "dialog", accessible("OK", "push button")),
                            accessible("Properties", "dialog")], "not-found")


class Compositor(socketserver.UnixStreamServer):
    """One Scheme expression, half-close, one response, like the control socket."""

    def __init__(self, path):
        class Handler(socketserver.StreamRequestHandler):
            def handle(self):
                expression = self.rfile.read().decode("ascii")
                self.server.queries.append(expression)
                self.wfile.write(self.server.reply(expression))

        super().__init__(str(path), Handler)
        path.chmod(0o600)
        self.reply = lambda _: b"(ok (23 (85 98 101 114)))\n"
        self.queries = []

    def start(self, case):
        thread = threading.Thread(target=self.serve_forever, kwargs={"poll_interval": .02})
        thread.start()
        case.addCleanup(self.server_close)
        case.addCleanup(thread.join)
        case.addCleanup(self.shutdown)


class LocalTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.runtime = Path(directory.name)
        self.ipc = self.runtime / "minde-ipc.sock"
        self.wid = ["--window", "42", "--ipc-socket", str(self.ipc)]
        self.server = Compositor(self.ipc)
        self.server.start(self)
        self.env = dict(os.environ, XDG_RUNTIME_DIR=directory.name,
                        AT_SPI_BUS_ADDRESS="unix:path=/unit-test-only",
                        MINDE_A11Y_DAEMON="1", PYTHONDONTWRITEBYTECODE="1")

    def cli(self, argv, **env):
        return subprocess.run([sys.executable, str(HELPER), *argv], capture_output=True,
                              env={**self.env, **env}, timeout=5, check=False)


class IdentityTest(LocalTest):
    def test_unicode_codepoints_and_lock_gate_in_one_query(self):
        self.server.reply = lambda _: b"(ok (23 (34 92 128578 10)))\n"
        self.assertEqual(bridge["resolve_identity"](42, str(self.ipc)), (23, '"\\🙂\n'))
        expression, = self.server.queries
        for field in ("wm-session-locked?", "wm-window-pid", "wm-window-title", "char->integer"):
            self.assertIn(field, expression)
        self.assertIn("42", expression)

    def test_exit_status(self):
        for reply, status in [(b"(ok locked)\n", 1), (b"(ok #f)\n", 1),
                              (b"incomplete wire reply", 3)]:
            with self.subTest(reply=reply):
                self.server.reply = lambda _, data=reply: data
                response = self.cli(["tree", *self.wid], MINDE_A11Y_DAEMON="0")
                self.assertEqual(response.returncode, status, response)
        response = self.cli(["tree", "--window", "42", "--ipc-socket",
                             str(self.runtime / "missing")], MINDE_A11Y_DAEMON="0")
        self.assertEqual(response.returncode, 3, response)


    def test_legacy_pid_uses_existing_lock_socket(self):
        self.server.reply = lambda _: b"(ok #t)\n"
        response = self.cli(["tree", "--pid", "23", "--title", "Properties"], MINDE_A11Y_DAEMON="0")
        self.assertEqual(response.returncode, 1)
        self.assertEqual(json.loads(response.stdout)["error"], "locked")
        self.assertIn("wm-session-locked?", self.server.queries[0])

    def test_socket_parent_is_resolved_in_filesystem_order(self):
        public = self.runtime / "public"
        public.mkdir(mode=0o755)
        child = self.runtime / "child"
        child.mkdir()
        (public / "link").symlink_to(child)
        path = public / "link/../minde-ipc.sock"
        self.assertEqual(bridge["resolve_identity"](42, path), (23, "Uber"))

    def test_reject_foreign_compositor_peer_before_sending(self):
        sock = Mock()
        sock.getsockopt.return_value = struct.pack("=iII", os.getpid(), os.geteuid() + 1, 0)
        with patch.object(socket, "socket", return_value=contextlib.nullcontext(sock)):
            with self.assertRaises(bridge["Failure"]) as caught:
                bridge["ipc_reply"](self.ipc, "(wm-session-locked?)")
        self.assertEqual(caught.exception.code, "transport")
        sock.sendall.assert_not_called()

    def test_reject_duplicate_targets(self):
        for option in ("--window=43", "--ipc-socket=/another.sock"):
            with self.subTest(option=option):
                response = self.cli(["tree", *self.wid, option], MINDE_A11Y_DAEMON="0")
                self.assertEqual(response.returncode, 2, response)
                self.assertIn(b"only once", response.stderr)
        self.assertEqual(self.server.queries, [])


class BatchTest(LocalTest):
    entry_result = {"role": "text", "name": "Entry", "bounds": None}

    def run_batch(self, ops, target=None, on_click=None, **engine):
        mutations = []
        api = Mock()
        api.init.return_value = 0
        entry = accessible("Entry", "text")
        entry.get_component_iface.return_value = None
        ok = accessible("OK", "push button")
        app = accessible("app", "application", accessible("Uber", "dialog", entry, ok))
        app.get_process_id.return_value = 23
        api.get_desktop.return_value = accessible("desk", "desktop", app)
        api.Action.get_n_actions.return_value = 1
        api.Action.get_action_name.return_value = "click"

        def click(widget, index):
            self.assertIs(widget, ok)
            self.assertEqual(index, 0)
            mutations.append(("click", widget.get_name()))
            if on_click is not None:
                on_click(entry)
            return True

        def set_text(widget, value):
            self.assertIs(widget, entry)
            mutations.append(("set-text", value))
            return True

        api.Action.do_action.side_effect = click
        api.EditableText.set_text_contents.side_effect = set_text
        run = bridge["run_request"]
        stdout = io.StringIO()
        with patch.dict(run.__globals__, load_atspi=lambda: api, **engine), \
                patch.dict(os.environ, MINDE_A11Y_SNAPSHOT="0"), \
                contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(io.StringIO()):
            code = run(["batch", *(self.wid if target is None else target)], json.dumps(ops).encode())
        return code, json.loads(stdout.getvalue()), mutations

    def test_batch_success(self):
        code, data, mutations = self.run_batch([
            {"op": "find", "name": "Entry"}, {"op": "set-text", "name": "Entry", "value": ""},
            {"op": "click", "name": "OK"}])
        self.assertEqual(code, 0, data)
        self.assertEqual(data, {"ok": True, "results": [self.entry_result, True, True]})
        self.assertEqual(mutations, [("set-text", ""), ("click", "OK")])
        self.assertGreaterEqual(len(self.server.queries), 3)

    def test_pid_title_batch(self):
        self.server.reply = lambda _: b"(ok #f)\n"
        code, data, mutations = self.run_batch([{"op": "click", "name": "OK"}],
                                               ["--pid", "23", "--title", "Uber", "--ipc-socket", str(self.ipc)])
        self.assertEqual((code, data, mutations), (0, {"ok": True, "results": [True]}, [("click", "OK")]))
        self.assertEqual(self.server.queries, ["(wm-session-locked?)"] * 3)

    def test_batch_stops_at_first_failure(self):
        code, data, mutations = self.run_batch([
            {"op": "find", "name": "Entry"}, {"op": "find", "name": "Missing"},
            {"op": "click", "name": "OK"}])
        self.assertEqual((code, data["failed_index"], data["completed"], data["error"]),
                         (1, 1, [self.entry_result], "not-found"))
        self.assertFalse(data["ok"])
        self.assertFalse(mutations)

    def test_lock_during_batch(self):
        initial = self.server.reply
        self.server.reply = lambda expr: (initial(expr) if len(self.server.queries) <= 2
                                          else b"(ok locked)\n")
        code, data, mutations = self.run_batch([
            {"op": "find", "name": "Entry"}, {"op": "click", "name": "OK"}])
        self.assertEqual((code, data["ok"], data["failed_index"], data["completed"]),
                         (1, False, 1, [self.entry_result]))
        self.assertFalse(mutations)

    def test_click_then_lock_refuses_inspect(self):
        def lock(_entry):
            self.server.reply = lambda _: b"(ok locked)\n"

        code, data, mutations = self.run_batch([
            {"op": "click", "name": "OK"}, {"op": "inspect", "name": "Entry"}], on_click=lock)
        self.assertEqual((code, data["error"], data["failed_index"], data["completed"]), (1, "locked", 1, [True]))
        self.assertEqual(mutations, [("click", "OK")])
        self.assertEqual(len(self.server.queries), 4)

    def test_mutation_invalidates_snapshot_for_later_reads(self):
        snapshot = Mock()
        snapshot.children.return_value = [(0, accessible("Entry", "text"))]
        make_snapshot = Mock(return_value=snapshot)

        def rename(entry):
            entry.get_name.return_value = "Edited"

        code, data, _ = self.run_batch([
            {"op": "tree", "depth": 1}, {"op": "click", "name": "OK"}, {"op": "tree", "depth": 1}],
            on_click=rename, make_snapshot=make_snapshot)
        self.assertEqual(code, 0, data)
        self.assertEqual(data["results"][0][1]["name"], "Entry")
        self.assertEqual(data["results"][2][1]["name"], "Edited")
        make_snapshot.assert_called_once()

    def test_batch_response_limit_retains_completed_mutation(self):
        operations = [{"op": "click", "name": "OK"}, {"op": "tree"},
                      {"op": "tree"}, {"op": "click", "name": "OK"}]
        code, data, mutations = self.run_batch(operations, MAX_BODY=340)
        self.assertEqual((code, data["error"]["code"], data["failed_index"]), (1, "response-too-large", 2))
        self.assertEqual(len(data["completed"]), 2)
        self.assertIs(data["completed"][0], True)
        self.assertEqual(mutations, [("click", "OK")])


class DaemonTest(LocalTest):
    @property
    def path(self):
        return self.runtime / "minde/a11y.sock"

    def start_daemon(self, idle=10):
        script = "import runpy,sys; sys.exit(runpy.run_path(sys.argv[1])['serve'](float(sys.argv[2])))"
        process = subprocess.Popen([sys.executable, "-c", script, str(HELPER), str(idle)],
                                   env=self.env, stderr=subprocess.PIPE, stdout=subprocess.PIPE)
        self.addCleanup(process.communicate, timeout=4)
        self.addCleanup(process.terminate)
        until = time.monotonic() + 3
        while time.monotonic() < until:
            if process.poll() is not None:
                self.fail(f"daemon exited before listen: {process.communicate()}")
            with socket.socket(socket.AF_UNIX) as probe:
                if self.path.exists() and probe.connect_ex(str(self.path)) == 0:
                    return process
            time.sleep(.01)
        self.fail("timed out waiting for daemon")

    def wire(self, argv, stdin=b"", bus=None):
        args = b"\0".join(os.fsencode(a) for a in argv)
        if bus is None:
            bus = self.env["AT_SPI_BUS_ADDRESS"].encode()
        header = f"MINDE-A11Y-V1 {len(args)} {len(stdin)} {len(bus)}\n".encode()
        with socket.socket(socket.AF_UNIX) as client:
            client.settimeout(3)
            client.connect(str(self.path))
            client.sendall(header + bus + args + stdin)
            client.shutdown(socket.SHUT_WR)
            with client.makefile("rb") as response:
                header = response.readline()
                if header == b"MINDE-A11Y-BUS-MISMATCH\n":
                    return header
                version, status, out, err = header.split()
                self.assertEqual(version, b"MINDE-A11Y-V1")
                stdout = response.read(int(out))
                stderr = response.read(int(err))
                self.assertEqual((len(stdout), len(stderr)), (int(out), int(err)))
                self.assertEqual(response.read(), b"")
                return int(status), stdout, stderr

    def test_locked_each_request_and_bus_mismatch(self):
        self.start_daemon()
        self.assertEqual(stat.S_IMODE(self.path.stat().st_mode), 0o600)
        self.assertEqual(self.wire(["tree", *self.wid], bus=b"different bus"),
                         b"MINDE-A11Y-BUS-MISMATCH\n")
        self.assertFalse(self.server.queries)
        for reply, message in [(b"(ok locked)\n", b"locked"),
                               (b"(ok #f)\n", b"unknown window")]:
            self.server.reply = lambda _, data=reply: data
            code, out, err = self.wire(["tree", *self.wid])
            self.assertEqual(code, 1)
            self.assertIn(message, out + err)
        self.assertEqual(len(self.server.queries), 2)
        # The foreign-bus call must still reach the compositor in the caller.
        response = self.cli(["tree", *self.wid], AT_SPI_BUS_ADDRESS="different bus")
        self.assertEqual(response.returncode, 1)
        self.assertIn(b"unknown window", response.stdout + response.stderr)
        self.assertEqual(len(self.server.queries), 3)

    def test_wire_forwards_stdin_and_separates_stderr(self):
        self.start_daemon()
        status, stdout, stderr = self.wire(["batch", *self.wid], b"[]")
        self.assertEqual(status, 0)
        self.assertEqual(json.loads(stdout), {"ok": True, "results": []})
        self.assertEqual(stderr, b"")
        status, stdout, stderr = self.wire(["tree", *self.wid, "--bad-option"])
        self.assertEqual((status, stdout), (2, b""))
        self.assertIn(b"--bad-option", stderr)
        self.assertEqual(self.wire(["batch", *self.wid], b"[]")[0], 0)

    def test_foreign_peer_rejected_before_reading_matching_bus(self):
        conn = Mock()
        conn.getsockopt.return_value = struct.pack("=iII", os.getpid(), os.geteuid() + 1, 0)
        handle = bridge["handle_connection"]
        same_bus = Mock(return_value=True)
        with patch.dict(handle.__globals__, same_bus=same_bus):
            with self.assertRaises(PermissionError):
                handle(conn)
        conn.makefile.assert_not_called()
        same_bus.assert_not_called()

    def test_daemon_caps_total_response_body_bytes(self):
        handle = bridge["handle_connection"]
        bus = self.env["AT_SPI_BUS_ADDRESS"].encode()

        def oversized(*args, **kwargs):
            print("o" * 120)
            print("é" * 30, file=sys.stderr)
            return 0

        with contextlib.ExitStack() as stack:
            server, client = map(stack.enter_context, socket.socketpair())
            client.settimeout(1)
            client.sendall(f"MINDE-A11Y-V1 4 0 {len(bus)}\n".encode() + bus + b"tree")
            with patch.dict(os.environ, self.env), patch.dict(handle.__globals__, run_request=oversized, MAX_BODY=150):
                handle(server)
                reply = stack.enter_context(client.makefile("rb"))
                status, out, err = bridge["sizes"](reply.readline(), response=True)
                self.assertEqual((status, err), (1, 0))
                data = json.loads(reply.read(out))
                self.assertEqual((data["error"]["code"], data["completed"]), ("response-too-large", []))
                self.assertEqual(bridge["sizes"](b"MINDE-A11Y-V1 3 100 50\n", response=True), (3, 100, 50))

    def test_stale_socket_duplicate_daemon_and_idle_exit(self):
        self.path.parent.mkdir(mode=0o700)
        with socket.socket(socket.AF_UNIX) as dead:
            dead.bind(str(self.path))
        self.path.chmod(0o600)
        process = self.start_daemon(idle=1)
        duplicate = self.cli(["--serve"])
        self.assertEqual(duplicate.returncode, 0, duplicate)
        self.assertIsNone(process.poll())
        self.assertEqual(process.wait(timeout=4), 0)
        self.assertFalse(self.path.exists())

    def test_absent_and_stale_socket_run_cold_request_without_waiting(self):
        # Keep the detached spawn from becoming ready. This request must still
        # complete, and the next invocation must recover a dead server socket.
        main = bridge["main"]
        self.path.parent.mkdir(mode=0o700)
        self.server.reply = lambda _: b"(ok locked)\n"
        with patch.dict(os.environ, self.env), patch.dict(main.__globals__, spawn_daemon=Mock()):
            spawn = main.__globals__["spawn_daemon"]
            for attempt in (1, 2):
                if attempt == 2:
                    with socket.socket(socket.AF_UNIX) as dead:
                        dead.bind(str(self.path))
                    self.path.chmod(0o600)
                with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                    self.assertEqual(main(["tree", *self.wid]), 1)
                self.assertEqual(spawn.call_count, attempt)
                self.assertEqual(len(self.server.queries), attempt)

    def test_lost_mutation_reply_is_not_replayed(self):
        self.path.parent.mkdir(mode=0o700)
        with socket.socket(socket.AF_UNIX) as fake:
            fake.bind(str(self.path))
            self.path.chmod(0o600)
            fake.listen()

            def abandon():
                with fake.accept()[0] as peer, peer.makefile("rb") as request:
                    request.read()

            thread = threading.Thread(target=abandon, daemon=True)
            thread.start()
            result = self.cli(["click", "--name", "Save", *self.wid])
            thread.join(timeout=2)
            self.assertEqual(result.returncode, 3, result)
            self.assertFalse(self.server.queries)

    def test_refuse_shared_directory(self):
        self.path.parent.mkdir(mode=0o700)
        self.path.parent.chmod(0o755)
        response = self.cli(["--serve"])
        self.assertNotEqual(response.returncode, 0)
        self.assertFalse(self.path.exists())


class Role(enum.IntEnum):
    FRAME = 1
    PANEL = 2
    LABEL = 3
    EXTENDED = 4


class SnapshotNode:
    bus = ":1.23"

    def __init__(self, path, role, name, *kids):
        self.path = "/" + path
        self.app = SimpleNamespace(bus_name=self.bus)
        self.role = role
        self.name = name
        self.kids = kids
        self.count_reads = 0

    def get_child_count(self):
        self.count_reads += 1
        return len(self.kids)

    def get_child_at_index(self, index):
        return self.kids[index]

    def get_name(self):
        return self.name

    def get_role_name(self):
        return self.role.name.lower()

    def row(self, parent, index, state=(0, 0)):
        return ((self.bus, self.path), (self.bus, "/app"), (self.bus, parent),
                index, len(self.kids), [], self.name, int(self.role), "", state)


class SnapshotTest(unittest.TestCase):
    def setUp(self):
        self.leaf = SnapshotNode("leaf", Role.LABEL, "Übersicht")
        self.panel = SnapshotNode("panel", Role.PANEL, "Section", self.leaf)
        self.window = SnapshotNode("frame", Role.FRAME, "Properties", self.panel)
        self.app = accessible("app", "application", self.window)
        self.app.get_process_id.return_value = 23
        self.api = SimpleNamespace(init=lambda: 0,
                                   get_desktop=lambda _: accessible("desk", "desktop", self.app),
                                   Cache=SimpleNamespace(STATES=16),
                                   Role=Role, role_get_name=lambda r: Role(r).name.lower(),
                                   StateType=SimpleNamespace(MANAGES_DESCENDANTS=31, DEFUNCT=6, STALE=27))
        self.args = SimpleNamespace(operation="tree", pid=23, title="Properties",
                                    depth=2, within_role=None, within_name=None)
        self.rows = [self.window.row("/app", 0), self.panel.row("/frame", 0),
                     self.leaf.row("/panel", 0)]

    def tree(self, rows):
        snapshot = bridge["Snapshot"](self.api, lambda bus: rows)
        return bridge["request"](self.api, self.args, snapshot)

    def test_complete_cache_skips_child_enumeration(self):
        tree = self.tree(self.rows)
        self.assertEqual([r["name"] for r in tree], ["Properties", "Section", "Übersicht"])
        self.assertEqual(sum(n.count_reads for n in (self.window, self.panel, self.leaf)), 0)

    def test_partial_empty_and_inconsistent(self):
        expected = self.tree(self.rows)
        for rows in [self.rows[:-1], [], self.rows[:2] + [self.leaf.row("/panel", 1)],
                     [self.rows[0], self.panel.row("/frame", 0, (1 << 31, 0)), self.rows[2]]]:
            with self.subTest(rows=rows):
                self.panel.count_reads = 0
                self.assertEqual(self.tree(rows), expected)
                self.assertGreater(self.panel.count_reads, 0)

    def test_cached_selector_rechecks_materialized_widget(self):
        # A row still has its old name when lookup resolves the live handle.
        self.leaf.name = "Renamed"
        self.args.operation = "find"
        self.args.name = "Übersicht"
        self.args.role = None
        with self.assertRaises(bridge["Failure"]) as caught:
            self.tree(self.rows)
        self.assertEqual(caught.exception.code, "not-found")

    def test_mutation_requires_live_widget_and_scope_uniqueness(self):
        self.args.operation = "click"
        self.args.name, self.args.role = "Übersicht", None
        duplicate = SnapshotNode("other", Role.LABEL, "Übersicht")
        self.panel.kids = [self.leaf, duplicate]
        self.api.Action = Mock()
        for scope in (None, "Section"):
            with self.subTest(scope=scope):
                if scope is not None:
                    self.panel.kids = [self.leaf]
                    self.window.kids = [self.panel, SnapshotNode("other-panel", Role.PANEL, scope)]
                    self.args.within_name = scope
                with self.assertRaises(bridge["Failure"]) as caught:
                    self.tree(self.rows)
                self.assertEqual(caught.exception.code, "ambiguous")
        self.app.set_cache_mask.assert_called_with(self.api.Cache.STATES)
        self.api.Action.do_action.assert_not_called()

    def test_cached_miss_and_ambiguity_retry_live(self):
        self.args.operation = "find"
        self.args.name, self.args.role = "Fresh", None
        self.leaf.name = "Fresh"
        self.leaf.get_component_iface = lambda: None
        self.assertEqual(self.tree(self.rows)["name"], "Fresh")

        other = SnapshotNode("other", Role.LABEL, "Fresh")
        self.panel.kids = [self.leaf, other]
        rows = [self.window.row("/app", 0), self.panel.row("/frame", 0),
                self.leaf.row("/panel", 0), other.row("/panel", 1)]
        other.name = "Old"
        self.assertEqual(self.tree(rows)["name"], "Fresh")

    def test_cached_scope_and_depth(self):
        self.args.within_name = "Section"
        self.args.depth = 1
        self.assertEqual(self.tree(self.rows), [
            {"depth": 0, "role": "panel", "name": "Section"},
            {"depth": 1, "role": "label", "name": "Übersicht"},
        ])
        self.args.depth = 0
        with self.assertRaises(bridge["Failure"]) as caught:
            self.tree(self.rows)
        self.assertEqual(caught.exception.code, "not-found")

    def test_node_limit(self):
        self.window.kids = [SnapshotNode(f"child{i}", Role.LABEL, str(i)) for i in range(4096)]
        rows = [self.window.row("/app", 0)] + [n.row("/frame", i) for i, n in enumerate(self.window.kids)]
        with self.assertRaises(bridge["Failure"]) as caught:
            self.tree(rows)
        self.assertEqual(caught.exception.code, "tree-limit")


if __name__ == "__main__":
    unittest.main()
