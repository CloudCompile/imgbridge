// ============================================================
// Universal Image URL — /image/{prompt}
// ------------------------------------------------------------
// Translates a GET /image/{prompt}?... request into an
// OpenAI-compatible POST {api}/images/generations call, then
// proxies the returned image bytes back to the client.
//
// The response is a real image (correct Content-Type, raw
// bytes), so the URL can be used directly as:
//
//   <img src="https://DOMAIN/image/a%20cat?api=...&key=...">
//
// State-free. No database. No credential storage.
// ============================================================

import { lookup as dnsLookup } from 'node:dns/promises';

// ------------------------------------------------------------
// Limits — keep requests sane for Vercel serverless runtime.
// ------------------------------------------------------------
const LIMITS = {
  MAX_PROMPT_LEN: 4000,
  MAX_URL_LEN: 8192,
  MIN_DIM: 64,
  MAX_DIM: 4096,
  DEFAULT_DIM: 1024,
  MAX_REF_IMAGES: 5,
  MAX_REF_URL_LEN: 2048,
  UPSTREAM_TIMEOUT_MS: 55_000, // under Vercel 60s function limit
  MAX_REDIRECTS: 4,
};

// ------------------------------------------------------------
// Custom error classes so we can distinguish SSRF / abort
// errors from generic fetch failures.
// ------------------------------------------------------------
class SafeError extends Error {
  constructor(status, message) {
    super(message);
    this.status = status;
  }
}
class SsrfError extends SafeError {
  constructor(message = 'Blocked unsafe upstream host') {
    super(400, message);
  }
}

// ------------------------------------------------------------
// IPv4 / IPv6 private-IP checks for SSRF protection.
// We block: loopback, private, link-local, CGNAT, TEST-NETs,
// cloud metadata endpoints, IPv6 ULA, IPv6 link-local, and
// IPv4-mapped IPv6 that maps to private IPv4.
// ------------------------------------------------------------
const IPV4_PRIVATE_RANGES = [
  ['0.0.0.0', 8],          // 0.0.0.0/8          "this host"
  ['10.0.0.0', 8],         // 10.0.0.0/8         private
  ['100.64.0.0', 10],      // 100.64.0.0/10      CGNAT
  ['127.0.0.0', 8],        // 127.0.0.0/8        loopback
  ['169.254.0.0', 16],     // 169.254.0.0/16     link-local + cloud metadata
  ['172.16.0.0', 12],      // 172.16.0.0/12      private
  ['192.0.0.0', 24],       // 192.0.0.0/24       reserved
  ['192.0.2.0', 24],       // 192.0.2.0/24       TEST-NET-1
  ['192.168.0.0', 16],     // 192.168.0.0/16     private
  ['198.18.0.0', 15],      // 198.18.0.0/15      benchmarking
  ['198.51.100.0', 24],    // 198.51.100.0/24    TEST-NET-2
  ['203.0.113.0', 24],     // 203.0.113.0/24     TEST-NET-3
  ['224.0.0.0', 4],        // 224.0.0.0/4        multicast
  ['240.0.0.0', 4],        // 240.0.0.0/4        reserved
];

function ipv4ToInt(ip) {
  const parts = ip.split('.');
  if (parts.length !== 4) return null;
  let n = 0;
  for (const p of parts) {
    if (!/^\d+$/.test(p)) return null;
    const v = Number(p);
    if (v < 0 || v > 255) return null;
    n = (n * 256) + v;
  }
  return n >>> 0;
}

function inCidr(ipInt, baseStr, bits) {
  const baseInt = ipv4ToInt(baseStr);
  if (baseInt === null) return false;
  const mask = bits === 0 ? 0 : (0xFFFFFFFF << (32 - bits)) >>> 0;
  return (ipInt & mask) === (baseInt & mask);
}

function isPrivateIPv4(ip) {
  const ipInt = ipv4ToInt(ip);
  if (ipInt === null) return false;
  for (const [base, bits] of IPV4_PRIVATE_RANGES) {
    if (inCidr(ipInt, base, bits)) return true;
  }
  return false;
}

function isPrivateIPv6(ip) {
  const lower = ip.toLowerCase().replace(/^\[|\]$/g, '');
  if (lower === '::1') return true;                                  // loopback
  if (lower.startsWith('fc') || lower.startsWith('fd')) return true; // ULA fc00::/7
  if (lower.startsWith('fe8') || lower.startsWith('fe9') ||
      lower.startsWith('fea') || lower.startsWith('feb')) return true; // link-local fe80::/10
  if (lower.startsWith('ff')) return true;                           // multicast
  // IPv4-mapped IPv6: ::ffff:a.b.c.d
  const m = lower.match(/^(?:0*:)*ffff:(\d+\.\d+\.\d+\.\d+)$/);
  if (m && isPrivateIPv4(m[1])) return true;
  // IPv4-compatible IPv6: ::a.b.c.d
  const m2 = lower.match(/^(?:0*:)*0{0,4}0{0,4}0{0,4}0{0,4}0{0,4}(\d+\.\d+\.\d+\.\d+)$/);
  if (m2 && isPrivateIPv4(m2[1])) return true;
  // :: (unspecified)
  if (lower === '::' || lower === '0:0:0:0:0:0:0:0') return true;
  return false;
}

/** Returns true if host (IP literal or 'localhost') is private/internal. */
export function isPrivateHost(host) {
  if (!host) return true;
  const h = host.replace(/^\[|\]$/g, '').toLowerCase();
  if (h === 'localhost' || h.endsWith('.localhost')) return true;
  if (/^\d+\.\d+\.\d+\.\d+$/.test(h)) return isPrivateIPv4(h);
  if (h.includes(':')) return isPrivateIPv6(h);
  return false; // hostname — must resolve & check
}

/**
 * Resolves hostname and rejects if any resolved IP is private/internal.
 * Throws SsrfError on unsafe or unresolvable hosts.
 *
 * NOTE: process.env.UNIVERSAL_IMAGE_URL_ALLOW_LOCALHOST is a TEST-ONLY
 * escape hatch that bypasses SSRF checks so the test suite can use a
 * local mock upstream. It must NEVER be set in production.
 */
export async function assertPublicHost(hostname) {
  if (process.env.UNIVERSAL_IMAGE_URL_ALLOW_LOCALHOST === '1') {
    return;
  }
  if (isPrivateHost(hostname)) {
    throw new SsrfError('Blocked private/internal host');
  }
  let addrs;
  try {
    addrs = await dnsLookup(hostname, { all: true });
  } catch {
    throw new SsrfError('DNS resolution failed');
  }
  if (!addrs || addrs.length === 0) {
    throw new SsrfError('DNS returned no results');
  }
  for (const a of addrs) {
    if (isPrivateHost(a.address)) {
      throw new SsrfError('Resolved to private/internal address');
    }
  }
}

// ------------------------------------------------------------
// safeFetch — fetch with SSRF protection + manual redirect
// validation. Authorization header is dropped on cross-origin
// redirects so credentials never leak to a third party.
// ------------------------------------------------------------
export async function safeFetch(rawUrl, init = {}, opts = {}) {
  const maxRedirects = opts.maxRedirects ?? LIMITS.MAX_REDIRECTS;
  const timeoutMs = opts.timeoutMs ?? LIMITS.UPSTREAM_TIMEOUT_MS;

  let currentUrl = rawUrl;
  let currentInit = init;
  const visited = new Set();

  for (let hop = 0; hop <= maxRedirects; hop++) {
    let u;
    try {
      u = new URL(currentUrl);
    } catch {
      throw new SsrfError('Invalid URL');
    }
    if (u.protocol !== 'http:' && u.protocol !== 'https:') {
      throw new SsrfError('Blocked non-http(s) scheme');
    }
    await assertPublicHost(u.hostname);

    const key = u.origin + u.pathname;
    if (visited.has(key)) {
      throw new SsrfError('Redirect loop');
    }
    visited.add(key);

    const signal = timeoutMs
      ? AbortSignal.timeout(timeoutMs)
      : undefined;
    let res;
    try {
      res = await fetch(currentUrl, { ...currentInit, redirect: 'manual', signal });
    } catch (e) {
      if (e && (e.name === 'TimeoutError' || e.name === 'AbortError')) {
        throw new SafeError(504, 'Upstream timeout');
      }
      throw new SafeError(504, 'Upstream connection failed');
    }

    if (res.status >= 300 && res.status < 400) {
      const loc = res.headers.get('location');
      if (!loc) throw new SsrfError('Redirect without Location header');
      const nextUrl = new URL(loc, currentUrl).toString();
      const nextU = new URL(nextUrl);
      const curU = new URL(currentUrl);
      if (nextU.hostname !== curU.hostname || nextU.port !== curU.port) {
        // Cross-origin redirect — drop Authorization.
        if (currentInit && currentInit.headers) {
          const headers = new Headers(currentInit.headers);
          headers.delete('authorization');
          currentInit = { ...currentInit, headers };
        }
      }
      currentUrl = nextUrl;
      continue;
    }
    return res;
  }
  throw new SsrfError('Too many redirects');
}

// ------------------------------------------------------------
// Helpers
// ------------------------------------------------------------
function parseDim(raw, fallback) {
  if (raw === null || raw === undefined || raw === '') return fallback;
  const n = Number(raw);
  if (!Number.isInteger(n) || n < LIMITS.MIN_DIM || n > LIMITS.MAX_DIM) {
    throw new SafeError(400, `Invalid dimension: ${raw}`);
  }
  return n;
}

function parseSeed(raw) {
  if (raw === null || raw === undefined || raw === '') return null;
  const n = Number(raw);
  if (!Number.isInteger(n) || n < 0 || n > Number.MAX_SAFE_INTEGER) {
    throw new SafeError(400, 'Invalid seed');
  }
  return n;
}

function detectMime(buf) {
  if (!buf || buf.length < 4) return null;
  if (buf[0] === 0x89 && buf[1] === 0x50 && buf[2] === 0x4e && buf[3] === 0x47) return 'image/png';
  if (buf[0] === 0xff && buf[1] === 0xd8 && buf[2] === 0xff) return 'image/jpeg';
  if (buf[0] === 0x52 && buf[1] === 0x49 && buf[2] === 0x46 && buf[3] === 0x46 &&
      buf.length >= 12 && buf[8] === 0x57 && buf[9] === 0x45 && buf[10] === 0x42 && buf[11] === 0x50) {
    return 'image/webp';
  }
  if (buf[0] === 0x47 && buf[1] === 0x49 && buf[2] === 0x46 && buf[3] === 0x38) return 'image/gif';
  return null;
}

/** Strip anything that looks like a key, URL with creds, or stack trace. */
function sanitizeUpstreamError(text) {
  if (!text) return 'Upstream error';
  let s = String(text).slice(0, 500);
  s = s.replace(/(sk-[A-Za-z0-9_\-]{6,})[A-Za-z0-9_\-]*/g, 'sk-***');
  s = s.replace(/(Bearer\s+)[A-Za-z0-9_\-\.]+/gi, '$1***');
  s = s.replace(/(password=)[^&\s"']+/gi, '$1***');
  s = s.replace(/(key=)[^&\s"']+/gi, '$1***');
  s = s.replace(/at\s+[^\n]+/g, '').trim();
  if (!s) return 'Upstream error';
  return s.slice(0, 300);
}

function errorResponse(status, message) {
  return new Response(JSON.stringify({ error: { code: status, message } }), {
    status,
    headers: {
      'Content-Type': 'application/json; charset=utf-8',
      'Cache-Control': 'no-store',
      'X-Content-Type-Options': 'nosniff',
    },
  });
}

/**
 * Build the upstream JSON request body from URL parameters.
 * Only sends fields appropriate for an OpenAI-compatible
 * /images/generations endpoint. Reference-image fields are
 * added by an explicit adapter so it can be swapped or removed.
 */
export function buildRequestBody(params) {
  const body = {
    prompt: params.prompt,
    size: `${params.width}x${params.height}`,
  };
  if (params.model) body.model = params.model;
  if (params.quality) body.quality = params.quality;
  if (params.seed !== null && params.seed !== undefined) body.seed = params.seed;

  // ---- Reference-image adapter -----------------------------
  // Different OpenAI-compatible upstreams accept reference
  // images through /images/generations differently. We expose
  // both `image` (single) and `images` (array) as extension
  // fields. If an upstream does NOT support reference images,
  // it will reject the request — we surface that as a 502.
  if (params.refImages && params.refImages.length > 0) {
    body.image = params.refImages[0];
    body.images = params.refImages.slice();
  }
  return body;
}

/** Parse and validate all incoming parameters. Throws SafeError on bad input. */
export function parseRequest(url) {
  const urlString = (url.pathname || '') + (url.search || '');
  if (urlString.length > LIMITS.MAX_URL_LEN) {
    throw new SafeError(400, 'URL too long');
  }
  const path = url.pathname || '';
  // Accept both /image/{prompt} (rewritten) and /api/image/{prompt} (direct).
  const m = path.match(/^\/(?:api\/)?image\/(.+)$/);
  if (!m) {
    throw new SafeError(404, 'Not found');
  }
  let prompt;
  try {
    prompt = decodeURIComponent(m[1]);
  } catch {
    throw new SafeError(400, 'Prompt is not valid URL-encoded UTF-8');
  }
  if (!prompt) throw new SafeError(400, 'Missing prompt');
  if (prompt.length > LIMITS.MAX_PROMPT_LEN) {
    throw new SafeError(400, 'Prompt too long');
  }

  const q = url.searchParams;
  const api = q.get('api') || '';
  const key = q.get('key') || '';
  if (!api) throw new SafeError(400, 'Missing api parameter');
  if (!key) throw new SafeError(400, 'Missing key parameter');

  let apiUrl;
  try {
    apiUrl = new URL(api);
  } catch {
    throw new SafeError(400, 'Invalid api URL');
  }
  if (apiUrl.protocol !== 'http:' && apiUrl.protocol !== 'https:') {
    throw new SafeError(400, 'Invalid api URL scheme');
  }

  const width = parseDim(q.get('width'), LIMITS.DEFAULT_DIM);
  const height = parseDim(q.get('height'), LIMITS.DEFAULT_DIM);
  const model = q.get('model') || '';
  const quality = q.get('quality') || '';
  const seed = parseSeed(q.get('seed'));

  // Reference images (pipe-separated).
  const imageParam = q.get('image');
  const refImages = imageParam
    ? imageParam.split('|').map((s) => s.trim()).filter(Boolean)
    : [];
  if (refImages.length > LIMITS.MAX_REF_IMAGES) {
    throw new SafeError(400, `Too many reference images (max ${LIMITS.MAX_REF_IMAGES})`);
  }
  for (const r of refImages) {
    if (r.length > LIMITS.MAX_REF_URL_LEN) {
      throw new SafeError(400, 'Reference image URL too long');
    }
    try {
      const ru = new URL(r);
      if (ru.protocol !== 'http:' && ru.protocol !== 'https:') {
        throw new SafeError(400, 'Reference image URL must be http(s)');
      }
    } catch {
      throw new SafeError(400, 'Invalid reference image URL');
    }
  }

  return { prompt, api, key, apiUrl, width, height, model, quality, seed, refImages };
}

/** Build the upstream POST URL from the user-supplied api base. */
export function buildUpstreamUrl(apiUrl) {
  const base = apiUrl.href.endsWith('/')
    ? apiUrl.href.slice(0, -1)
    : apiUrl.href;
  return `${base}/images/generations`;
}

// ------------------------------------------------------------
// Main handler — Node.js (req, res) style for maximum Vercel
// compatibility. All request/response logic stays in the pure
// helpers above so they remain unit-testable.
// ------------------------------------------------------------

function sendError(res, status, message) {
  if (res.headersSent) return;
  res.writeHead(status, {
    'Content-Type': 'application/json; charset=utf-8',
    'Cache-Control': 'no-store',
    'X-Content-Type-Options': 'nosniff',
  });
  res.end(JSON.stringify({ error: { code: status, message } }));
}

function sendImage(res, status, buf, contentType) {
  res.writeHead(status, {
    'Content-Type': contentType,
    'Content-Length': buf.length,
    'Cache-Control': 'public, max-age=3600, s-maxage=86400, immutable',
    'X-Content-Type-Options': 'nosniff',
  });
  res.end(buf);
}

export default async function handler(req, res) {
  try {
    const url = new URL(req.url, 'http://localhost');
    const params = parseRequest(url);
    const upstreamUrl = buildUpstreamUrl(params.apiUrl);
    const body = buildRequestBody(params);

    let upstreamRes;
    try {
      upstreamRes = await safeFetch(upstreamUrl, {
        method: 'POST',
        headers: {
          Authorization: `Bearer ${params.key}`,
          'Content-Type': 'application/json',
          Accept: 'application/json',
        },
        body: JSON.stringify(body),
      });
    } catch (e) {
      if (e instanceof SsrfError || e instanceof SafeError) {
        return sendError(res, e.status, e.message);
      }
      return sendError(res, 504, 'Upstream connection failed');
    }

    if (upstreamRes.status === 401) return sendError(res, 401, 'Upstream authentication failed');
    if (upstreamRes.status === 403) return sendError(res, 403, 'Upstream authorization failed');
    if (upstreamRes.status === 429) return sendError(res, 429, 'Upstream rate limit');
    if (upstreamRes.status >= 500) return sendError(res, 502, 'Upstream server error');
    if (!upstreamRes.ok) {
      const txt = await upstreamRes.text().catch(() => '');
      return sendError(res, 502, sanitizeUpstreamError(txt) || 'Upstream rejected request');
    }

    let json;
    try {
      json = await upstreamRes.json();
    } catch {
      return sendError(res, 502, 'Upstream returned non-JSON response');
    }
    const item = json && Array.isArray(json.data) && json.data[0] ? json.data[0] : null;
    if (!item) {
      return sendError(res, 502, 'Upstream returned no image data');
    }

    // Case A: data[0].url — fetch & proxy the image bytes.
    if (item.url) {
      let imgRes;
      try {
        imgRes = await safeFetch(item.url, { method: 'GET' });
      } catch (e) {
        if (e instanceof SsrfError) {
          return sendError(res, 502, 'Image URL blocked by SSRF protection');
        }
        return sendError(res, 502, 'Failed to fetch generated image');
      }
      if (!imgRes.ok) {
        return sendError(res, 502, `Image fetch failed (${imgRes.status})`);
      }
      const buf = Buffer.from(await imgRes.arrayBuffer());
      const contentType = (imgRes.headers.get('content-type') || '').split(';')[0].trim()
        || detectMime(buf) || 'image/png';
      return sendImage(res, 200, buf, contentType);
    }

    // Case B: data[0].b64_json — decode & return.
    if (item.b64_json) {
      let buf;
      try {
        buf = Buffer.from(item.b64_json, 'base64');
      } catch {
        return sendError(res, 502, 'Failed to decode base64 image');
      }
      const contentType = (item.content_type || item.mime_type || '').split(';')[0].trim()
        || detectMime(buf) || 'image/png';
      return sendImage(res, 200, buf, contentType);
    }

    return sendError(res, 502, 'Upstream returned no usable image');
  } catch (e) {
    if (e instanceof SafeError) {
      return sendError(res, e.status, e.message);
    }
    // Never leak stack traces or internals.
    return sendError(res, 500, 'Internal error');
  }
}

// errorResponse (defined above) is retained for backward-compat with
// tests/consumers that imported it; the handler itself uses sendError/sendImage.

export { errorResponse, sendError, sendImage, sanitizeUpstreamError, detectMime, LIMITS, SafeError, SsrfError };
