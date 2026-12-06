// Tests the transcript renderer embedded in src/index.html (Markdown + folded tool parts, no deps): node tests/md.test.mjs
import { readFileSync } from "node:fs";
import assert from "node:assert/strict";

const html = readFileSync(new URL("../src/index.html", import.meta.url), "utf8");
const src = html.slice(html.indexOf("const esc="), html.indexOf("const home="));
const { md, part } = new Function(`${src}; return { md, part };`)();

const cases = [
  ["**bold** and *it* and ~~x~~", "<p><b>bold</b> and <i>it</i> and <s>x</s></p>"],
  ["# Title\n## Sub", "<h1>Title</h1><h2>Sub</h2>"],
  ["use `a*b*c` here", "<p>use <code>a*b*c</code> here</p>"],
  ["```rust\nlet x = **1**;\n```", "<pre><code>let x = **1**;</code></pre>"],
  ["- one\n- **two**", "<ul><li>one</li><li><b>two</b></li></ul>"],
  ["3. c\n4. d", '<ol start="3"><li>c</li><li>d</li></ol>'],
  ["| a | b |\n|---|:-:|\n| 1 | **2** |", "<table><thead><tr><th>a</th><th>b</th></tr></thead><tbody><tr><td>1</td><td><b>2</b></td></tr></tbody></table>"],
  ["> quoted **x**", "<blockquote><p>quoted <b>x</b></p></blockquote>"],
  ["line1\nline2\n\npara2", "<p>line1<br>line2</p><p>para2</p>"],
  ["a\n---\nb", "<p>a</p><hr><p>b</p>"],
  ["see [docs](https://x.io/a?b=1&c=2)", '<p>see <a href="https://x.io/a?b=1&amp;c=2" target="_blank" rel="noopener noreferrer">docs</a></p>'],
  ["2 * 3 * 4 and snake_case_name", "<p>2 * 3 * 4 and snake_case_name</p>"],
  ["text\n- item", "<p>text</p><ul><li>item</li></ul>"],
];
for (const [input, want] of cases) assert.equal(md(input), want, `input: ${JSON.stringify(input)}`);

// Injection: nothing from the transcript may become live markup.
const evil = [
  "<img src=x onerror=alert(1)>",
  "<script>alert(1)</script>",
  "[x](javascript:alert(1))",
  '[x](https://a.io/"onmouseover="alert(1))',
  "`<b>`",
  "```\n<svg onload=alert(1)>\n```",
  "| <i>a</i> |\n|---|\n| <x> |",
  "> <iframe src=//e.io>",
];
for (const e of evil) {
  const out = md(e);
  assert.ok(!/<(img|script|svg|iframe|x)\b/i.test(out), `raw tag leaked: ${out}`);
  assert.ok(!/href="\s*javascript/i.test(out), `js link: ${out}`);
  assert.ok(!/href="[^"]*"[^>]*onmouseover/i.test(out), `attribute breakout: ${out}`);
}
assert.ok(!md("[x](javascript:alert(1))").includes("<a"), "non-http link must not be linked");

// Unclosed fence must not throw or swallow input; large input stays fast (no catastrophic backtracking).
assert.equal(md("```\nno close"), "<pre><code>no close</code></pre>");
const t = Date.now(); md(("**a** `b` *c* [d](https://e.io) | x |\n").repeat(5000) + "*".repeat(20000));
assert.ok(Date.now() - t < 2000, "renderer too slow on large input");

// Tool calls/results: short ones inline, long or multi-line ones fold to an escaped one-line summary.
assert.equal(part({ k: "tool", t: "Bash", x: "command: ls" }), '<div class="tool">⏺ <b>Bash</b> command: ls</div>');
assert.equal(part({ k: "result", t: "ok" }), '<div class="res">⎿ ok</div>');
assert.equal(
  part({ k: "tool", t: "Edit", x: "file_path: /a\nold_string: <x>" }),
  '<details class="tool"><summary>⏺ <b>Edit</b> file_path: /a ⏎ old_string: &lt;x&gt; <i>(2 lines)</i></summary>' +
    '<div class="x">file_path: /a\nold_string: &lt;x&gt;</div></details>',
);
assert.match(part({ k: "result", t: "y".repeat(200) }), /^<details class="res">/);
assert.ok(!/<img/.test(part({ k: "tool", t: "<img src=x>", x: "<img src=x>\n" })), "tool part leaked markup");

console.log(`md: ${cases.length + evil.length + 8} checks passed`);
