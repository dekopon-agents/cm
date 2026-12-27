// The argument is data supplied by cm. Only the evaluated function sees the
// login. Never return a raw API response, upload URL or exception to Playwright.
async request => {
    const { workspace, channel, user, action, deadline } = request;
    if (location.origin !== "https://app.slack.com" ||
        !location.pathname.startsWith(`/client/${workspace}/`))
        return { kind: "workspace" };

    let stage = "login";
    let status;
    try {
        const token = JSON.parse(localStorage.getItem("localConfig_v2"))?.teams?.[workspace]?.token;
        if (!token) return { kind: stage };
        const api = async (method, fields = {}) => {
            const response = await fetch("/api/" + method, {
                method: "POST", credentials: "same-origin", redirect: "error",
                body: new URLSearchParams({ token, ...fields })
            });
            if (!response.ok) {
                status = response.status;
                throw new Error(method);
            }
            return response.json();
        };
        // A failed read after posting belongs to this case. Only a confirmed
        // identity problem should stop the suite here. Always gate sends.
        if (action === "replies" || action === "share") stage = "readauth";
        const auth = await api("auth.test");
        if (["invalid_auth", "not_authed", "token_revoked", "token_expired", "account_inactive"]
            .includes(auth.error)) return { kind: "login" };
        if (!auth.ok) return { kind: stage };
        if (auth.team_id !== workspace) return { kind: "workspace" };
        if (auth.user_id !== user) return { kind: "user" };
        if (action === "check") return { kind: "ready" };

        if (action === "replies") {
            stage = "read";
            // Slack can generate a different block_id on every read of the same block.
            function removeBlockIds(value) {
                if (!value || typeof value !== "object") return;
                delete value.block_id;
                Object.values(value).forEach(removeBlockIds);
            }
            const messages = [];
            let cursor = "";
            do {
                const page = await api("conversations.replies", { channel, ts: request.ts, cursor });
                if (!page.ok) return { kind: stage };
                for (const m of page.messages) {
                    if (m.subtype === "tombstone" || m.subtype === "message_deleted") continue;
                    const blocks = [...(m.blocks ?? []),
                        ...(m.attachments ?? []).flatMap(a => a.blocks ?? [])];
                    removeBlockIds(blocks);
                    messages.push({
                        ts: m.ts, user: m.user ?? null, text: m.text ?? "", blocks,
                        edited: m.edited?.ts ?? null,
                        files: (m.files ?? []).map(f => ({ id: f.id ?? null, name: f.name ?? null }))
                    });
                }
                cursor = page.response_metadata?.next_cursor;
                if (page.has_more && !cursor) return { kind: stage };
            } while (cursor && Date.now() < deadline);
            return cursor ? { kind: "expired" } : { kind: "thread", messages };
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
        // Both send methods can return a server fault after partial success.
        const confirmation = (response, success) => {
            if (response.ok === true) return success;
            if (response.error === "internal_error") return { kind: "internal" };
            if (response.error === "fatal_error") return { kind: "fatal" };
            return { kind: response.ok === false ? "rejected" : "unconfirmed" };
        };
        if (Date.now() >= deadline) return { kind: "expired" };
        if (!upload) {
            stage = "unconfirmed";
            const post = await api("chat.postMessage", { channel, text, ...thread });
            return confirmation(post, post.ts ? { kind: "posted", ts: post.ts } : { kind: stage });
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
        return confirmation(complete, { kind: "shared", id: slot.file_id });
    } catch {
        return { kind: stage, status };
    }
}
