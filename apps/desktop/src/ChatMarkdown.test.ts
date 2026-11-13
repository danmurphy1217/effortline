/// <reference types="node" />
import assert from "node:assert/strict";
import test from "node:test";

void test("chat replies render Markdown but no raw HTML, links, or images", async () => {
  const { createServer } = await import("vite");
  const { createElement } = await import("react");
  const { renderToStaticMarkup } = await import("react-dom/server");
  const server = await createServer({
    configFile: false,
    server: { middlewareMode: true, ws: false },
    appType: "custom",
  });
  try {
    const { ChatMarkdown } = (await server.ssrLoadModule(
      "/src/ChatMarkdown.tsx",
    )) as typeof import("./ChatMarkdown");
    const text = [
      "## Last week",
      "**3 runs**, one *long*:",
      "",
      "- Easy run",
      "- Tempo",
      "",
      "| Day | km |",
      "| --- | --- |",
      "| Mon | 5 |",
      "",
      "<script>alert(1)</script>",
      "",
      'Read <b onclick="x()">this</b> [guide](https://example.com/plan) ![chart](https://example.com/chart.png)',
    ].join("\n");
    const html = renderToStaticMarkup(createElement(ChatMarkdown, { text }));
    assert.match(html, /<h2>Last week<\/h2>/);
    assert.match(html, /<strong>3 runs<\/strong>/);
    assert.match(html, /<li>Easy run<\/li>/);
    assert.match(html, /<td>Mon<\/td>/);
    assert.match(html, /guide/);
    assert.doesNotMatch(
      html,
      /<script|alert|<b[ >]|onclick|<a |href=|<img|src=/,
    );
  } finally {
    await server.close();
  }
});
