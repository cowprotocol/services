// Draws the diagrams of traces.html and writes one PNG for each trace, with
// the colors of the light or the dark theme. No browser is necessary.
//   node snapshot.mjs ../traces.html ../manifest.json ../png [light|dark]
import { JSDOM } from "jsdom";
import { readFileSync, writeFileSync } from "node:fs";
import { basename, join } from "node:path";
import { Resvg } from "@resvg/resvg-js";

const [file, manifestFile, outDir, theme = "light"] = process.argv.slice(2);
const html = readFileSync(file, "utf8");
const css = html.match(/<style>([\s\S]*?)<\/style>/)[1];
const varsOf = block => Object.fromEntries([...block.matchAll(/(--[\w-]+):\s*([^;]+);/g)].map(m => [m[1], m[2].trim()]));
const light = varsOf(css.match(/\.viz-root \{([\s\S]*?)\}/)[1]);
const vars = theme === "dark"
  ? { ...light, ...varsOf(css.match(/:root\[data-theme="dark"\] \.viz-root \{([\s\S]*?)\}/)[1]) }
  : light;

const dom = new JSDOM(html, { runScripts: "outside-only", pretendToBeVisual: true });
for (const s of html.matchAll(/<script>([\s\S]*?)<\/script>/g)) dom.window.eval(s[1]);
const names = JSON.parse(readFileSync(manifestFile, "utf8")).sections
  .flatMap(s => s.charts.map(c => basename(c.trace, ".itf.json")));
const svgs = dom.window.document.querySelectorAll(".diagram > svg");
svgs.forEach((svg, n) => {
  svg.setAttribute("xmlns", "http://www.w3.org/2000/svg");
  let src = svg.outerHTML.replace(/var\((--[\w-]+)\)/g, (_, v) => vars[v]);
  src = src.replace(/(<svg[^>]*>)/, `$1<rect width="100%" height="100%" fill="${vars["--surface-1"]}"/>` +
    "<style>text{font-family:DejaVu Sans,Arial,sans-serif;font-size:12px}" +
    `.halo{paint-order:stroke;stroke:${vars["--surface-1"]};stroke-width:4px;stroke-linejoin:round}</style>`);
  const png = new Resvg(src, { fitTo: { mode: "zoom", value: 1.5 },
    font: { loadSystemFonts: true, defaultFontFamily: "DejaVu Sans" } }).render().asPng();
  writeFileSync(join(outDir, `${names[n]}${theme === "dark" ? "_dark" : ""}.png`), png);
});
console.log(`wrote ${svgs.length} PNGs to ${outDir}`);
