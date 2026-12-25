#!/usr/bin/env python3
"""Shows what the real Codex does when one chat of a running `codex app-server` moves to another account's app server.

Uses two stub accounts: two empty Codex homes that share one `sessions` folder, as `harness-switch account add` sets them
up, on a model server in this process. It needs no sign-in. Run it without a network, so nothing can reach a vendor:

    unshare -rn bash -c 'ip link set lo up && python3 -I scripts/codex-handoff-probe.py'

Prints one JSON line per fact and exits 1 when one is not as `EXPECTED` says.
"""

import http.server
import json
import os
import pathlib
import queue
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
}
WAIT = 30
NO_DELAY = ("-c", "thread_unload_delay_secs=0")


class Model(http.server.ThreadingHTTPServer):
    """Answers for the account the request names. An account in `limited` is out. A `wait` prompt is held till `release`."""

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

    def reply(self, status, body, kind="application/json"):
        self.send_response(status)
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
            error = {"type": "usage_limit_reached", "message": "limit", "plan_type": "plus",
                     "resets_at": int(time.time()) + 5 * 86400}
            return self.reply(429, json.dumps({"error": error}).encode())
        ran = any(item.get("type") == "function_call_output" for item in body.get("input", []))
        if prompt[0] == "background" and not ran:
            arguments = json.dumps({"cmd": model.background, "yield_time_ms": 250})
            item = {"type": "function_call", "id": "fc", "call_id": "call", "name": "exec_command",
                    "arguments": arguments}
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


def texts(body, role):
    items = [item for item in body.get("input", []) if item.get("role") == role]
    return [part.get("text", "") for item in items for part in item.get("content", [])]


class AppServer:
    def __init__(self, home, *args):
        env = {"PATH": os.environ["PATH"], "HOME": str(home.parent), "CODEX_HOME": str(home)}
        self.log = open(home / "stderr.log", "ab")
        self.child = subprocess.Popen(["codex", *args, "app-server"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                      stderr=self.log, env=env, text=True, bufsize=1)
        self.lines, self.seen, self.last_id = queue.Queue(), [], 0
        threading.Thread(target=self.read, daemon=True).start()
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

    def start_turn(self, thread, text):
        return self.must("turn/start", threadId=thread, input=[{"type": "text", "text": text}])["turn"]["id"]

    def turn(self, thread, text):
        from_line = len(self.seen)
        turn = self.start_turn(thread, text)
        ended = lambda line: line.get("method") == "turn/completed" and line["params"]["turn"]["id"] == turn
        if self.until(ended) is None:
            raise SystemExit(f"the turn {text!r} did not end: {self.seen[-5:]}")
        return self.seen[from_line:]

    def closes(self, thread, wait):
        """Whether the thread is unloaded within `wait` seconds of the last subscriber leaving it."""
        self.must("thread/unsubscribe", threadId=thread)
        closed = lambda line: line.get("method") == "thread/closed" and line["params"]["threadId"] == thread
        return self.until(closed, wait) is not None

    def stop(self):
        self.child.stdin.close()
        try:
            self.child.wait(10)
        except subprocess.TimeoutExpired:
            self.child.kill()
            self.child.wait()
        self.log.close()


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

    def last_request(self, account):
        return [body for name, body in self.model.requests if name == account][-1]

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
    ended = lambda line: line.get("method") == "turn/completed" and line["params"]["turn"]["id"] == other_turn
    facts["limit_leaves_the_other_turn_running"] = old.until(ended, 2) is None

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
    old.until(ended)
    ends = [line["params"]["turn"]["status"] for line in old.seen if ended(line)]
    facts["other_turn_ends_once_and_completed"] = ends == ["completed"]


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


def main():
    version = subprocess.run(["codex", "--version"], capture_output=True, text=True, check=True).stdout.strip()
    print(json.dumps({"codex": version}))
    facts = {}
    for scene in (two_chats, clean_move, paginated_move, background_command):
        root = pathlib.Path(tempfile.mkdtemp(prefix="codex-handoff-"))
        world = World(root / "w")
        try:
            scene(world, facts)
        finally:
            world.close()
            shutil.rmtree(root, ignore_errors=True)
    for name, value in facts.items():
        print(json.dumps({name: value, "expected": EXPECTED[name]}))
    return int(facts != EXPECTED)


if __name__ == "__main__":
    sys.exit(main())
