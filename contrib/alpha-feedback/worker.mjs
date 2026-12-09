const MAX_BODY = 48 * 1024;
const MAX_RECORDS = 32;
// Privacy policy versions (PRIVACY.md) that clients may have consented to.
const POLICIES = new Set([1]);
const readingPattern = /^[\u3041-\u309f\u30a0-\u30ff\u3000-\u3003\u3008-\u301f ]+$/u;
const textPattern = /^[\u3041-\u309f\u30a0-\u30ff\u3000-\u3003\u3005\u3007-\u301f\u3400-\u4dbf\u4e00-\u9fff ]+$/u;

function validText(value, pattern) {
    return typeof value === "string" && value.trim().length > 0 &&
        value.length <= 80 && pattern.test(value);
}

function validate(value) {
    if (!value || value.schema !== 2 || !POLICIES.has(value.policy) ||
        typeof value.version !== "string" || value.version.length > 32 ||
        !/^\d{1,4}\.\d{1,4}\.\d{1,4}(?:-(?:alpha|beta|rc)(?:\.\d{1,4})?)?$/.test(value.version) ||
        !Array.isArray(value.records) || value.records.length === 0 || value.records.length > MAX_RECORDS) {
        return null;
    }
    const records = [];
    for (const record of value.records) {
        if (!record || !validText(record.reading, readingPattern) || !validText(record.text, textPattern) ||
            (record.original !== undefined && !validText(record.original, textPattern))) {
            return null;
        }
        const { reading, text, original } = record;
        records.push(
            original === undefined || original === text ? { reading, text } : { reading, text, original }
        );
    }
    return { schema: 2, policy: value.policy, version: value.version, records };
}

function rateLimitKey(ip) {
    if (!ip.includes(":")) return ip;
    const parts = ip.split("::");
    if (parts.length > 2) return ip;
    const head = parts[0] ? parts[0].split(":").filter(Boolean) : [];
    const tail = parts.length === 2 && parts[1] ? parts[1].split(":").filter(Boolean) : [];
    const missing = parts.length === 2 ? Math.max(0, 8 - head.length - tail.length) : 0;
    const expanded = [...head, ...Array(missing).fill("0"), ...tail];
    if (expanded.length < 3) return ip;
    return `v6:${expanded.slice(0, 3).map(h => h.toLowerCase().padStart(4, "0")).join(":")}::/48`;
}

async function readBatch(request) {
    const decoder = new TextDecoder("utf-8", { fatal: true });
    const reader = request.body?.getReader();
    if (!reader) return null;
    let length = 0;
    let text = "";
    try {
        while (true) {
            const { done, value } = await reader.read();
            if (done) break;
            length += value.byteLength;
            if (length > MAX_BODY) {
                await reader.cancel();
                return null;
            }
            text += decoder.decode(value, { stream: true });
        }
        return validate(JSON.parse(text + decoder.decode()));
    } catch {
        return null;
    } finally {
        reader.releaseLock();
    }
}

function reply(status) {
    return new Response(null, { status, headers: { "Cache-Control": "no-store" } });
}

export default {
    async fetch(request, env) {
        if (new URL(request.url).pathname !== "/v1/batches") return reply(404);
        if (request.method !== "POST") return reply(405);
        const ip = request.headers.get("CF-Connecting-IP") ?? "unknown";
        if (!(await env.INGEST_LIMIT.limit({ key: rateLimitKey(ip) })).success) return reply(429);
        const mediaType = (request.headers.get("Content-Type") ?? "").split(";")[0].trim().toLowerCase();
        if (mediaType !== "application/json") return reply(415);
        const contentLength = request.headers.get("Content-Length");
        if (contentLength !== null) {
            const declared = Number(contentLength);
            if (!Number.isFinite(declared) || declared < 0) return reply(400);
            if (declared > MAX_BODY) return reply(413);
        }
        const batch = await readBatch(request);
        if (!batch) return reply(400);
        const body = JSON.stringify(batch);
        const bytes = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(body));
        const id = Array.from(new Uint8Array(bytes), b => b.toString(16).padStart(2, "0")).join("");
        try {
            await env.REPORTS.put(`v2/${id}.json`, body, {
                httpMetadata: { contentType: "application/json" },
                onlyIf: { etagDoesNotMatch: "*" },
            });
        } catch {
            return reply(503);
        }
        return reply(204);
    },
};
