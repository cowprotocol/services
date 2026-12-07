// Loads traces.html in jsdom, reports script errors, and checks each diagram
// and inspector. Then it steps one inspector with a key and a click.
import { JSDOM, VirtualConsole } from "jsdom";
import { readFileSync } from "node:fs";
const html = readFileSync(process.argv[2], "utf8");
const errors = [];
const vc = new VirtualConsole();
vc.on("jsdomError", e => errors.push(e.message));
vc.on("error", e => errors.push(String(e)));
const dom = new JSDOM(html, { runScripts: "dangerously", virtualConsole: vc, pretendToBeVisual: true });
await new Promise(r => setTimeout(r, 200));
const d = dom.window.document;
d.querySelectorAll(".chart-block").forEach(b => {
  const svg = b.querySelector(".diagram > svg"), ins = b.querySelector(".inspector");
  console.log(" ", b.querySelector("h3").textContent.slice(0, 60).padEnd(60),
    "rows", svg.querySelectorAll(".row-hit").length, "arrows", svg.querySelectorAll("line[marker-end]").length,
    "h", svg.getAttribute("height"), "|", ins.querySelector("strong").textContent, "| changed", ins.querySelectorAll("tr.changed").length,
    "| bad", [...ins.querySelectorAll(".props .bad")].map(x => x.textContent).join(","));
});
const b = d.querySelector(".chart-block");
b.dispatchEvent(new dom.window.Event("pointerenter"));
d.dispatchEvent(new dom.window.KeyboardEvent("keydown", { key: "ArrowLeft" }));
console.log("after ←:", b.querySelector(".inspector strong").textContent, "/", b.querySelector(".inspector .action").textContent);
b.querySelectorAll(".row-hit")[2].dispatchEvent(new dom.window.Event("click"));
console.log("after click row 3:", b.querySelector(".inspector strong").textContent, "/", b.querySelector(".inspector .action").textContent,
  [...b.querySelectorAll(".inspector tr.changed")].map(tr => tr.textContent).join(" ; "));
console.log("errors:", errors.length ? errors : "none");
process.exit(errors.length ? 1 : 0);
