import { access, readFile } from "node:fs/promises";
import { resolve } from "node:path";

const root = resolve(import.meta.dirname, "..");
const pages = [
  "",
  "overview",
  "memory",
  "ports",
  "events",
  "cli",
  "vision",
  "control-protocol",
  "security",
  "changelog",
];
const failures = [];

async function read(path) {
  try {
    return await readFile(resolve(root, "dist", path), "utf8");
  } catch {
    failures.push(`missing dist/${path}`);
    return "";
  }
}

for (const slug of pages) {
  const directory = slug ? `${slug}/` : "";
  const html = await read(`${directory}index.html`);
  const markdown = await read(`${directory}index.md`);
  const canonical = `https://svit.everruns.com/${directory}`;

  for (const marker of [
    "<title>",
    'name="description"',
    `rel="canonical" href="${canonical}"`,
    'type="text/markdown"',
  ]) {
    if (!html.includes(marker)) failures.push(`${directory || "/"} lacks ${marker}`);
  }
  if (!markdown.startsWith("---\n")) {
    failures.push(`${directory || "/"} lacks Markdown frontmatter`);
  }
}

const robots = await read("robots.txt");
if (!robots.includes("Sitemap: https://svit.everruns.com/sitemap.xml")) {
  failures.push("robots.txt lacks the canonical sitemap URL");
}

for (const path of ["llms.txt", "llms-full.txt", "sitemap.xml"]) {
  await read(path);
}

const sitemap = await read("sitemap.xml");
const sitemapUrls = [...sitemap.matchAll(/<loc>[^<]+<\/loc>/g)].length;
const sitemapDates = [...sitemap.matchAll(/<lastmod>\d{4}-\d{2}-\d{2}<\/lastmod>/g)].length;
if (sitemapUrls === 0 || sitemapDates !== sitemapUrls) {
  failures.push(`sitemap.xml has ${sitemapUrls} URLs but ${sitemapDates} valid lastmod dates`);
}

for (const path of ["sitemap-index.xml", "sitemap-0.xml"]) {
  try {
    await access(resolve(root, "dist", path));
    failures.push(`dist/${path} should not be published`);
  } catch {
    // Expected: the build publishes one canonical sitemap.
  }
}

const combined = (await Promise.all(
  pages.map((slug) => read(`${slug ? `${slug}/` : ""}index.html`)),
)).join("\n");
for (const marker of ["example.com", "CHANGE_ME", "sitemap-index.xml"]) {
  if (combined.includes(marker)) failures.push(`built pages contain ${marker}`);
}

const home = await read("index.html");
const normalizedHome = home.replace(/\s+/g, " ");
const abstract =
  "Svit is a research-stage Rust runtime for agents that need durable state and reusable code. " +
  "It keeps structured memory, named Svit Lisp scripts, inbox state, buffered message intents, " +
  "and runtime metadata in one serializable process. Every activation runs against a bounded " +
  "working copy and either commits one complete next version or commits nothing.";
if (!home.includes(">Abstract</h2>") || !normalizedHome.includes(abstract)) {
  failures.push("home page lacks the public Abstract");
}
if (home.includes(">Current scope</h2>")) {
  failures.push("home page still contains the Current scope section");
}

const overview = await read("overview/index.html");
if (!overview.includes('id="how-a-turn-moves"')) {
  failures.push("overview lacks its public runtime walkthrough");
}
for (const group of ["Concepts", "Architecture", "Project"]) {
  if (!overview.includes(`>${group}<`)) {
    failures.push(`documentation sidebar lacks the ${group} group`);
  }
}
for (const heading of ["Current scope", "Security", "Documentation", "Development", "License"]) {
  if (overview.includes(`>${heading}</h`)) {
    failures.push(`overview should not duplicate the ${heading} section`);
  }
}

const mermaidFences = [
  ...combined.matchAll(/<figure[^>]*data-nb-lang="mermaid"/g),
].length;
const mermaidDiagrams = [...combined.matchAll(/data-mermaid-diagram/g)].length;
if (mermaidFences === 0 || mermaidDiagrams !== mermaidFences) {
  failures.push(
    `built pages contain ${mermaidFences} Mermaid fences but ${mermaidDiagrams} renderable diagrams`,
  );
}

const shikiCss = await read("_nimbus/shiki.css");
const rustBlocks = [...combined.matchAll(/<pre[^>]*data-language="rust"[\s\S]*?<\/pre>/g)]
  .map(([block]) => block)
  .join("\n");
const tokenClasses = new Set(
  [...rustBlocks.matchAll(/\b(nb-shiki-[a-z0-9-]+)\b/g)].map(([, name]) => name),
);
const hasInlineTokenThemes =
  rustBlocks.includes("--shiki-light:") && rustBlocks.includes("--shiki-dark:");
const hasClassTokenThemes =
  tokenClasses.size > 0 &&
  [...tokenClasses].every((name) => shikiCss.includes(`.${name}{`));
if (!rustBlocks || (!hasInlineTokenThemes && !hasClassTokenThemes)) {
  failures.push("Rust code blocks lack complete light and dark syntax token styles");
}

if (failures.length) {
  console.error(failures.map((failure) => `- ${failure}`).join("\n"));
  process.exitCode = 1;
} else {
  console.log(`Verified ${pages.length} HTML pages, Markdown twins, and discovery files.`);
}
