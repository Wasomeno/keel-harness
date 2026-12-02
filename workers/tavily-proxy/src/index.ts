export interface Env {
  TAVILY_API_KEY: string;
  PROXY_TOKEN?: string;
  CACHE_TTL_SECS?: string;
  MAX_RESULTS_CAP?: string;
}

interface SearchRequestBody {
  query?: unknown;
  max_results?: unknown;
  topic?: unknown;
  days?: unknown;
  include_answer?: unknown;
  include_domains?: unknown;
  exclude_domains?: unknown;
}

const TAVILY_SEARCH_URL = "https://api.tavily.com/search";
const MAX_QUERY_CHARS = 500;
const MAX_DOMAIN_ENTRIES = 20;
const ALLOWED_TOPICS = new Set(["general", "news", "finance"]);

export default {
  async fetch(request: Request, env: Env, ctx: ExecutionContext): Promise<Response> {
    const url = new URL(request.url);

    if (request.method === "GET" && url.pathname === "/health") {
      return new Response("ok\n", {
        status: 200,
        headers: { "content-type": "text/plain; charset=utf-8" },
      });
    }

    if (request.method !== "POST" || url.pathname !== "/search") {
      return jsonError(404, "not found; use POST /search");
    }

    if (!env.TAVILY_API_KEY || !env.TAVILY_API_KEY.trim()) {
      return jsonError(500, "TAVILY_API_KEY secret is not configured on this worker");
    }

    if (env.PROXY_TOKEN && env.PROXY_TOKEN.trim()) {
      const auth = request.headers.get("authorization") ?? "";
      const expected = `Bearer ${env.PROXY_TOKEN.trim()}`;
      if (!timingSafeEqual(auth, expected)) {
        return jsonError(401, "unauthorized");
      }
    }

    let rawBody: SearchRequestBody;
    try {
      rawBody = (await request.json()) as SearchRequestBody;
    } catch {
      return jsonError(400, "invalid JSON body");
    }

    if (!rawBody || typeof rawBody !== "object") {
      return jsonError(400, "request body must be a JSON object");
    }

    if (typeof rawBody.query !== "string") {
      return jsonError(400, "`query` must be a string");
    }
    const query = rawBody.query.trim();
    if (!query) {
      return jsonError(400, "`query` must not be empty");
    }
    if (query.length > MAX_QUERY_CHARS) {
      return jsonError(400, `\`query\` exceeds ${MAX_QUERY_CHARS} characters`);
    }

    const maxResultsCap = clampInt(Number(env.MAX_RESULTS_CAP ?? "5"), 1, 10, 5);
    const requestedMax =
      typeof rawBody.max_results === "number" && Number.isFinite(rawBody.max_results)
        ? Math.trunc(rawBody.max_results)
        : maxResultsCap;
    const max_results = Math.min(Math.max(requestedMax, 1), maxResultsCap);

    const topic =
      typeof rawBody.topic === "string" && ALLOWED_TOPICS.has(rawBody.topic)
        ? rawBody.topic
        : "general";

    const include_answer = rawBody.include_answer === true;
    const days =
      typeof rawBody.days === "number" && Number.isFinite(rawBody.days)
        ? Math.min(Math.max(Math.trunc(rawBody.days), 1), 365)
        : undefined;

    const include_domains = sanitizeDomains(rawBody.include_domains);
    const exclude_domains = sanitizeDomains(rawBody.exclude_domains);

    // Force basic depth (1 Tavily credit) and omit raw_content/images to keep
    // latency low and protect free-tier credits.
    const payload: Record<string, unknown> = {
      query,
      search_depth: "basic",
      topic,
      max_results,
      include_answer,
      include_raw_content: false,
      include_images: false,
    };
    if (days !== undefined) {
      payload.days = days;
    }
    if (include_domains.length > 0) {
      payload.include_domains = include_domains;
    }
    if (exclude_domains.length > 0) {
      payload.exclude_domains = exclude_domains;
    }

    const cacheTtl = clampInt(Number(env.CACHE_TTL_SECS ?? "900"), 0, 86_400, 900);
    let cacheKey: Request | null = null;
    if (cacheTtl > 0) {
      const digest = await sha256Hex(JSON.stringify(payload));
      cacheKey = new Request(`https://keel-tavily-cache.local/search?k=${digest}`, {
        method: "GET",
      });
      const cached = await caches.default.match(cacheKey);
      if (cached) {
        const hit = new Response(cached.body, cached);
        hit.headers.set("x-keel-cache", "HIT");
        return hit;
      }
    }

    const upstream = await fetch(TAVILY_SEARCH_URL, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: `Bearer ${env.TAVILY_API_KEY.trim()}`,
      },
      body: JSON.stringify(payload),
    });

    const bodyText = await upstream.text();
    const headers = new Headers({
      "content-type": "application/json; charset=utf-8",
      "x-keel-cache": "MISS",
    });

    if (upstream.ok && cacheKey && cacheTtl > 0) {
      headers.set("cache-control", `public, max-age=${cacheTtl}`);
      const toCache = new Response(bodyText, { status: 200, headers });
      ctx.waitUntil(caches.default.put(cacheKey, toCache.clone()));
    }

    return new Response(bodyText, {
      status: upstream.status,
      headers,
    });
  },
};

function sanitizeDomains(input: unknown): string[] {
  if (!Array.isArray(input)) {
    return [];
  }
  const out: string[] = [];
  for (const item of input) {
    if (typeof item !== "string") continue;
    const trimmed = item.trim().toLowerCase();
    if (!trimmed || trimmed.length > 253) continue;
    out.push(trimmed);
    if (out.length >= MAX_DOMAIN_ENTRIES) break;
  }
  return out;
}

function clampInt(value: number, min: number, max: number, fallback: number): number {
  if (!Number.isFinite(value)) return fallback;
  return Math.min(Math.max(Math.trunc(value), min), max);
}

async function sha256Hex(input: string): Promise<string> {
  const bytes = new TextEncoder().encode(input);
  const digest = await crypto.subtle.digest("SHA-256", bytes);
  return Array.from(new Uint8Array(digest), (b) => b.toString(16).padStart(2, "0")).join("");
}

function timingSafeEqual(a: string, b: string): boolean {
  const enc = new TextEncoder();
  const ab = enc.encode(a);
  const bb = enc.encode(b);
  const len = Math.max(ab.length, bb.length);
  let diff = ab.length ^ bb.length;
  for (let i = 0; i < len; i++) {
    diff |= (ab[i] ?? 0) ^ (bb[i] ?? 0);
  }
  return diff === 0;
}

function jsonError(status: number, error: string): Response {
  return new Response(JSON.stringify({ error }), {
    status,
    headers: { "content-type": "application/json; charset=utf-8" },
  });
}
