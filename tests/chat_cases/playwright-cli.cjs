#!/usr/bin/env node
// Run the actual page function. Only fetch and the browser state are fake.
const fs = require("node:fs");
const assert = require("node:assert/strict");
const path = require("node:path");
const [session, raw, command, file] = process.argv.slice(2);
const scenario = process.env.SCENARIO;
const second = session === "-s=second";
assert.equal(session, second ? "-s=second" : "-s=first");
assert.equal(path.basename(process.cwd()), second ? "two" : "one");
assert.equal(command, "run-code");
assert.equal(raw, "--raw");
assert(file.startsWith("--filename="));
const source = fs.readFileSync(file.slice("--filename=".length), "utf8");
const marker = "page-only-" + "sentinel";
const log = (entry) => {
    const line = JSON.stringify(entry);
    assert(!line.includes(marker));
    fs.appendFileSync("../calls", line + "\n");
};
const prior = fs.existsSync("../calls")
    ? fs.readFileSync("../calls", "utf8").trim().split("\n").map(line => JSON.parse(line))
    : [];
const count = method => prior.filter(e => e.method === method).length;
const hang = () => new Promise(resolve => setTimeout(resolve, 30000));
log({ session, args: process.argv.slice(2) });
assert(!source.includes(marker));
if (scenario === "offline") {
    console.error(marker);
    process.exit(1);
}
global.location = new URL("https://app.slack.com/client/T0/C0");
global.localStorage = {
    getItem: key => key === "localConfig_v2" && JSON.stringify({ teams: { T0: { token: marker } } })
};

const root = { user: "U1", ts: "10.000001", text: "expected", files: [{ id: "F1", name: "input.csv" }] };
const bot = { user: "U0", ts: "11.000001", text: "working" };
const answer = { ...bot, text: "done" };

// Slack assigns fresh IDs on each read. Include nested blocks and attachment tables.
function withBlockIds(messages) {
    const read = count("conversations.replies");
    let index = 0;
    function visit(value) {
        if (!value || typeof value !== "object") return;
        if (value.type) value.block_id ??= `${read}-${index++}`;
        Object.values(value).forEach(visit);
    }
    visit(messages);
    return messages;
}

function replies(fields) {
    const n = count("conversations.replies");
    switch (scenario) {
        case "silent":
        case "slow":
        case "step_timeout":
        case "expired": return [root];
        case "ordinary": return [root, { ...answer, blocks: [{ type: "markdown", text: "done" }] }];
        case "changing_text": return [root, { ...answer, text: `done ${n}` }];
        case "changing_action": return [root, { ...answer, attachments: [{ blocks: [
            { type: "actions", block_id: "buttons", elements: [
                { type: "button", action_id: `click-${n}`, text: { type: "plain_text", text: "Click" } }
            ] }
        ] }] }];
        case "attachments":
            return [root, { ...answer, attachments: [{ blocks: [
                { type: "table", rows: [[
                    { type: "raw_text", text: "attached" },
                    { type: "raw_text", text: n ? "changed" : "initial" },
                    { type: "raw_number", text: "1" },
                    { type: "raw_number", text: "2" }
                ]] }
            ] }] }];
        case "public": return [{ ...root, files: [] }, bot];
        case "pause": return [root, n < 6 ? bot : answer];
        case "too_many": return [root, bot, { ...answer, ts: "12.000001" }];
        case "deleted": return [root, n === 0 ? bot : { ...answer, ts: "12.000001" }];
        case "blocks":
            if (!fields.cursor) return [root];
            return [ { ...answer, files: [{ name: "out.csv" }], blocks: [
                { type: "table", rows: [[{ type: "raw_text", text: "cell" },
                    { type: "rich_text", elements: [{ type: "rich_text_section", elements: [
                        { type: "text", text: "rich " }, { type: "text", text: "text" }
                    ] }] }]] }
            ] } ];
        case "speakers": return [root, bot, ...(count("chat.postMessage") > 1 ?
            [{ user: "U2", ts: "12.000001", text: "stop" }, { ...answer, ts: "13.000001" }] : [])];
        default: return [root, answer];
    }
}

global.fetch = async (url, options) => {
    assert.equal(options.method, "POST");
    if (url === "https://upload.invalid") {
        assert.equal(options.credentials, "omit");
        const file = options.body.get("file");
        log({ method: "upload", name: file.name, data: await file.text() });
        return { ok: true };
    }
    const { token, ...fields } = Object.fromEntries(options.body);
    assert.equal(token, marker);
    assert.equal(options.credentials, "same-origin");
    assert(url.startsWith("/api/"));
    const method = url.slice(5);
    log({ method, session, ...fields, time: Date.now() });
    const ok = data => ({ ok: true, json: async () => ({ ok: true, extra: marker, ...data }) });
    switch (method) {
        case "auth.test":
            if ((scenario === "send_429" && count(method) === 1) ||
                (scenario === "read_429" && count(method) === 2))
                return { ok: false, status: 429 };
            return ok({
                team_id: scenario === "workspace" ? "T1" : "T0",
                user_id: scenario === "user" || (scenario === "changed" && count(method)) ? "U9" :
                    second ? "U2" : "U1"
            });
        case "chat.postMessage":
            if (fields.text.includes("fault")) return ok({ ok: false, error: scenario });
            if (scenario === "hang") {
                console.error(marker);
                await hang();
            }
            if (scenario === "bad_output") {
                console.log(marker);
                process.exit(0);
            }
            if (scenario === "lost" || (scenario === "later" && fields.thread_ts)) {
                console.error(marker);
                process.exit(1);
            }
            if (scenario === "rejected") return ok({ ok: false, error: marker });
            return ok({ ts: count(method) ? "12.000001" : root.ts });
        case "files.getUploadURLExternal":
            return ok({ file_id: "F" + (count(method) + 1), upload_url: "https://upload.invalid" });
        case "files.completeUploadExternal":
            if (fields.initial_comment.includes("fault")) return ok({ ok: false, error: scenario });
            if (scenario === "lost_file") throw new Error(marker);
            return ok({});
        case "files.info":
            if (scenario === "no_share" && count(method)) await hang();
            if (scenario === "public") return ok({ file: { shares: { public: { C0: [{ ts: root.ts }] } } } });
            return ok({ file: { shares: {
                public: { C1: [{ ts: "99.000001" }] },
                private: { C0: scenario === "no_share" || !count(method) ? [] : [{ ts: root.ts }] }
            } } });
        case "conversations.replies":
            if (scenario === "slow") await new Promise(resolve => setTimeout(resolve, 1500));
            if (scenario === "step_timeout" && count(method)) await hang();
            if (scenario === "expired" && count(method)) {
                Date.now = () => Infinity;
                return ok({ messages: [], response_metadata: { next_cursor: "more" } });
            }
            if (scenario === "read_error") return ok({ ok: false, error: marker });
            return ok({ messages: withBlockIds(replies(fields)), response_metadata: {
                next_cursor: scenario === "blocks" && !fields.cursor ? "next" : ""
            } });
        default: throw new Error(method);
    }
};
const run = eval("(" + source + ")");
run({ evaluate: (fn, input) => fn(input) }).then(result => {
    const output = JSON.stringify(result);
    assert(!output.includes(marker));
    console.log(output);
});
