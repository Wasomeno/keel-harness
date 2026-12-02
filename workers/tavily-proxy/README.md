# Keel Tavily Proxy (Cloudflare Worker)

Thin, zero-dependency Cloudflare Worker proxy for `keel-tools`'s `web_search` tool.
It keeps `TAVILY_API_KEY` server-side as a Cloudflare Worker Secret, caps each
search to `search_depth: "basic"` and `max_results <= 5` (configurable), and
caches identical queries at Cloudflare's edge (default 15 minutes) to conserve
Tavily free-tier credits.

## Deploy

From `workers/tavily-proxy/`:

```sh
npx wrangler login
npx wrangler secret put TAVILY_API_KEY
npx wrangler deploy
```

Wrangler prints your deployed URL, for example:
`https://keel-tavily-proxy.<your-subdomain>.workers.dev`

Optional shared client token (if you do not want an open public endpoint):

```sh
npx wrangler secret put PROXY_TOKEN
```

If `PROXY_TOKEN` is set, clients must send `Authorization: Bearer <PROXY_TOKEN>`
(which `keel` sends if `TAVILY_API_KEY` / `keel auth set tavily` holds that token).
Without `PROXY_TOKEN`, add a Cloudflare WAF rate-limiting rule in the dashboard
to protect your Tavily quota from IP abuse.

## Use with `keel`

Runtime env var:

```sh
KEEL_TAVILY_BASE_URL="https://keel-tavily-proxy.<your-subdomain>.workers.dev" \
  cargo run -q -p keel-cli -- chat <provider>/<model> --web --prompt "..."
```

Or bake a default proxy URL into your release binary at compile time (leaving
source code free of any URL/secret):

```sh
KEEL_WEB_SEARCH_PROXY_URL="https://keel-tavily-proxy.<your-subdomain>.workers.dev" \
  cargo build --release -p keel-cli
```

If a user sets their own `TAVILY_API_KEY` (or `keel auth set tavily`) without
setting `KEEL_TAVILY_BASE_URL`, `keel` calls `https://api.tavily.com` directly so
personal keys are never sent to the built-in proxy.
