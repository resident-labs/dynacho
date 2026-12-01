import { mkdirSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";

const here = dirname(fileURLToPath(import.meta.url));
const outDir = resolve(here, "dist");
mkdirSync(outDir, { recursive: true });

const result = await build({
  entryPoints: [resolve(here, "src/main.ts")],
  bundle: true,
  write: false,
  format: "iife",
  platform: "browser",
  target: ["es2022"],
  minify: true,
  outdir: outDir,
  loader: {
    ".woff": "dataurl",
    ".woff2": "dataurl",
  },
});

const jsFile = result.outputFiles.find((f) => f.path.endsWith(".js"));
const cssFile = result.outputFiles.find((f) => f.path.endsWith(".css"));
if (!jsFile) {
  throw new Error("esbuild produced no JS output");
}

const css = (cssFile?.text ?? "").replaceAll("</style", "<\\/style");
const js = jsFile.text.replaceAll("</script", "<\\/script");

const html = `<!doctype html>
<html lang="en">
  <head>
    <meta charset="UTF-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover" />
    <title>Document preview</title>
    <style>${css}</style>
  </head>
  <body>
    <div id="root"></div>
    <script>${js}</script>
  </body>
</html>
`;

const outPath = resolve(outDir, "office.html");
writeFileSync(outPath, html, "utf8");
console.log(`Built ${outPath} (${html.length} bytes)`);
