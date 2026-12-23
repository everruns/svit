import { execFile as execFileCallback } from "node:child_process";
import { readdir, readFile, rename, rm, stat, writeFile } from "node:fs/promises";
import { resolve } from "node:path";
import { promisify } from "node:util";

const dist = resolve(import.meta.dirname, "../dist");
const repo = resolve(import.meta.dirname, "../..");
const execFile = promisify(execFileCallback);

await rename(resolve(dist, "sitemap-0.xml"), resolve(dist, "sitemap.xml"));
await rm(resolve(dist, "sitemap-index.xml"));

const sourceByRoute = new Map([
  ["/", "site/src/pages/index.astro"],
  ["/overview/", "docs/overview.md"],
  ["/memory/", "docs/memory.md"],
  ["/ports/", "docs/ports.md"],
  ["/events/", "docs/events.md"],
  ["/cli/", "docs/cli.md"],
  ["/vision/", "docs/vision.md"],
  ["/control-protocol/", "docs/control-protocol.md"],
  ["/security/", "SECURITY.md"],
  ["/changelog/", "CHANGELOG.md"],
]);

async function lastModified(source) {
  const { stdout: status } = await execFile("git", ["status", "--porcelain", "--", source], {
    cwd: repo,
  });
  if (!status.trim()) {
    const { stdout: committed } = await execFile(
      "git",
      ["log", "-1", "--format=%cI", "--", source],
      { cwd: repo },
    );
    if (committed.trim()) return committed.trim().slice(0, 10);
  }

  return (await stat(resolve(repo, source))).mtime.toISOString().slice(0, 10);
}

const sitemapPath = resolve(dist, "sitemap.xml");
let sitemap = await readFile(sitemapPath, "utf8");
for (const match of [...sitemap.matchAll(/<url><loc>([^<]+)<\/loc><\/url>/g)]) {
  const pathname = new URL(match[1]).pathname;
  const source = sourceByRoute.get(pathname);
  if (!source) continue;
  const modified = await lastModified(source);
  sitemap = sitemap.replace(
    match[0],
    `<url><loc>${match[1]}</loc><lastmod>${modified}</lastmod></url>`,
  );
}
await writeFile(sitemapPath, sitemap);

async function rewriteSitemapLinks(directory) {
  for (const entry of await readdir(directory, { withFileTypes: true })) {
    const path = resolve(directory, entry.name);
    if (entry.isDirectory()) {
      await rewriteSitemapLinks(path);
    } else if (entry.name.endsWith(".html")) {
      const source = await readFile(path, "utf8");
      await writeFile(path, source.replaceAll("/sitemap-index.xml", "/sitemap.xml"));
    }
  }
}

await rewriteSitemapLinks(dist);
