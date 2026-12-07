#!/usr/bin/env python3
"""Shows an ITF trace of leader_lock.qnt as a timeline or a Mermaid diagram.

The script finds the events from the changes between two states. With a
trace of `quint run --mbt`, it also uses the names of the actions.

    python3 trace_view.py trace.itf.json            # text timeline
    python3 trace_view.py --mermaid trace.itf.json  # Mermaid sequence diagram
    python3 trace_view.py --html out.html manifest.json  # HTML report
"""

import argparse
import json
import os
import sys

PG = "PG"
NONE = -1


def decode(v):
    """Converts ITF values to Python values."""
    if isinstance(v, list):
        return [decode(x) for x in v]
    if not isinstance(v, dict):
        return v
    if "#bigint" in v:
        return int(v["#bigint"])
    if "#map" in v:
        return {decode(k): decode(x) for k, x in v["#map"]}
    if "#set" in v:
        return [decode(x) for x in v["#set"]]
    if "#tup" in v:
        return tuple(decode(x) for x in v["#tup"])
    return {k: decode(x) for k, x in v.items()}


def tag(v):
    return v["tag"] if isinstance(v, dict) and "tag" in v else None


def val(v):
    return v.get("value") if isinstance(v, dict) else None


def load(path):
    trace = json.load(open(path))
    states = []
    for raw in trace["states"]:
        s = {}
        for key, v in raw.items():
            if key == "#meta":
                continue
            s[key.split("::")[-1]] = decode(v)
        states.append(s)
    return states


def leaders(s):
    return sorted(i for i, c in s["clients"].items() if s["now"] < c["leaderUntil"])


def op_text(wire):
    return {"Ping": "Ping (SELECT 1)", "TryLock": "TryLock"}[tag(val(wire))]


def reply_text(reply):
    t = tag(reply)
    if t == "Locked":
        return "Locked(true): lock taken" if val(reply) else "Locked(false)"
    return {"PingOk": "PingOk", "Failed": "Failed: session closed"}[t]


def events(prev, cur, idle):
    """Returns (actor, target, text) tuples. target is None for a note."""
    out = []
    action = cur.get("actionTaken")
    ps, cs = prev["server"]["sessions"], cur["server"]["sessions"]

    if cur["now"] != prev["now"]:
        out.append(("time", None, f"t = {cur['now']}"))
        for i, c in prev["clients"].items():
            until = c["leaderUntil"]
            if prev["now"] < until <= cur["now"] and cur["clients"][i]["leaderUntil"] == until:
                out.append((i, None, f"lease ends at t = {until}"))

    # sessions: replies, lost messages, closes
    closes = []
    for sid, x in cs.items():
        old = ps.get(sid)
        owner = x["owner"]
        if old is not None and tag(old["wire"]) == "ToServer" and tag(x["wire"]) == "ToClient":
            out.append((PG, owner, f"s{sid}: {reply_text(val(x['wire']))}"))
        if old is not None and old["wire"] != x["wire"] and tag(x["wire"]) == "Quiet":
            receiver = prev["clients"][owner]["task"]
            got = tag(receiver) == "Awaiting" and tag(cur["clients"][owner]["task"]) != "Awaiting"
            if not got and tag(old["wire"]) in ("ToServer", "ToClient"):
                out.append(("net", None, f"the message on s{sid} is lost"))
        if old is not None and not old["clientClosed"] and x["clientClosed"]:
            closes.append((owner, PG, f"closes the connection of s{sid}"))
        if old is not None and tag(old["state"]) != "Closed" and tag(x["state"]) == "Closed":
            if action == "serverKillsSession":
                why = "Postgres ends the session on its own"
            elif x["clientClosed"]:
                why = "the client is gone, Postgres ends the session"
            elif cur["now"] >= x["idleSince"] + idle:
                why = "idle_session_timeout ends the session"
            else:
                why = "Postgres ends the session on its own"
            out.append((PG, None, f"s{sid}: {why}"))

    po, co = prev["server"]["lockOwner"], cur["server"]["lockOwner"]
    if po != co:
        if co == NONE:
            out.append((PG, None, f"the lock is free (was s{po})"))
        else:
            out.append((PG, None, f"the lock goes to s{co} of {cs[co]['owner']}"))

    for i, c in cur["clients"].items():
        p = prev["clients"][i]
        pt, ct = tag(p["task"]), tag(c["task"])
        if ct == "Awaiting" and pt != "Awaiting":
            sid = val(c["task"])["sid"]
            new = sid not in ps
            text = f"s{sid}: " + ("connect + TryLock" if new else op_text(cs[sid]["wire"]))
            out.append((i, PG, text))
        if pt == "Awaiting" and ct == "Sleeping":
            sid = val(p["task"])["sid"]
            got_reply = tag(ps[sid]["wire"]) == "ToClient"
            if not got_reply:
                kept = not cs[sid]["clientClosed"]
                out.append((i, None, f"query timeout on s{sid}, "
                            + ("keeps the connection open" if kept else "drops the connection")))
            elif c["leaderUntil"] != NONE:
                new_term = c["term"] != p["term"]
                out.append((i, None, f"lease until t = {c['leaderUntil']}"
                            + (f", new term {c['term']}" if new_term else "")))
            elif tag(val(ps[sid]["wire"])) == "Failed":
                out.append((i, None, "the beat fails, waits one heartbeat"))
        if ct == "Stopped" and pt != "Stopped":
            what = {"crash": "crashes", "shutdown": "release()"}.get(action, "release() or crash")
            out.append((i, None, what))
        if pt == "Stopped" and ct != "Stopped":
            out.append((i, None, "restarts"))

        pa, ca = tag(p["app"]), tag(c["app"])
        if c["nextCycle"] != p["nextCycle"] and ct != "Stopped" and pt != "Stopped":
            if ca == "Solving":
                delta = p["hasDeltaBase"]
                out.append((i, None, "update() = true: sends the auction"
                            + (" as a delta on its last auction" if delta else " in full")))
            elif p["lastTerm"] != NONE and cur["now"] < c["leaderUntil"]:
                out.append((i, None, "update() = false: new term, resets the delta state"))
            else:
                out.append((i, None, "update() = false"))
        if pa == "Solving" and ca == "Acting":
            out.append((i, None, "is_leader() = true: starts the leader-only action"))
        if pa == "Solving" and ca == "Ready":
            out.append((i, None, "is_leader() = false: no action"))
        if pa == "Acting" and ca == "Ready":
            if action == "appGiveUp":
                out.append((i, None, "the action is too late, it does not occur"))
            else:
                others = [j for j in leaders(cur) if j != i]
                out.append((i, None, "the leader-only action occurs"
                            + (f" while {', '.join(others)} leads" if others else "")))
        if c["gauge"] != p["gauge"]:
            out.append((i, None, f"gauge = {c['gauge']}"))
    out.extend(closes)

    pl, cl = leaders(prev), leaders(cur)
    if pl != cl:
        out.append(("leaders", None, "leaders: " + (", ".join(cl) or "none")))

    pg, cg = prev["ghost"], cur["ghost"]
    if cg["staleDelta"] and not pg["staleDelta"]:
        out.append(("BUG", None, "a delta on an auction that another instance replaced"))
    if cg["effectWhileOtherLeads"] and not pg["effectWhileOtherLeads"]:
        out.append(("BUG", None, "a leader-only action while another instance leads"))
    if len(cl) > 1 and len(pl) < 2:
        out.append(("BUG", None, "two leaders: " + ", ".join(cl)))
    for i, c in cur["clients"].items():
        p = prev["clients"][i]
        if tag(c["task"]) == "Stopped" and tag(p["task"]) != "Stopped" and c["gauge"] != 0:
            out.append(("BUG", None, f"{i} is stopped, but its gauge shows {c['gauge']}"))
    return out


def text(states, idle):
    lines = [f"{'t':>4}  {'who':<8} event", f"{'─' * 4}  {'─' * 8} {'─' * 50}"]
    for prev, cur in zip(states, states[1:]):
        for actor, target, what in events(prev, cur, idle):
            if actor == "time":
                continue
            who = f"{actor}→{target}" if target else actor
            mark = "✗ " if actor == "BUG" else ""
            lines.append(f"{cur['now']:>4}  {who:<8} {mark}{what}")
    return "\n".join(lines)


def mermaid(states, idle):
    instances = sorted(states[0]["clients"])
    first, last = instances[0], PG
    lines = ["sequenceDiagram"]
    lines += [f"    participant {i}" for i in instances]
    lines.append(f"    participant {PG} as Postgres")
    for prev, cur in zip(states, states[1:]):
        for actor, target, what in events(prev, cur, idle):
            what = what.replace(";", ",").replace("#", "")
            if actor == "BUG":
                lines.append("    rect rgb(255, 200, 200)")
                lines.append(f"    Note over {first},{last}: BUG: {what}")
                lines.append("    end")
            elif actor in ("time", "net", "leaders"):
                lines.append(f"    Note over {first},{last}: {what}")
            elif target is None:
                lines.append(f"    Note over {actor}: {what}")
            elif actor == PG:
                lines.append(f"    {PG}-->>{target}: {what}")
            else:
                lines.append(f"    {actor}->>{target}: {what}")
    return "\n".join(lines)


# ---------------------------------------------------------------------------
# HTML report: a space-time diagram and a state inspector for each trace
# ---------------------------------------------------------------------------


def current_sid(c):
    if c["conn"] != NONE:
        return c["conn"]
    return val(c["task"])["sid"] if tag(c["task"]) == "Awaiting" else NONE


def show(v):
    """Formats a model value for the inspector."""
    t = tag(v)
    if t is not None:
        x = val(v)
        if x in ((), None):
            return t
        if isinstance(x, dict) and "tag" not in x:
            return f"{t}(" + ", ".join(f"{k}: {show(y)}" for k, y in x.items()) + ")"
        return f"{t}({show(x)})"
    if isinstance(v, bool):
        return "true" if v else "false"
    if isinstance(v, list):
        return "{" + ", ".join(show(x) for x in v) + "}"
    if v == NONE:
        return "none"
    if v == "":
        return '""'
    return str(v)


def properties(s):
    """The properties of `Safety` that the viewer can check from one state."""
    cl = s["clients"]
    ses = s["server"]["sessions"]
    lead = leaders(s)

    def holds_lock(i):
        sid = current_sid(cl[i])
        return (sid != NONE and s["server"]["lockOwner"] == sid
                and tag(ses[sid]["state"]) == "Open")

    stopped = [i for i in cl if tag(cl[i]["task"]) == "Stopped"]
    return [
        ["MutualExclusion", len(lead) <= 1],
        ["LeaderHoldsServerLock", all(holds_lock(i) for i in lead)],
        ["HoldsLockOnlyWithSession", all(not c["holdsLock"] or current_sid(c) != NONE for c in cl.values())],
        ["GaugeMatchesTracker", all(i in stopped or cl[i]["gauge"] == (1 if cl[i]["lastTerm"] != NONE else 0) for i in cl)],
        ["NoStaleDelta", not s["ghost"]["staleDelta"]],
        ["NoEffectWhileOtherLeads", not s["ghost"]["effectWhileOtherLeads"]],
        ["StoppedGaugeIsZero", all(cl[i]["gauge"] == 0 for i in stopped)],
    ]


CLIENT_FIELDS = [
    ("is_leader()", None),
    ("task", "task"),
    ("conn", "conn"),
    ("failed", "failedSid"),
    ("holds_lock", "holdsLock"),
    ("term", "term"),
    ("lease until", "leaderUntil"),
    ("last_term", "lastTerm"),
    ("gauge", "gauge"),
    ("run loop", "app"),
    ("delta base", "hasDeltaBase"),
    ("next cycle", "nextCycle"),
]
SESSION_FIELDS = [("owner", "owner"), ("state", "state"), ("idle since", "idleSince"),
                  ("client closed", "clientClosed"), ("wire", "wire")]


def inspector_state(s):
    groups = []
    for i, c in sorted(s["clients"].items()):
        fields = []
        for name, key in CLIENT_FIELDS:
            v = c[key] if key else s["now"] < c["leaderUntil"]
            sid = key in ("conn", "failedSid") and v != NONE
            fields.append([name, f"s{v}" if sid else show(v)])
        groups.append({"name": f"instance {i}", "who": i, "fields": fields})
    srv = s["server"]
    pg = [["lock owner", f"s{srv['lockOwner']}" if srv["lockOwner"] != NONE else "none"]]
    for sid, x in sorted(srv["sessions"].items()):
        pg.append([f"s{sid}", ", ".join(f"{n}: {show(x[k])}" for n, k in SESSION_FIELDS)])
    groups.append({"name": "Postgres", "who": PG, "fields": pg})
    g = s["ghost"]
    groups.append({"name": "ghost (for the properties)", "who": "", "fields": [
        ["last sender", show(g["lastSender"])], ["ever led", show(sorted(g["everLed"]))],
        ["stale delta", show(g["staleDelta"])], ["effect while other leads", show(g["effectWhileOtherLeads"])]]})
    return {"t": s["now"], "groups": groups, "props": properties(s)}


def action_name(prev, cur, idle):
    """The action of a step: from `quint run --mbt`, or found from the changes."""
    if cur.get("actionTaken"):
        return cur["actionTaken"]
    if cur["now"] != prev["now"]:
        return f"tick({cur['now'] - prev['now']})"
    for i, c in cur["clients"].items():
        p = prev["clients"][i]
        pt, ct = tag(p["task"]), tag(c["task"])
        if ct == "Awaiting" and pt != "Awaiting":
            return f'beginBeat("{i}")'
        if pt == "Awaiting" and ct == "Sleeping":
            sid = val(p["task"])["sid"]
            got = tag(prev["server"]["sessions"][sid]["wire"]) == "ToClient"
            return f'{"clientReceive" if got else "clientTimeout"}("{i}")'
        if ct == "Stopped" and pt != "Stopped":
            return f'shutdown("{i}") or crash("{i}")'
        if pt == "Stopped" and ct != "Stopped":
            return f'restart("{i}")'
        if p["app"] != c["app"] or p["nextCycle"] != c["nextCycle"]:
            pa, ca = tag(p["app"]), tag(c["app"])
            name = ("appUpdate" if pa == "Ready" else "appCheck" if pa == "Solving"
                    else "appEffect")
            return f'{name}("{i}")'
    ps, cs = prev["server"]["sessions"], cur["server"]["sessions"]
    for sid, x in cs.items():
        old = ps.get(sid)
        if old is None:
            continue
        if tag(old["wire"]) == "ToServer" and tag(x["wire"]) == "ToClient":
            return f"serverHandle({sid})"
        if tag(old["state"]) != "Closed" and tag(x["state"]) == "Closed":
            if x["clientClosed"]:
                return f"serverNoticesClientGone({sid})"
            if cur["now"] >= x["idleSince"] + idle:
                return "serverTimeouts"
            return f"serverKillsSession({sid})"
        if old["wire"] != x["wire"] and tag(x["wire"]) == "Quiet":
            return f"loseMessage({sid})"
    return "step"


def trace_data(states, idle):
    """The data of one space-time diagram of `trace_report.html`."""
    instances = sorted(states[0]["clients"])
    lanes = [instances[0], PG] + instances[1:]
    rows, messages, inflight = [], [], {}

    def send(key, frm, to, k, label, kind):
        m = {"from": frm, "to": to, "send": k, "recv": None, "lost": None,
             "label": label, "kind": kind}
        messages.append(m)
        inflight[key] = m

    for k in range(1, len(states)):
        prev, cur = states[k - 1], states[k]
        ps, cs = prev["server"]["sessions"], cur["server"]["sessions"]
        labels, bugs = [], []
        for actor, target, what in events(prev, cur, idle):
            if actor == "BUG":
                bugs.append(what)
            elif target is None and actor in lanes:
                labels.append({"lane": actor, "text": what})

        # messages on the connections of the sessions
        for i, c in cur["clients"].items():
            p = prev["clients"][i]
            if tag(c["task"]) == "Awaiting" and tag(p["task"]) != "Awaiting":
                sid = val(c["task"])["sid"]
                op = "connect + TryLock" if sid not in ps else tag(val(cs[sid]["wire"]))
                send(("req", sid), i, PG, k, f"{op} (s{sid})", "request")
        for sid, x in cs.items():
            old = ps.get(sid)
            if old is None:
                continue
            ow, cw = tag(old["wire"]), tag(x["wire"])
            owner = x["owner"]
            if ow == "ToServer" and cw == "ToClient":
                m = inflight.pop(("req", sid), None)
                if m:
                    m["recv"] = k
                send(("rep", sid), PG, owner, k, reply_text(val(x["wire"])), "reply")
            elif ow != "Quiet" and cw == "Quiet":
                key = ("req", sid) if ow == "ToServer" else ("rep", sid)
                m = inflight.pop(key, None)
                if m:
                    p, c = prev["clients"][owner], cur["clients"][owner]
                    got = (key[0] == "rep" and tag(p["task"]) == "Awaiting"
                           and tag(c["task"]) != "Awaiting")
                    m["recv" if got else "lost"] = k
            if not old["clientClosed"] and x["clientClosed"]:
                send(("close", sid), owner, PG, k, f"close (s{sid})", "close")
            if tag(old["state"]) != "Closed" and tag(x["state"]) == "Closed":
                m = inflight.pop(("close", sid), None)
                if m:
                    m["recv"] = k

        dt = cur["now"] - prev["now"]
        rows.append({
            "k": k, "t": cur["now"], "dt": dt, "action": action_name(prev, cur, idle),
            "labels": labels, "bugs": bugs,
            "leaders": leaders(cur),
            "acting": sorted(i for i, c in cur["clients"].items() if tag(c["app"]) == "Acting"),
            "lock": ({"sid": cur["server"]["lockOwner"],
                      "owner": cs[cur["server"]["lockOwner"]]["owner"]}
                     if cur["server"]["lockOwner"] != NONE else None),
        })
    return {"lanes": lanes, "instances": instances, "rows": rows, "messages": messages,
            "start": {"leaders": leaders(states[0]), "t": states[0]["now"]},
            "states": [inspector_state(s) for s in states]}


def html(manifest_path, out_path, idle):
    """Writes `trace_report.html` with the sections of the manifest."""
    base = os.path.dirname(os.path.abspath(manifest_path))
    manifest = json.load(open(manifest_path))
    for section in manifest["sections"]:
        for chart in section["charts"]:
            chart.update(trace_data(load(os.path.join(base, chart.pop("trace"))), idle))
    template = open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "trace_report.html")).read()
    data = json.dumps(manifest).replace("</", "<\\/")
    page = template.replace("/*TITLE*/", manifest["title"]).replace("/*DATA*/", data)
    open(out_path, "w").write(page)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("trace", help="an ITF trace, or a manifest with --html")
    parser.add_argument("--mermaid", action="store_true")
    parser.add_argument("--html", metavar="OUT", help="write an HTML report of a manifest")
    parser.add_argument("--idle", type=int, default=10, help="IDLE_TIMEOUT of the instance")
    args = parser.parse_args()
    if args.html:
        html(args.trace, args.html, args.idle)
        return
    states = load(args.trace)
    print((mermaid if args.mermaid else text)(states, args.idle))


if __name__ == "__main__":
    sys.exit(main())
