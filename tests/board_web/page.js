// Runs the script in page.html against a small stand-in for a browser: a document that keeps
// its text, a clock moved by hand, and a fetch each step answers.
"use strict";
const assert = require("node:assert");
const fs = require("node:fs");
const vm = require("node:vm");

const page = fs.readFileSync(process.argv[2], "utf8");
const script = page.match(/<script>([\s\S]*)<\/script>/)[1];

class Node {
  constructor(tag) { this.tag = tag; this.parts = []; this.style = {}; }
  append(...parts) { this.parts.push(...parts); }
  replaceChildren(...parts) { this.parts = parts; }
  setAttribute() {}
  set textContent(text) { this.parts = [text]; }
  get textContent() { return this.parts.map(p => (p instanceof Node ? p.textContent : String(p))).join(""); }
}

let now = 1_800_000_000_000;
let timers = [];
let asks = [];
let reply; // what the next fetch gives
const ids = { status: new Node("span"), notice: new Node("div"), epochs: new Node("main") };
const listeners = {};
const document = {
  hidden: false,
  createElement: tag => new Node(tag),
  getElementById: id => ids[id],
  addEventListener: (name, act) => { listeners[name] = act; },
};
class Clock extends Date {
  constructor() { super(now); }
  static now() { return now; }
}
vm.runInNewContext(script, {
  document,
  Date: Clock,
  setTimeout: (act, wait) => { const t = { act, at: now + wait }; timers.push(t); return t; },
  clearTimeout: timer => { timers = timers.filter(t => t !== timer); },
  fetch: async path => { asks.push({ path, at: now }); return reply(); },
});

const settle = () => new Promise(done => setImmediate(done));
async function pass(seconds) {
  const end = now + seconds * 1000;
  for (;;) {
    const next = timers.filter(t => t.at <= end).sort((a, b) => a.at - b.at)[0];
    if (!next) break;
    timers = timers.filter(t => t !== next);
    now = Math.max(now, next.at);
    next.act();
    await settle();
  }
  now = end;
}
async function show(seen) {
  document.hidden = !seen;
  listeners.visibilitychange();
  await pass(0);
}

const card = (name, more) => ({ card: name, lane: "build", state: "planned", of: null, waits_on: [], made: [], ...more });
const none = { shipped: 0, cancelled: 0, under_way: 0, waiting: 0 };
function board(more) {
  const lanes = [
    { lane: "owner", paused: false, elsewhere: 0, cards: [], made: [card("water~bug~1", { lane: "owner", of: "water" })] },
    { lane: "build", paused: true, elsewhere: 0, made: [], cards: [
      card("<b>water</b>", { waits_on: [{ card: "prune", lane: "mac" }] }),
      card("plant", { state: "submitted", made: [card("plant~review~1", { lane: "review", of: "plant", state: "working" })] }),
      card("rake") ] },
  ];
  const last = { at: now / 1000, asked: { shipped: 3, cancelled: 1, under_way: 1, waiting: 2 },
    made: none, unread: 0, unread_problem: null, lanes };
  return { again: false, problem: null, epochs: [{ epoch: "garden", problem: null, last, ...more }] };
}
const give = answer => () => ({ ok: true, json: async () => answer });

(async () => {
  reply = give(board());
  await pass(0);
  assert.equal(asks.length, 1, "asks as it opens");
  assert.equal(asks[0].path, "/board.json");
  const text = ids.epochs.textContent;
  for (const part of ["garden", "3 shipped", "1 under way", "2 waiting", "1 cancelled", "paused",
    "waits for prune on mac", "ready for build", "for water", "working · on review", "<b>water</b>"]) {
    assert.ok(text.includes(part), `${part} in ${text}`);
  }
  assert.ok(text.indexOf("owner") < text.indexOf("build"));

  await pass(29);
  assert.equal(asks.length, 1);
  await pass(1);
  assert.equal(asks.length, 2, "asks again after 30 seconds");
  await pass(300);
  assert.equal(asks.length, 12);

  await show(false);
  await pass(3600);
  assert.equal(asks.length, 12, "never asks while hidden");
  await show(true);
  assert.equal(asks.length, 13, "asks at once when seen again");
  await show(false);
  await pass(5);
  await show(true);
  assert.equal(asks.length, 13, "a quick look away adds no refresh");

  // One epoch unreadable: its last answer stays, with its age.
  const old = board().epochs[0].last;
  await pass(600);
  reply = give(board({ problem: "refused", last: old }));
  await pass(30);
  assert.match(ids.epochs.textContent, /This is 1[01] minutes old\. Can't read it now: refused/);
  assert.ok(ids.epochs.textContent.includes("3 shipped"));

  // cm stopped: the page stays as it was and says how old it is.
  reply = give(board());
  await pass(30);
  reply = () => { throw new Error("no connection"); };
  await pass(300);
  assert.match(ids.notice.textContent, /This page is 5 minutes old\. cm isn't answering/);
  assert.ok(ids.epochs.textContent.includes("3 shipped"));
  reply = give(board());
  await pass(30);
  assert.equal(ids.notice.textContent, "");

  // Finished cards are still being read: ask again at once, then every 30 seconds.
  const before = asks.length;
  let left = 3;
  reply = () => give({ ...board(), again: left-- > 0 })();
  await pass(30);
  assert.equal(asks.length, before + 4);
  await pass(30);
  assert.equal(asks.length, before + 5);

  const waiting = board();
  const work = waiting.epochs[0].last.lanes[1].cards[1];
  const wait = "waiting for a machine since 1970-01-01T00:01:00Z: CI result, asked for 2 times";
  work.machine_wait = wait;
  work.made = [card("plant~land~1", { lane: "ship", of: "plant", machine_wait: wait })];
  reply = give(waiting);
  await pass(30);
  function lights(node) {
    if (!(node instanceof Node)) return [];
    if (node.className === "machine") return [node.textContent];
    return node.parts.flatMap(lights);
  }
  assert.deepEqual(lights(ids.epochs), [wait, wait]);
  assert.match(page, /\.machine \{ color: light-dark\(#895500, #ffc04d\)/);
  reply = give(board());
  await pass(30);
  assert.deepEqual(lights(ids.epochs), []);
})().catch(error => { console.error(error); process.exit(1); });
