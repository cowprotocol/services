"""Writes README.md of this folder from manifest.json."""

import json
import os
import sys

here = os.path.dirname(os.path.abspath(__file__))
m = json.load(open(os.path.join(here, "manifest.json")))
chip = {"ok": "✓ correct", "fixed": "✓ fixed", "open": "✗ open", "config": "! config check"}
out = [f"# {m['title']}", "", m["intro"], "",
       "Open `traces.html` in a browser for the interactive page: click a step to see",
       "the full state after it, the values that it changed, and the properties.",
       "The PNGs below are the same diagrams without the state panel.", "",
       "How to read a diagram: there is one vertical line for each instance and one",
       "for Postgres, and time goes down. Each row is one step of the model. A",
       "diagonal arrow is a message, from the step that sent it to the step that",
       "received it. A colored bar on an instance is its lease (`is_leader()` is",
       "true). The bar on Postgres shows the session that holds the lock, in the color",
       "of its owner. A red row is a step that breaks a property.", "",
       "To make the traces, the page and the PNGs again, run `./make.sh`.", ""]
for n, s in enumerate(m["sections"], 1):
    out += [f"## {n}. {s['title']} ({chip[s['status']]})", ""]
    for p in s["summary"]:
        out += [p, ""]
    for c in s["charts"]:
        name = os.path.basename(c["trace"]).removesuffix(".itf.json")
        out += [f"### {'✗' if c['bad'] else '✓'} {c['caption']}", ""]
        if c.get("note"):
            out += [c["note"], ""]
        out += [f"![{c['caption']}](png/{name}.png)", "",
                f"Trace: [`{os.path.basename(c['trace'])}`]({c['trace']})", ""]
open(os.path.join(here, "README.md"), "w").write("\n".join(out))
