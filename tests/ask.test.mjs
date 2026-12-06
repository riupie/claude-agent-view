// Tests the reply text built from picked options and a note, embedded in src/index.html (no deps): node tests/ask.test.mjs
import { readFileSync } from "node:fs";
import assert from "node:assert/strict";

const html = readFileSync(new URL("../src/index.html", import.meta.url), "utf8");
const src = html.slice(html.indexOf("const answerText="), html.indexOf("let ask=null"));
const { answerText, replyText } = new Function(`${src}; return { answerText, replyText };`)();

const q = [{ question: "Color?", options: [{ label: "Red" }, { label: "Blue" }] },
           { question: "Sizes?", multiSelect: true, options: [{ label: "S" }, { label: "M" }] }];

assert.equal(answerText(q, [new Set(), new Set()]), "", "nothing picked, nothing written");
assert.equal(answerText(q, [new Set(["Blue"]), new Set(["S", "M"])]),
  'My answers to your questions:\n"Color?"="Blue"\n"Sizes?"="S, M"', "one line per answered question");
assert.equal(answerText(q, [new Set(), new Set(["M"])]), 'My answers to your questions:\n"Sizes?"="M"', "unanswered ones are left out");

assert.equal(replyText(answerText(q, [new Set(["Red"]), new Set()]), "make it spicy"),
  'My answers to your questions:\n"Color?"="Red"\n\nmake it spicy', "a typed note follows the picks");
assert.equal(replyText("", "none of these"), "none of these", "no picks: the note alone is the answer");
assert.equal(replyText(null, ""), "", "nothing to send");

console.log("ask: 6 checks passed");
