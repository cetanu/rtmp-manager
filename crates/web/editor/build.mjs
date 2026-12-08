import { build } from "esbuild";
import { readFile, writeFile } from "node:fs/promises";

const outfile = "../static/rhai-editor.bundle.js";
const { metafile, outputFiles } = await build({
  entryPoints: ["editor.js"],
  bundle: true,
  format: "esm",
  minify: true,
  metafile: true,
  outfile,
  write: false,
});

const packages = new Set();
for (const input of Object.keys(metafile.inputs)) {
  const path = input.match(/^(.*node_modules\/)((?:@[^/]+\/)?[^/]+)\//);
  if (path) packages.add(path[1] + path[2]);
}

const notices = await Promise.all([...packages].sort().map(async (path) => {
  const { name, version } = JSON.parse(await readFile(`${path}/package.json`, "utf8"));
  const license = await readFile(`${path}/LICENSE`, "utf8");
  return `${name} ${version}\n\n${license.trim()}`;
}));

await writeFile(outfile, [
  "/* Generated from crates/web/editor. Rebuild with npm ci and npm run build in that directory.",
  "",
  notices.join("\n\n"),
  "*/",
  outputFiles[0].text,
].join("\n"));
