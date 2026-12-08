"""Spike #22: does the official OpenAI Python SDK carry our sandbox tool-call item?

Runs every operation against the stub (never a real API) for one item shape and prints one JSON line per
operation: {"sdk", "shape", "op", "verdict", "detail"}. Verdicts:
  works      the call succeeds and every field of the sandbox item is readable
  loses data the call succeeds but the sandbox item (or a field of it) is gone or changed
  breaks     the call raises

Usage: python check.py <stub base url, e.g. http://127.0.0.1:8787> <ext|mcp>
"""

import json
import sys
import traceback
import urllib.request
import warnings

import openai
from openai import OpenAI

BASE, SHAPE = sys.argv[1], sys.argv[2]
client = OpenAI(base_url=f"{BASE}/{SHAPE}/v1", api_key="stub-not-a-key", max_retries=0, timeout=10)

EXT = SHAPE.startswith("ext")
TYPE = "sandcrab:tool_call" if EXT else "mcp_call"
# Events the caller must see: the extension event where the stub sends one, the SDK-known mcp events.
EXPECT = (["sandcrab:tool_call.output.delta"] if SHAPE in ("ext", "mcpx") else []) + (
    ["response.mcp_call.completed"] if not EXT else []
)
OUTPUT = "README.md\nsrc\n"
ARGS = json.dumps({"command": "ls"}, separators=(",", ":"))
WEATHER = {
    "type": "function",
    "name": "get_weather",
    "description": "Weather of a city.",
    "parameters": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]},
    "strict": True,
}


class Lost(Exception):
    """The call worked but data of the sandbox item did not survive."""


def field(item, name):
    if isinstance(item, dict):
        return item.get(name)
    value = getattr(item, name, None)
    if value is None and getattr(item, "model_extra", None):
        value = item.model_extra.get(name)
    return value


def check_item(item, where):
    """Every field the caller needs to show the sandbox call must be readable."""
    want = {"type": TYPE, "name": "bash", "arguments": ARGS, "output": OUTPUT, "exit_code": 0}
    if not EXT:
        want["server_label"] = "sandcrab"
    got = {k: field(item, k) for k in want}
    if got != want:
        raise Lost(f"{where}: {type(item).__name__} {got!r}")
    return type(item).__name__


def sandbox_of(output):
    found = [i for i in output if field(i, "type") == TYPE]
    if not found:
        raise Lost(f"no {TYPE} item in output (types: {[field(i, 'type') for i in output]})")
    return found[0]


def stub_log():
    with urllib.request.urlopen(f"{BASE}/_log") as r:
        return json.load(r)


def op_create():
    r = client.responses.create(model="sandcrab-agent", input="list files")
    cls = check_item(sandbox_of(r.output), "create")
    if r.output_text != "Listed 2 files.":
        raise Lost(f"output_text {r.output_text!r}")
    return f"item parsed as {cls}; output_text ok"


def op_stream():
    types, final = [], None
    for event in client.responses.create(model="sandcrab-agent", input="list files", stream=True):
        types.append(event.type)
        if event.type == "response.completed":
            final = event.response
    missing = [e for e in EXPECT if e not in types]
    if missing:
        raise Lost(f"events {missing} not delivered; got {types}")
    cls = check_item(sandbox_of(final.output), "response.completed")
    return f"{len(types)} events incl. {EXPECT or 'core events only'}; final item {cls}"


def op_stream_helper():
    types, deltas = [], []
    with client.responses.stream(model="sandcrab-agent", input="list files") as stream:
        for event in stream:
            types.append(event.type)
            if event.type == "response.output_text.delta":
                deltas.append(event.delta)
        final = stream.get_final_response()
    cls = check_item(sandbox_of(final.output), "get_final_response")
    if "".join(deltas) != "Listed 2 files." or final.output_text != "Listed 2 files.":
        raise Lost(f"text {''.join(deltas)!r} / {final.output_text!r}")
    missing = [e for e in EXPECT if e not in types]
    if missing:
        raise Lost(f"final item {cls} ok but helper did not pass on {missing}")
    return f"final item {cls}; text deltas ok; {EXPECT or 'core events only'} passed on"


def op_retrieve():
    created = client.responses.create(model="sandcrab-agent", input="list files")
    r = client.responses.retrieve(created.id)
    cls = check_item(sandbox_of(r.output), "retrieve")
    return f"item {cls}"


def op_retrieve_resume():
    created = client.responses.create(model="sandcrab-agent", input="list files")
    final = None
    # Resume after the sandbox item was announced (sequence 2 = its output_item.added).
    with client.responses.stream(response_id=created.id, starting_after=2) as stream:
        for _ in stream:
            pass
        final = stream.get_final_response()
    cls = check_item(sandbox_of(final.output), "resumed get_final_response")
    return f"resumed after seq 2; final item {cls}"


def op_cancel():
    queued = client.responses.create(model="sandcrab-agent", input="list files", background=True)
    r = client.responses.cancel(queued.id)
    if r.status != "cancelled":
        raise Lost(f"status {r.status}")
    cls = check_item(sandbox_of(r.output), "cancel")
    return f"status cancelled; item {cls} kept"


def first_call(output):
    calls = [i for i in output if field(i, "type") == "function_call"]
    if not calls:
        raise Lost("no function_call in output")
    return calls[0]


def op_roundtrip_previous():
    r1 = client.responses.create(model="sandcrab-agent", input="weather?", tools=[WEATHER])
    check_item(sandbox_of(r1.output), "turn 1")
    call = first_call(r1.output)
    r2 = client.responses.create(
        model="sandcrab-agent",
        previous_response_id=r1.id,
        tools=[WEATHER],
        input=[{"type": "function_call_output", "call_id": call.call_id, "output": '{"sky":"sunny"}'}],
    )
    if r2.output_text != "It is sunny in Lisbon.":
        raise Lost(f"turn 2 text {r2.output_text!r}")
    return "previous_response_id + function_call_output; sandbox item only shown, never sent back"


def op_roundtrip_history():
    history = [{"role": "user", "content": "weather?"}]
    r1 = client.responses.create(model="sandcrab-agent", input=history, tools=[WEATHER])
    call = first_call(r1.output)
    # The documented Python pattern: append the response's output items to the next input as they are.
    history = history + list(r1.output) + [
        {"type": "function_call_output", "call_id": call.call_id, "output": '{"sky":"sunny"}'}
    ]
    r2 = client.responses.create(model="sandcrab-agent", input=history, tools=[WEATHER])
    if r2.output_text != "It is sunny in Lisbon.":
        raise Lost(f"turn 2 text {r2.output_text!r}")
    sent = stub_log()[-1]["body"]["input"]
    echoed = [i for i in sent if i.get("type") == TYPE]
    if not echoed:
        raise Lost(f"sandbox item not sent back; sent types {[i.get('type') for i in sent]}")
    check_item(echoed[0], "sent back")
    added = sorted(k for k, v in echoed[0].items() if v is None and k in ("content", "role", "phase"))
    note = f"; SDK added null {added} to it" if added else ""
    return f"output items appended to input; {TYPE} sent back with all its fields{note}"


OPS = [
    ("create", op_create),
    ("stream (raw events)", op_stream),
    ("stream helper", op_stream_helper),
    ("retrieve", op_retrieve),
    ("retrieve + stream resume", op_retrieve_resume),
    ("cancel (background)", op_cancel),
    ("function call: previous_response_id", op_roundtrip_previous),
    ("function call: explicit history", op_roundtrip_history),
]

for name, fn in OPS:
    caught = []
    try:
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            verdict, detail = "works", fn()
        if caught:
            detail += f"; {len(caught)} warning(s): {str(caught[0].message).splitlines()[0]}"
    except Lost as e:
        verdict, detail = "loses data", str(e)
    except Exception as e:  # noqa: BLE001 - the spike records what any SDK error looks like
        tb = traceback.extract_tb(e.__traceback__)[-1]
        verdict, detail = "breaks", f"{type(e).__name__}: {e} (at {tb.filename.split('site-packages/')[-1]}:{tb.lineno})"
    print(json.dumps({"sdk": f"python openai {openai.__version__}", "shape": TYPE, "variant": SHAPE, "op": name, "verdict": verdict, "detail": detail}))
