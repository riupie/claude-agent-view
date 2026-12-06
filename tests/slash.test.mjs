// Tests the "/" skill menu filter embedded in src/index.html (no deps): node tests/slash.test.mjs
import { readFileSync } from "node:fs";
import assert from "node:assert/strict";

const html = readFileSync(new URL("../src/index.html", import.meta.url), "utf8");
const src = html.slice(html.indexOf("const matchSkills="), html.indexOf("// Wires a suggestion menu"));
const { matchSkills } = new Function(`${src}; return { matchSkills };`)();

const list = ["code-review", "init", "ponytail:ponytail-review", "review", "Simplify"].map(name => ({ name, description: "" }));
const names = q => matchSkills(list, q).map(s => s.name);

assert.deepEqual(names("review"), ["review", "code-review", "ponytail:ponytail-review"], "prefix matches first, then substring");
assert.deepEqual(names("SIMP"), ["Simplify"], "case-insensitive");
assert.deepEqual(names("zzz"), [], "no match");
assert.equal(names("").length, 5, "bare / lists everything");
assert.equal(matchSkills(Array.from({ length: 20 }, (_, i) => ({ name: "s" + i })), "s").length, 8, "capped at 8 rows");

console.log("slash: 5 checks passed");
