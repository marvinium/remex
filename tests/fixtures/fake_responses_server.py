import json
import os
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

first_body_path = sys.argv[1]

MODELS = {
    "object": "list",
    "data": [{"id": "m", "object": "model", "owned_by": "fixture", "context_window": 131072}],
}

_count_lock = threading.Lock()
_count = 0


def next_number():
    global _count
    with _count_lock:
        _count += 1
        return _count


def message(number, status, content):
    return {
        "type": "message",
        "id": f"msg_{number}",
        "role": "assistant",
        "status": status,
        "content": content,
    }


def reply_events(number):
    text = "ok\nOUTCOME done"
    done = message(number, "completed", [{"type": "output_text", "text": text, "annotations": []}])
    events = [
        {
            "type": "response.output_item.added",
            "output_index": 0,
            "item": message(number, "in_progress", []),
        },
        {
            "type": "response.output_text.delta",
            "item_id": f"msg_{number}",
            "output_index": 0,
            "content_index": 0,
            "delta": text,
        },
        {"type": "response.output_item.done", "output_index": 0, "item": done},
        {
            "type": "response.completed",
            "response": {
                "id": f"resp_{number}",
                "object": "response",
                "created_at": 0,
                "status": "completed",
                "model": "m",
                "output": [done],
                "tools": [],
                "usage": None,
            },
        },
    ]
    for at, event in enumerate(events):
        event["sequence_number"] = at + 1
    return "".join(f"data: {json.dumps(event)}\n\n" for event in events).encode()


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def _send(self, content_type, body):
        self.send_response(200)
        self.send_header("content-type", content_type)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path.endswith("/models"):
            self._send("application/json", json.dumps(MODELS).encode())
        else:
            self.send_error(404)

    def do_POST(self):
        length = int(self.headers.get("content-length", "0"))
        body = self.rfile.read(length)
        if not self.path.endswith("/responses"):
            self.send_error(404)
            return
        number = next_number()
        if number == 1:
            partial = first_body_path + ".partial"
            with open(partial, "wb") as handle:
                handle.write(body)
            os.replace(partial, first_body_path)
        self._send("text/event-stream", reply_events(number))


server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
print(server.server_address[1], flush=True)
server.serve_forever()
