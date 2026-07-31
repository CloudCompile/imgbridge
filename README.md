# Universal Image URL

Turn any OpenAI-compatible `/images/generations` API into a directly embeddable image URL. Designed for AI chat front-ends (Lumiverse, SillyTavern, etc.) that only know how to render `<img>` tags — the LLM can emit `<img src="https://DOMAIN/image/...">` with no client-side JavaScript and no separate image-generation workflow.

Stateless. No database. No credential storage. Vercel-free-tier friendly.

---

## What it does

`GET /image/{prompt}` is translated into an SSRF-safe `POST {api}/images/generations` call upstream (with `Authorization: Bearer {key}`), then the returned image bytes are proxied straight back to the client with the correct `Content-Type`. The result is a URL that behaves like a real image.

Both upstream response shapes are supported:

- `data[0].url` → the proxy fetches and re-serves the bytes
- `data[0].b64_json` → the proxy decodes and serves the bytes

## URL format

```
GET https://DOMAIN/image/{prompt}?api={api_base}&key={api_key}&model={model}&width={w}&height={h}&quality={q}&seed={s}&image={ref}
```

Example:

```
https://DOMAIN/image/a%20cat%20in%20space?api=https%3A%2F%2Fexample.com%2Fv1&model=my-model&key=sk-xxx&width=1024&height=1024
```

Use it directly:

```html
<img src="https://DOMAIN/image/a%20cat%20in%20space?api=...&model=...&key=...&width=1024&height=1024" />
```

## Parameters

| Param     | Required | Description                                                                 |
|-----------|----------|-----------------------------------------------------------------------------|
| `prompt`  | yes      | Path segment, URL-encoded. The text prompt for image generation.            |
| `api`     | yes      | OpenAI-compatible API base URL (e.g. `https://provider.com/v1`).           |
| `key`     | yes      | API key. Forwarded as `Authorization: Bearer {key}`. Never stored.          |
| `model`   | no       | Model name to pass upstream.                                                |
| `width`   | no       | Image width in pixels. Default `1024`. Min 64, max 4096.                    |
| `height`  | no       | Image height in pixels. Default `1024`. Min 64, max 4096.                   |
| `quality` | no       | Upstream quality hint (e.g. `standard`, `hd`).                              |
| `seed`    | no       | Non-negative integer seed for reproducibility, if the upstream supports it. |
| `image`   | no       | Reference image(s). Pipe-separated, e.g. `https://a.png\|https://b.png`. Max 5 URLs. |

`width` and `height` are combined into a single `size` field sent upstream (e.g. `1024x1024`). Only OpenAI-compatible `/images/generations` parameters are sent — no Pollinations-specific fields.

## OpenAI-compatible requirement

Only upstream APIs that accept `POST {api}/images/generations` with an OpenAI-shaped JSON body and Bearer auth are supported.

This proxy does **not** implement:

- `/chat/completions`
- `/images/edits`
- `/responses`
- video generation
- streaming
- databases / accounts / authentication

## Reference-image behavior

The `image` parameter accepts pipe-separated URLs. These are forwarded upstream as both `image` (single) and `images` (array) extension fields. Because OpenAI's stock `/images/generations` endpoint does not accept reference images, an upstream that rejects unknown fields will return an error — the proxy surfaces that as a `502` with a sanitized message rather than silently doing the wrong thing.

## Security

### SSRF protection

The `api` parameter controls an outbound server-side request, so it is aggressively validated:

- Non-`http(s)` schemes (`javascript:`, `file:`, `data:`, `ftp:`) are rejected.
- DNS is resolved and all resolved IPs are checked against:
  - IPv4: loopback, private (10/8, 172.16/12, 192.168/16), link-local (169.254/16), CGNAT (100.64/10), TEST-NETs, multicast, reserved, "this host"
  - IPv6: loopback (`::1`), ULA (`fc00::/7`), link-local (`fe80::/10`), multicast, IPv4-mapped IPv6 that maps to private IPv4
  - `localhost` / `*.localhost` hostnames
- Redirects are followed manually. Each hop is re-validated. The `Authorization` header is dropped on cross-origin redirects so credentials never leak to a third party.
- Cloud metadata endpoints (`169.254.169.254` and friends) are blocked.

### API-key behavior

The API key is intentionally part of the URL because the goal is to produce self-contained image URLs. The key is only ever forwarded to the specified upstream API.

The key is **never**:

- stored in a database or KV
- logged in full
- placed in response headers
- persisted to disk
- included in source code, README, package.json, or vercel.json
- committed to git
- exposed to the homepage backend

Treat generated URLs as secrets.

## Error codes

| Code | Meaning                                                                     |
|------|-----------------------------------------------------------------------------|
| 400  | Missing/invalid prompt, api, key, dimensions, seed, or reference images.   |
| 401  | Upstream authentication failure (bad key).                                  |
| 403  | Upstream authorization failure.                                             |
| 429  | Upstream rate limit hit.                                                    |
| 502  | Upstream generation failure, bad JSON, or no image data.                    |
| 504  | Upstream timeout or connection failure.                                     |

Stack traces and raw upstream error bodies are never exposed. Upstream error text is sanitized (tokens stripped, length capped) before being returned.

## Vercel deployment

This project is designed to deploy on Vercel with zero configuration.

1. Push the repository to GitHub.
2. Import the repo into Vercel.
3. Deploy — no environment variables required (the app is stateless).

The `vercel.json` configures:

- Function `maxDuration: 60` (within Vercel Hobby tier limits).
- A rewrite from `/image/(.*)` to the serverless function at `/api/image`.
- Static serving of `public/index.html` at `/`.

To deploy via the Vercel CLI:

```bash
vercel --prod
```

## Local development

```bash
npm install        # no runtime deps, but ensures Node version is OK
npm test           # run the test suite (mocked upstream, no real API keys)
npx vercel dev     # local dev server on http://localhost:3000
```

## Testing

```bash
npm test
```

The test suite uses Node's built-in `node:test` runner and a local mock HTTP server. **No real API keys are used.** No real upstream providers are contacted. The tests cover:

- URL parsing & prompt decoding (URL-encoded, UTF-8)
- API URL validation (scheme rejection: `javascript:`, `file:`, `data:`, `ftp:`)
- Request translation (width/height → size, quality, seed, model, reference images)
- Parameter validation (dimensions, seed, reference image count)
- SSRF protection (localhost, 127.0.0.1, 169.254.169.254, 10.x, 172.16/12, 192.168/16, 100.64/10, ::1, fe80::, fc00::, IPv4-mapped IPv6, cross-origin redirect blocking)
- Upstream `data[0].url` response (byte proxying + Content-Type passthrough)
- Upstream `data[0].b64_json` response (base64 decoding + MIME detection)
- Upstream error mapping (401/403/429/500/400 → 401/403/429/502/502)
- Authorization handling (Bearer forwarding, no key in errors/headers)
- Reference-image parsing (pipe-separated, single, empty)
- Timeouts (504 on upstream timeout)
- Content-Type detection (PNG/JPEG/WebP magic bytes)
- Error sanitization (sk- tokens, Bearer tokens, length truncation)
- `<img src>` compatibility (real PNG bytes returned, correct Content-Type, Cache-Control)

## Limitations

- This proxy only supports `/images/generations`. It does **not** implement `/images/edits`. Reference images are forwarded as extension fields and may be rejected by upstreams that don't support them.
- The API key is part of the URL. If the URL leaks (e.g. via browser history, server logs, referrer headers), the key leaks with it. Treat generated URLs as secrets.
- Vercel Hobby functions have a 60-second timeout. Very slow upstreams may hit this limit and return `504`.
- The proxy follows up to 4 redirects when fetching the upstream URL or the returned image URL.

## License

MIT
