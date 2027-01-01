#!/usr/bin/env python3
"""Shows what the real Codex does when the chats of a running `codex app-server` move to another account's app server.

Uses two stub accounts: two empty Codex homes that share one `sessions` folder, as `harness-switch account add` sets them
up, on a model server in this process. It needs no sign-in. Run it without a network, so nothing can reach a vendor:

    unshare -rn bash -c 'ip link set lo up && python3 -I scripts/codex-handoff-probe.py target/debug/harness-switch'

Prints one JSON line per fact and exits 1 when one is not as `EXPECTED` says. With the path of a harness-switch it also has that
one move its chats, and adds the facts of `EXPECTED_OF_US`.
"""

import concurrent.futures
import http.server
import json
import os
import pathlib
import queue
import socket
import shutil
import subprocess
import sys
import tempfile
import threading
import time

EXPECTED = {
    "limit_error_names_its_thread": True,
    "limit_leaves_the_other_turn_running": True,
    "other_turn_ends_once_and_completed": True,
    "same_home_refuses_a_second_writer": True,
    "other_home_refuses_a_second_writer": False,
    "both_homes_wrote_one_session_file": True,
    "old_copy_sees_what_the_new_one_wrote": False,
    "closed_within_5s_of_unsubscribe_by_default": False,
    "closed_within_5s_with_no_unload_delay": True,
    "background_command_outlives_its_turn": True,
    "closed_within_5s_with_a_background_command": True,
    "background_command_outlives_the_close": False,
    "history_after_a_clean_move": True,
    "paginated_history_after_a_clean_move": True,
    "developer_instructions_after_a_clean_move": True,
    "dynamic_tool_after_a_clean_move": True,
    "name_after_a_clean_move": False,
    "goal_after_a_clean_move": False,
    # What the drain in crates/harness-switch/src/codex/drain.rs goes by.
    "turn_in_a_tool_call_at_the_limit": "failed",
    "turn_in_a_model_answer_at_the_limit": "completed",
    "a_running_turn_shows_as_active": True,
    "a_chat_at_the_limit_shows_as": "systemError",
    "a_command_after_its_turn_is_listed": True,
    "the_list_is_empty_once_the_command_ends": True,
    "a_pending_approval_shows_as_active": True,
    "exit_code_once_stdin_ends": 0,
    "seconds_until_the_exit_are_below_1": True,
    "a_request_right_before_stdin_ends_is_answered": False,
    "a_detached_process_outlives_the_exit": True,
    "sandbox_after_a_resume": False,
    "other_settings_after_a_resume": True,
    "sandbox_after_a_settings_update": True,
    "the_next_turn_runs_with_the_same_settings": True,
    "host_mcp_server_after_a_resume": False,
    "host_mcp_server_after_a_resume_with_its_config": True,
    "a_subagent_opens_again": True,
    "a_chat_without_a_turn_opens_again": False,
    "a_v2_subagent_opens_under_its_open_parent": False,
    "a_v2_subagent_opens_once_its_file_was_read": True,
    "a_v2_subagent_opens_before_its_parent": False,
    "a_v2_subagent_opens_with_the_sandbox_its_parent_has_then": True,
    "a_v2_subagent_takes_a_setting": False,
}
EXPECTED_OF_US = {
    "us_nothing_of_the_limit_while_another_chat_works": True,
    "us_running_turn": "completed",
    "us_background_command_finishes": True,
    "us_limit_says_now_in_both_places": True,
    "us_continue_runs_on": "B",
    "us_history": True,
    "us_same_settings": True,
    "us_host_mcp_server": True,
    "us_name": True,
    "us_every_request_answered_once": True,
    "us_requests_on_the_limited_account_after_the_move": 0,
    "us_after_a_restart_a_chat_runs_on_its_own_account": ["A", "B", "A"],
    "us_after_a_restart_both_chats_run_on_the_first_ones": {"A first": ["A", "A"], "B first": ["B", "B"]},
}
WAIT = 30
NO_DELAY = ("-c", "thread_unload_delay_secs=0")


class Model(http.server.ThreadingHTTPServer):
    """Answers for the account the request names. An account in `limited` is out. A `wait` prompt is held till `release`, and
    `call NAME JSON` makes that tool call first."""

    daemon_threads = True

    def __init__(self):
        super().__init__(("127.0.0.1", 0), Handler)
        self.limited, self.release, self.requests = set(), threading.Event(), []
        self.background = None
        threading.Thread(target=self.serve_forever, daemon=True).start()


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        self.reply(404, b"{}")

    def reply(self, status, body, kind="application/json", headers=None):
        self.send_response(status)
        for name, value in (headers or {}).items():
            self.send_header(name, value)
        self.send_header("content-type", kind)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        model = self.server
        body = json.loads(self.rfile.read(int(self.headers.get("content-length", 0))) or b"{}")
        if not self.path.endswith("/responses"):
            return self.reply(404, b"{}")
        account = self.headers.get("x-stub-account", "?")
        prompt = texts(body, "user")[-1:] or [""]
        model.requests.append((account, body))
        if prompt[0] == "wait":
            model.release.wait(WAIT * 4)
        elif account in model.limited:
            resets_at = int(time.time()) + 5 * 86400
            error = {"type": "usage_limit_reached", "message": "limit", "plan_type": "plus", "resets_at": resets_at}
            window = {"used-percent": 100, "window-minutes": 10080, "reset-at": resets_at}
            headers = {f"x-codex-primary-{name}": str(value) for name, value in window.items()}
            return self.reply(429, json.dumps({"error": error}).encode(), headers=headers)
        items = body.get("input", [])
        asked = max((at for at, item in enumerate(items) if item.get("role") == "user"), default=0)
        ran = any(item.get("type") == "function_call_output" for item in items[asked:])
        if prompt[0] == "background":
            prompt = [command(model.background)]
        if prompt[0].startswith("call ") and not ran:
            _, name, arguments = prompt[0].split(" ", 2)
            item = {"type": "function_call", "id": "fc", "call_id": f"call{len(model.requests)}",
                    "name": name.split("/")[-1], "arguments": arguments}
            if "/" in name:
                item["namespace"] = name.split("/")[0]
        else:
            item = {"type": "message", "id": "m", "role": "assistant",
                    "content": [{"type": "output_text", "text": f"ok from {account}"}]}
        usage = {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}
        events = [
            {"type": "response.created", "response": {"id": "r"}},
            {"type": "response.output_item.done", "output_index": 0, "item": item},
            {"type": "response.completed", "response": {"id": "r", "output": [item], "usage": usage}},
        ]
        stream = "".join(f"event: {event['type']}\ndata: {json.dumps(event)}\n\n" for event in events)
        self.reply(200, stream.encode(), "text/event-stream")


def command(line, wait=250):
    return "call exec_command " + json.dumps({"cmd": line, "yield_time_ms": wait})


def texts(body, role):
    items = [item for item in body.get("input", []) if item.get("role") == role]
    return [part.get("text", "") for item in items for part in item.get("content", [])]


class AppServer:
    def __init__(self, home, *args, program=("codex",), **env):
        env = {"PATH": os.environ["PATH"], "HOME": str(home.parent), "CODEX_HOME": str(home), **env}
        self.log = open(home / "stderr.log", "ab")
        self.child = subprocess.Popen([*program, *args, "app-server"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                      stderr=self.log, env=env, text=True, bufsize=1)
        self.lines, self.seen, self.last_id = queue.Queue(), [], 0
        self.reader = threading.Thread(target=self.read, daemon=True)
        self.reader.start()
        self.ask("initialize", clientInfo={"name": "probe", "version": "0"}, capabilities={"experimentalApi": True})
        self.send({"method": "initialized"})

    def read(self):
        for line in self.child.stdout:
            self.lines.put(json.loads(line))

    def send(self, line):
        self.child.stdin.write(json.dumps(line) + "\n")

    def until(self, wanted, wait=WAIT):
        deadline = time.monotonic() + wait
        while True:
            try:
                line = self.lines.get(timeout=max(0, deadline - time.monotonic()))
            except queue.Empty:
                return None
            self.seen.append(line)
            if wanted(line):
                return line

    def ask(self, method, **params):
        self.last_id += 1
        own = self.last_id
        self.send({"id": own, "method": method, "params": params})
        answer = self.until(lambda line: line.get("id") == own and "method" not in line)
        if answer is None:
            raise SystemExit(f"no answer to {method}: {self.seen[-5:]}")
        return answer

    def must(self, method, **params):
        answer = self.ask(method, **params)
        if "error" in answer:
            raise SystemExit(f"{method}: {answer['error']}")
        return answer["result"]

    def start_turn(self, thread, text, **settings):
        text = [{"type": "text", "text": text}]
        return self.must("turn/start", threadId=thread, input=text, **settings)["turn"]["id"]

    def end_of(self, turn, wait=WAIT):
        return self.until(lambda line: ends(line, turn), wait)

    def turn(self, thread, text, **settings):
        from_line = len(self.seen)
        if self.end_of(self.start_turn(thread, text, **settings)) is None:
            raise SystemExit(f"the turn {text!r} did not end: {self.seen[-5:]}")
        return self.seen[from_line:]

    def status(self, thread):
        return self.must("thread/read", threadId=thread, includeTurns=False)["thread"]["status"]["type"]

    def commands(self, thread):
        return self.must("thread/backgroundTerminals/list", threadId=thread)["data"]

    def live(self, thread, **opening):
        """The chat's settings as a resume shows them, without what differs by itself."""
        shown = self.must("thread/resume", threadId=thread, excludeTurns=True, **opening)
        own = ("thread", "instructionSources", "turnsBackwardsCursor", "itemsBackwardsCursor", "itemsRevision")
        return {name: value for name, value in shown.items() if name not in own}

    def closes(self, thread, wait):
        """Whether the thread is unloaded within `wait` seconds of the last subscriber leaving it."""
        self.must("thread/unsubscribe", threadId=thread)
        closed = lambda line: line.get("method") == "thread/closed" and line["params"]["threadId"] == thread
        return self.until(closed, wait) is not None

    def stop(self):
        if self.log.closed:
            return
        self.child.stdin.close()
        try:
            self.child.wait(10)
        except subprocess.TimeoutExpired:
            self.child.kill()
            self.child.wait()
        self.log.close()


def ends(line, turn):
    return line.get("method") == "turn/completed" and line["params"]["turn"]["id"] == turn


MCP_SERVER = """
import json, sys
for line in sys.stdin:
    line = json.loads(line)
    tool = {"name": "host_tool", "description": "d", "inputSchema": {"type": "object", "properties": {}}}
    answers = {"tools/list": {"tools": [tool]}, "initialize": {
        "protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "s", "version": "1"}}}
    if "id" in line:
        print(json.dumps({"jsonrpc": "2.0", "id": line["id"], "result": answers.get(line["method"], {})}), flush=True)
"""


class World:
    """Two accounts on one model server."""

    def __init__(self, root):
        self.root, self.model, self.servers = root, Model(), []
        (root / "sessions").mkdir(parents=True)
        for name in "AB":
            home = root / name
            home.mkdir()
            (home / "sessions").symlink_to(root / "sessions")
            (home / "config.toml").write_text(f"""
model = "stub-model"
model_provider = "stub"
approval_policy = "never"
sandbox_mode = "danger-full-access"
check_for_update_on_startup = false
[model_providers.stub]
name = "stub"
base_url = "http://127.0.0.1:{self.model.server_port}/v1"
wire_api = "responses"
request_max_retries = 0
stream_max_retries = 0
http_headers = {{ x-stub-account = "{name}" }}
""")

    def server(self, account, *args):
        self.servers.append(AppServer(self.root / account, *args))
        return self.servers[-1]

    def switched(self, binary, first="A"):
        """harness-switch with both accounts, of which `first` ranks first. It takes every other provider from an account, so its Codex gets ours last."""
        codex = self.root / "codex"
        codex.write_text('#!/bin/sh\nexec codex "$@" -c model_provider=stub\n')
        codex.chmod(0o755)
        homes = json.dumps([str(self.root / name) for name in sorted("AB", key=lambda name: name != first)])
        config = self.root / "harness-switch.toml"
        config.write_text(f'[codex]\nbinary = "{codex}"\nhomes = {homes}\nstrategy = "fill-first"\n')
        folders = {f"HARNESS_SWITCH_{name}_DIR": str(self.root / name.lower()) for name in ("DATA", "STATE")}
        program = (str(pathlib.Path(binary).resolve()), "codex")
        self.servers.append(AppServer(self.root / "A", program=program, HARNESS_SWITCH_CONFIG=str(config), **folders))
        return self.servers[-1]

    def opening(self):
        """What a host such as T3 Code opens a chat with: MCP servers of its own, which only the app server knows."""
        server = self.root / "server.py"
        server.write_text(MCP_SERVER)
        return {"mcp_servers.host": {"command": sys.executable, "args": ["-I", str(server)]}}

    def last_request(self, account):
        return [body for name, body in self.model.requests if name == account][-1]

    def last_settings(self, chat):
        """What Codex wrote down about the settings of the chat's last turn."""
        file = next((self.root / "sessions").rglob(f"*{chat}*.jsonl"))
        lines = [json.loads(line) for line in file.read_text().splitlines()]
        settings = [line["payload"] for line in lines if line["type"] == "turn_context"][-1]
        # Codex can list the same right of the working folder twice.
        profile = settings.get("permission_profile") or {}
        for files in (profile.get("file_system"), settings.get("file_system_sandbox_policy")):
            if files and "entries" in files:
                files["entries"] = sorted({json.dumps(entry, sort_keys=True) for entry in files["entries"]})
        return {name: value for name, value in settings.items() if name not in ("turn_id", "root_turn_id")}

    def close(self):
        self.model.release.set()
        for server in self.servers:
            server.stop()
        self.model.shutdown()


def two_chats(world, facts):
    """One chat hits the limit while the other's turn runs, and then both homes write the limited chat."""
    old = world.server("A")
    chat, other = (old.must("thread/start", cwd=str(world.root))["thread"]["id"] for _ in range(2))
    old.turn(chat, "one")
    other_turn = old.start_turn(other, "wait")
    world.model.limited.add("A")
    lines = old.turn(chat, "two")
    errors = [line["params"] for line in lines if line.get("method") == "error"]
    limit = [error for error in errors if error["error"].get("codexErrorInfo") == "usageLimitExceeded"]
    facts["limit_error_names_its_thread"] = [error["threadId"] for error in limit] == [chat]
    facts["limit_leaves_the_other_turn_running"] = old.end_of(other_turn, 2) is None

    twin = world.server("A")
    refusal = twin.ask("thread/resume", threadId=chat).get("error")
    print(json.dumps({"note": "second app server on the same home", "error": refusal}))
    facts["same_home_refuses_a_second_writer"] = refusal is not None

    new = world.server("B")
    facts["other_home_refuses_a_second_writer"] = "error" in new.ask("thread/resume", threadId=chat)
    new.turn(chat, "three")
    world.model.limited.clear()
    old.turn(chat, "four")
    files = [path.read_text() for path in (world.root / "sessions").rglob(f"*{chat}*.jsonl")]
    facts["both_homes_wrote_one_session_file"] = len(files) == 1 and "ok from B" in files[0] and "four" in files[0]
    facts["old_copy_sees_what_the_new_one_wrote"] = "three" in texts(world.last_request("A"), "user")

    world.model.release.set()
    old.end_of(other_turn)
    ended = [line["params"]["turn"]["status"] for line in old.seen if ends(line, other_turn)]
    facts["other_turn_ends_once_and_completed"] = ended == ["completed"]


def clean_move(world, facts):
    """The old account's app server closes the chat before the new account's opens it."""
    slow = world.server("A")
    chat = slow.must("thread/start", cwd=str(world.root))["thread"]["id"]
    slow.turn(chat, "one")
    facts["closed_within_5s_of_unsubscribe_by_default"] = slow.closes(chat, 5)
    slow.stop()

    old = world.server("A", *NO_DELAY)
    tool = {"type": "function", "name": "stub_tool", "description": "d",
            "inputSchema": {"type": "object", "properties": {}}}
    chat = old.must("thread/start", cwd=str(world.root), developerInstructions="stub rule",
                    dynamicTools=[tool])["thread"]["id"]
    old.turn(chat, "one")
    old.must("thread/name/set", threadId=chat, name="stub name")
    old.must("thread/goal/set", threadId=chat, objective="stub goal", status="paused")
    world.model.limited.add("A")
    old.turn(chat, "two")
    facts["closed_within_5s_with_no_unload_delay"] = old.closes(chat, 5)

    new = world.server("B", *NO_DELAY)
    resumed = new.must("thread/resume", threadId=chat)["thread"]
    new.turn(chat, "three")
    request = world.last_request("B")
    users = [text for text in texts(request, "user") if text in ("one", "two", "three")]
    facts["history_after_a_clean_move"] = users == ["one", "two", "three"]
    facts["developer_instructions_after_a_clean_move"] = "stub rule" in json.dumps(request)
    facts["dynamic_tool_after_a_clean_move"] = "stub_tool" in json.dumps(request.get("tools", []))
    facts["name_after_a_clean_move"] = resumed.get("name") == "stub name"
    facts["goal_after_a_clean_move"] = new.must("thread/goal/get", threadId=chat).get("goal") is not None


def paginated_move(world, facts):
    """The same move for a chat whose history Codex also keeps in a database, which is each home's own."""
    old = world.server("A", *NO_DELAY)
    chat = old.must("thread/start", cwd=str(world.root), historyMode="paginated")["thread"]["id"]
    old.turn(chat, "one")
    closed = old.closes(chat, 5)
    new = world.server("B", *NO_DELAY)
    resumed = new.ask("thread/resume", threadId=chat)
    if "error" in resumed:
        print(json.dumps({"note": "paginated chat on the other home", "error": resumed["error"]}))
        facts["paginated_history_after_a_clean_move"] = False
        return
    new.turn(chat, "two")
    users = [text for text in texts(world.last_request("B"), "user") if text in ("one", "two")]
    facts["paginated_history_after_a_clean_move"] = closed and users == ["one", "two"]


def background_command(world, facts):
    """A chat whose turn has ended can still have a command of its own running."""
    note = world.root / "alive"
    world.model.background = f"while sleep 0.2; do date +%s%N > {note}; done"
    old = world.server("A", *NO_DELAY)
    chat = old.must("thread/start", cwd=str(world.root))["thread"]["id"]

    def alive():
        before = note.read_text() if note.exists() else None
        time.sleep(1)
        return before is not None and note.read_text() != before

    old.turn(chat, "background")
    facts["background_command_outlives_its_turn"] = alive()
    facts["closed_within_5s_with_a_background_command"] = old.closes(chat, 5)
    facts["background_command_outlives_the_close"] = alive()


def status_of(line):
    return line and line["params"]["turn"]["status"]


def drain(world, facts):
    """What Codex shows of its work, and what it does when its input ends."""
    root = str(world.root)
    old = world.server("A")
    chat, other, third = (old.must("thread/start", cwd=root)["thread"]["id"] for _ in range(3))
    old.turn(chat, "one")
    answering = old.start_turn(other, "wait")
    calling = old.start_turn(third, command("sleep 2", 5000))
    print(json.dumps({"note": "a chat right after the answer to its turn/start", "status": old.status(third)}))
    time.sleep(0.7)
    facts["a_running_turn_shows_as_active"] = old.status(other) == "active"
    world.model.limited.add("A")
    old.turn(chat, "two")
    facts["a_chat_at_the_limit_shows_as"] = old.status(chat)
    facts["turn_in_a_tool_call_at_the_limit"] = status_of(old.end_of(calling))
    world.model.release.set()
    facts["turn_in_a_model_answer_at_the_limit"] = status_of(old.end_of(answering))
    world.model.limited.clear()

    old.turn(chat, command("sleep 2"))
    facts["a_command_after_its_turn_is_listed"] = len(old.commands(chat)) == 1 and old.status(chat) == "idle"
    time.sleep(2.5)
    facts["the_list_is_empty_once_the_command_ends"] = old.commands(chat) == []
    asking = old.must("thread/start", cwd=root, approvalPolicy="untrusted")["thread"]["id"]
    old.start_turn(asking, command("touch x"))
    question = old.until(lambda line: "id" in line and "method" in line)
    facts["a_pending_approval_shows_as_active"] = old.status(asking) == "active"
    old.send({"id": question["id"], "result": {"decision": "accept"}})
    old.until(lambda line: line.get("method") == "turn/completed")

    # "& echo started" could exit before setsid ran. Wait for the detached
    # child itself, then ask that same child to answer after server exit.
    (world.root / "detach.py").write_text("""
import socket, subprocess, sys
if len(sys.argv) == 1:
    subprocess.Popen([sys.executable, "-I", __file__, "child"], start_new_session=True,
                     stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
else:
    with socket.socket(socket.AF_UNIX) as child:
        child.settimeout(60)
        child.connect("detached.sock")
        if child.recv(1) == b"?":
            child.sendall(b"!")
""")
    with socket.socket(socket.AF_UNIX) as listener:
        listener.settimeout(WAIT)
        listener.bind(str(world.root / "detached.sock"))
        listener.listen(1)
        old.turn(chat, command("python3 -I detach.py"))
        connection, _ = listener.accept()
    with connection:
        connection.settimeout(WAIT)
        old.send({"id": "last", "method": "turn/start",
                  "params": {"threadId": chat, "input": [{"type": "text", "text": "last"}]}})
        began = time.monotonic()
        old.child.stdin.close()
        facts["exit_code_once_stdin_ends"] = old.child.wait(20)
        facts["seconds_until_the_exit_are_below_1"] = time.monotonic() - began < 1
        old.reader.join(WAIT)
        if old.reader.is_alive():
            raise RuntimeError("app-server stdout did not close")
        rest = [old.lines.get() for _ in range(old.lines.qsize())]
        facts["a_request_right_before_stdin_ends_is_answered"] = any(line.get("id") == "last" for line in rest)
        time.sleep(0.5)
        try:
            connection.sendall(b"?")
            facts["a_detached_process_outlives_the_exit"] = connection.recv(1) == b"!"
        except (ConnectionError, TimeoutError):
            facts["a_detached_process_outlives_the_exit"] = False


def reopen(world, facts):
    """What a resume by another process brings back, and what has to be set again."""
    (world.root / "w").mkdir()
    old = world.server("A")
    config = world.opening()
    chat = old.must("thread/start", cwd=str(world.root), config=config)["thread"]["id"]
    policy = {"type": "workspaceWrite", "networkAccess": True, "writableRoots": [str(world.root / "w")],
              "excludeTmpdirEnvVar": True, "excludeSlashTmp": False}
    old.turn(chat, "one", sandboxPolicy=policy, model="m-turn", effort="high", approvalPolicy="on-request",
             cwd=str(world.root / "w"))
    old.turn(chat, "call multi_agent_v1/spawn_agent " + json.dumps({"message": "child"}))
    time.sleep(1)
    child = next(loaded for loaded in old.must("thread/loaded/list")["data"] if loaded != chat)
    empty = old.must("thread/start", cwd=str(world.root))["thread"]["id"]
    before, settings = old.live(chat), world.last_settings(chat)
    old.stop()

    new = world.server("B")
    now = new.live(chat, config=config)
    facts["sandbox_after_a_resume"] = now.pop("sandbox") == before["sandbox"]
    facts["other_settings_after_a_resume"] = now == {name: before[name] for name in before if name != "sandbox"}
    new.must("thread/settings/update", threadId=chat, sandboxPolicy=before["sandbox"])
    facts["sandbox_after_a_settings_update"] = new.live(chat) == before
    new.turn(chat, "two")
    now = world.last_settings(chat)
    changed = {name: [settings.get(name), now.get(name)] for name in settings | now if settings.get(name) != now.get(name)}
    print(json.dumps({"note": "settings of the next turn that are not as before", "changed": changed}))
    facts["the_next_turn_runs_with_the_same_settings"] = not changed
    has_tool = lambda account: "host_tool" in json.dumps(world.last_request(account).get("tools", []))
    facts["host_mcp_server_after_a_resume_with_its_config"] = has_tool("B")
    facts["a_subagent_opens_again"] = "error" not in new.ask("thread/resume", threadId=child)
    facts["a_chat_without_a_turn_opens_again"] = "error" not in new.ask("thread/resume", threadId=empty)
    new.stop()
    again = world.server("A")
    again.live(chat)
    again.turn(chat, "three")
    facts["host_mcp_server_after_a_resume"] = has_tool("A")


def v2_subagent(world, facts):
    """What opens a multi-agent v2 subagent on an account that ran before, but never had it."""
    world.server("B").stop()
    old = world.server("A")
    chat = old.must("thread/start", cwd=str(world.root), model="gpt-6.3-astra")["thread"]["id"]
    old.turn(chat, "one")
    old.turn(chat, "call collaboration/spawn_agent " + json.dumps({"message": "child", "task_name": "child"}))
    time.sleep(1)
    child = next(loaded for loaded in old.must("thread/loaded/list")["data"] if loaded != chat)
    old.stop()

    opens = lambda server, thread: "error" not in server.ask("thread/resume", threadId=thread, excludeTurns=True)
    new = world.server("B")
    new.live(chat)
    facts["a_v2_subagent_opens_under_its_open_parent"] = opens(new, child)
    new.stop()
    new = world.server("B")
    new.must("thread/read", threadId=child, includeTurns=False)
    facts["a_v2_subagent_opens_before_its_parent"] = opens(new, child)
    new.live(chat)
    policy = {"type": "readOnly", "networkAccess": False}
    new.must("thread/settings/update", threadId=chat, sandboxPolicy=policy)
    facts["a_v2_subagent_opens_once_its_file_was_read"] = opens(new, child)
    facts["a_v2_subagent_opens_with_the_sandbox_its_parent_has_then"] = new.live(child)["sandbox"] == policy
    update = new.ask("thread/settings/update", threadId=child, sandboxPolicy={"type": "dangerFullAccess"})
    facts["a_v2_subagent_takes_a_setting"] = "error" not in update


def moved_by_us(world, facts, binary):
    """The whole move by harness-switch: a chat at the limit, a running turn, a background command and a subagent."""
    (world.root / "w").mkdir()
    done = world.root / "done"
    host = world.switched(binary)
    start = lambda **opening: host.must("thread/start", cwd=str(world.root), **opening)["thread"]["id"]
    chat = start(config=world.opening())
    policy = {"type": "workspaceWrite", "networkAccess": False, "writableRoots": [str(world.root / "w")],
              "excludeTmpdirEnvVar": False, "excludeSlashTmp": False}
    host.turn(chat, "call multi_agent_v1/spawn_agent " + json.dumps({"message": "child"}))
    host.turn(chat, "one", sandboxPolicy=policy, effort="high")
    host.must("thread/name/set", threadId=chat, name="stub name")
    settings = world.last_settings(chat)
    busy, builder = start(), start()
    host.turn(builder, command(f"sleep 4; echo built > {done}"))
    running = host.start_turn(busy, "wait")
    world.model.limited.add("A")
    limited = host.start_turn(chat, "two")
    of_chat = lambda line: line.get("method") == "error" or ends(line, limited)
    facts["us_nothing_of_the_limit_while_another_chat_works"] = host.until(of_chat, 1.5) is None
    world.model.release.set()

    # Requests all through the drain and the change of processes.
    from_line, sent = len(host.seen), 0
    while not any(ends(line, limited) for line in host.seen[from_line:]) and sent < WAIT * 50:
        host.send({"id": f"all along {sent}", "method": "account/read", "params": {}})
        sent += 1
        host.until(lambda line: ends(line, limited), 0.02)
    facts["us_background_command_finishes"] = done.exists() and done.read_text() == "built\n"
    ended = [line for line in host.seen if ends(line, running)]
    facts["us_running_turn"] = status_of(ended[0]) if len(ended) == 1 else f"{len(ended)} ends"
    texts_of_limit = [line["params"]["error"]["message"] for line in host.seen if line.get("method") == "error"]
    texts_of_limit += [line["params"]["turn"]["error"]["message"] for line in host.seen if ends(line, limited)]
    print(json.dumps({"note": "the limit as the host gets it", "error": texts_of_limit}))
    soon = [time.strftime("%I:%M %p", time.localtime(time.time() + after)).lstrip("0") for after in range(-60, 70, 5)]
    now = [any(text.endswith(f"try again at {at}.") for at in soon) for text in texts_of_limit]
    facts["us_limit_says_now_in_both_places"] = len(now) == 2 and all(now)

    before = len(world.model.requests)
    host.turn(chat, "Continue where you left off.")
    after = world.model.requests[before:]
    facts["us_continue_runs_on"] = after[-1][0]
    facts["us_requests_on_the_limited_account_after_the_move"] = sum(account == "A" for account, _ in after)
    said = [text for text in texts(after[-1][1], "user") if text in ("one", "two", "Continue where you left off.")]
    facts["us_history"] = said == ["one", "two", "Continue where you left off."]
    facts["us_host_mcp_server"] = "host_tool" in json.dumps(after[-1][1].get("tools", []))
    facts["us_same_settings"] = world.last_settings(chat) == settings
    named = host.must("thread/read", threadId=chat, includeTurns=False)["thread"]["name"]
    facts["us_name"] = named == "stub name"
    wanted = [f"all along {at}" for at in range(sent)]
    at_once = {line.get("id") for line in host.seen}
    late, began = set(wanted) - at_once, time.monotonic()
    host.until(lambda line: late.discard(line.get("id")) or not late, 15 if late else 0)
    print(json.dumps({"note": f"{len(set(wanted) - at_once)} answers came late", "seconds": time.monotonic() - began}))
    answers = [line["id"] for line in host.seen if str(line.get("id")).startswith("all along")]
    odd = {"missing": sorted(set(wanted) - set(answers)), "twice": sorted({at for at in answers if answers.count(at) > 1}),
           "in order": answers == wanted}
    print(json.dumps({"note": f"answers to the {sent} requests on the way", "answers": odd}))
    facts["us_every_request_answered_once"] = sorted(answers) == sorted(wanted)
    log = (world.root / "state" / "codex.log").read_text()
    print(json.dumps({"note": "harness-switch's log", "log": log.splitlines()}))


def homes_by_us(world, facts, binary):
    """Chats of both accounts after a restart of the app server, which each time starts on the other account than the chat's."""
    def chat_on(account):
        host = world.switched(binary, account)
        chat = host.must("thread/start", cwd=str(world.root))["thread"]["id"]
        host.turn(chat, "one")
        host.stop()
        return chat

    def run_on(first, chats):
        """The accounts that serve `chats`, opened in this order by an app server that starts on `first`."""
        host = world.switched(binary, first)
        for chat in chats:
            began = time.monotonic()
            host.must("thread/resume", threadId=chat, excludeTurns=True)
            print(json.dumps({"note": "seconds for the resume", "seconds": round(time.monotonic() - began, 2)}))
        for chat in chats:
            host.turn(chat, "two")
        host.stop()
        return [account for account, _ in world.model.requests[-len(chats):]]

    a, b = chat_on("A"), chat_on("B")
    facts["us_after_a_restart_a_chat_runs_on_its_own_account"] = [
        *run_on("B", [a]), *run_on("A", [b]), *run_on("B", [a])]
    a2, b2 = chat_on("A"), chat_on("B")
    facts["us_after_a_restart_both_chats_run_on_the_first_ones"] = {
        "A first": run_on("B", [a, b]), "B first": run_on("A", [b2, a2])}
    print(json.dumps({"note": "harness-switch's log", "log": (world.root / "state" / "codex.log").read_text().splitlines()}))


def main():
    version = subprocess.run(["codex", "--version"], capture_output=True, text=True, check=True).stdout.strip()
    print(json.dumps({"codex": version}))
    facts, expected = {}, dict(EXPECTED)
    scenes = [two_chats, clean_move, paginated_move, background_command, drain, reopen, v2_subagent]
    if sys.argv[1:]:
        expected |= EXPECTED_OF_US
        scenes.append(lambda world, facts: moved_by_us(world, facts, sys.argv[1]))
        scenes.append(lambda world, facts: homes_by_us(world, facts, sys.argv[1]))

    def play(scene):
        root = pathlib.Path(tempfile.mkdtemp(prefix="codex-handoff-"))
        world = World(root / "w")
        try:
            scene(world, facts)
        finally:
            world.close()
            shutil.rmtree(root, ignore_errors=True)

    with concurrent.futures.ThreadPoolExecutor() as pool:
        plays = [pool.submit(play, scene) for scene in scenes]
    for name in expected:
        print(json.dumps({name: facts.get(name), "expected": expected[name]}))
    for played in plays:
        played.result()
    return int(facts != expected)


if __name__ == "__main__":
    sys.exit(main())
