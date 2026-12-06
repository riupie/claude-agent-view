// Tests the answer text built from picked options, embedded in src/index.html (no deps): node tests/ask.test.mjs
import { readFileSync } from "node:fs";
import assert from "node:assert/strict";

const html = readFileSync(new URL("../src/index.html", import.meta.url), "utf8");
const src = html.slice(html.indexOf("const answerText="), html.indexOf("let ask=null"));
const { answerText } = new Function(`${src}; return { answerText };`)();

const q = [{ question: "Color?", options: [{ label: "Red" }, { label: "Blue" }] },
           { question: "Sizes?", multiSelect: true, options: [{ label: "S" }, { label: "M" }] }];

assert.equal(answerText(q, [new Set(), new Set()]), "", "nothing picked, nothing written");
assert.equal(answerText(q, [new Set(["Blue"]), new Set(["S", "M"])]),
  'My answers to your questions:\n"Color?"="Blue"\n"Sizes?"="S, M"', "one line per answered question");
assert.equal(answerText(q, [new Set(), new Set(["M"])]), 'My answers to your questions:\n"Sizes?"="M"', "unanswered ones are left out");

console.log("ask: 3 checks passed");
