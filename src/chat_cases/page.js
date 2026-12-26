// The argument is data supplied by cm. Only the evaluated function sees the
// login. Never return a raw API response, upload URL or exception to Playwright.
async request => {
    const { workspace, channel, user, action, deadline } = request;
    if (location.origin !== "https://app.slack.com" ||
        !location.pathname.startsWith(`/client/${workspace}/`))
        return { kind: "workspace" };

    let stage = "login";
    try {
        const token = JSON.parse(localStorage.getItem("localConfig_v2"))?.teams?.[workspace]?.token;
        if (!token) return { kind: stage };
        const api = async (method, fields = {}) => {
            const response = await fetch("/api/" + method, {
                method: "POST", credentials: "same-origin", redirect: "error",
                body: new URLSearchParams({ token, ...fields })
            });
            if (!response.ok) throw new Error(method);
            return response.json();
        };
        const auth = await api("auth.test");
        if (!auth.ok) return { kind: stage };
        if (auth.team_id !== workspace) return { kind: "workspace" };
        if (auth.user_id !== user) return { kind: "user" };
        if (action === "check") return { kind: "ready" };

        if (action === "replies") {
            stage = "read";
            const messages = [];
            let cursor = "";
            do {
                const page = await api("conversations.replies", { channel, ts: request.ts, cursor });
                if (!page.ok) return { kind: stage };
                for (const m of page.messages) {
                    if (m.subtype === "tombstone" || m.subtype === "message_deleted") continue;
                    messages.push({
                        ts: m.ts, user: m.user ?? null, text: m.text ?? "", blocks: m.blocks ?? null,
                        edited: m.edited?.ts ?? null,
                        files: (m.files ?? []).map(f => ({ id: f.id ?? null, name: f.name ?? null }))
                    });
                }
                cursor = page.response_metadata?.next_cursor;
                if (page.has_more && !cursor) return { kind: stage };
            } while (cursor && Date.now() < deadline);
            return cursor ? { kind: stage } : { kind: "thread", messages };
        }

        if (action === "share") {
            stage = "info";
            const info = await api("files.info", { file: request.id });
            if (!info.ok && info.error === "file_not_found") return { kind: "share" };
            if (!info.ok) return { kind: stage };
            const shares = info.file.shares;
            const ts = shares?.public?.[channel]?.[0]?.ts ?? shares?.private?.[channel]?.[0]?.ts;
            return { kind: "share", ts: ts ?? null };
        }

        if (action !== "send") return { kind: "rejected" };
        const { text, upload, ts } = request;
        const thread = ts ? { thread_ts: ts } : {};
        if (Date.now() >= deadline) return { kind: "expired" };
        if (!upload) {
            stage = "unconfirmed";
            const post = await api("chat.postMessage", { channel, text, ...thread });
            if (post.ok === false) return { kind: "rejected" };
            return post.ok && post.ts ? { kind: "posted", ts: post.ts } : { kind: stage };
        }

        stage = "upload";
        const bytes = Uint8Array.from(atob(upload.data), c => c.charCodeAt(0));
        const slot = await api("files.getUploadURLExternal", {
            filename: upload.name, length: bytes.length
        });
        if (!slot.ok || !slot.file_id || !slot.upload_url) return { kind: stage };
        const data = new FormData();
        data.append("file", new Blob([bytes]), upload.name);
        const uploaded = await fetch(slot.upload_url, {
            method: "POST", credentials: "omit", body: data
        });
        if (!uploaded.ok) return { kind: stage };
        if (Date.now() >= deadline) return { kind: "expired" };
        stage = "unconfirmed";
        const complete = await api("files.completeUploadExternal", {
            channel_id: channel, files: JSON.stringify([{ id: slot.file_id, title: upload.name }]),
            initial_comment: text, ...thread
        });
        if (complete.ok === false) return { kind: "rejected" };
        return complete.ok ? { kind: "shared", id: slot.file_id } : { kind: stage };
    } catch {
        return { kind: stage };
    }
}
