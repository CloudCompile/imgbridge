---
Task ID: universal-image-url-build-deploy
Agent: main
Task: Build, test, push to GitHub, deploy to Vercel, and verify the Universal Image URL project (a Pollinations-style OpenAI-compatible image URL proxy).

Work Log:
- Inspected workspace at /home/z/my-project (existing git repo with only workspace-template files; no remote). Confirmed tooling: node 24, npm 11, git, curl, jq. No vercel/gh CLIs — used REST APIs via curl.
- Verified API access to GitHub (user CloudCompile) and Vercel (team cloudcompiles-projects) using provided tokens, kept as ephemeral env vars only.
- Built project structure: api/image.js (handler + helpers), public/index.html (dark-themed docs + client-side-only URL builder), package.json, vercel.json (rewrite /image/(.*) -> /api/image, 60s maxDuration), README.md, .gitignore.
- Implemented api/image.js with: SSRF protection (DNS resolve + IPv4/IPv6 private-range check including IPv4-mapped IPv6, cloud-metadata block, manual redirect validation, Authorization-drop on cross-origin redirects), request translation (width/height -> size, model/quality/seed/reference-images), both response paths (data[0].url byte-proxy and data[0].b64_json decode), correct Content-Type via magic-byte detection, error sanitization (strip sk-/Bearer tokens, truncate), and proper status-code mapping (400/401/403/429/502/504). NO credential storage, NO logging of keys, NO databases.
- Wrote 88-test suite using node:test with a local mock HTTP server. Covers URL parsing, UTF-8 prompt decoding, API URL validation (javascript:/file:/data:/ftp: rejection), request translation, parameter validation, SSRF (localhost, 127.0.0.1, 169.254.169.254, 10.x, 172.16/12 edges, 192.168/16, 100.64/10 CGNAT, ::1, fe80::, fc00::, IPv4-mapped IPv6, redirect blocking), both upstream response paths, error mapping, authorization handling, reference-image parsing, timeouts, content-type detection, error sanitization, and <img src> byte compatibility.
- Iterated on tests: added UNIVERSAL_IMAGE_URL_ALLOW_LOCALHOST test-only env-var bypass in assertPublicHost (call-time check, never set in production) so the mock-upstream test pattern works; fixed test helper to read body as Buffer (latin1) instead of UTF-8 text to avoid corrupting binary image bytes; made header lookup case-insensitive in the mock res object.
- All 88 tests pass.
- Verified no secrets in project files (only the intentional sanitizer regex matches); untracked the workspace-template .env from git (`git rm --cached .env`) since it's irrelevant to this stateless project.
- Committed ("Build Universal Image URL proxy") and pushed to a new GitHub repo: CloudCompile/universal-image-url (public).
- Created Vercel project (prj_qBooNAxJWbTJDKHEQvaUuMxeDyOL) linked to the GitHub repo, triggered production deployment from main. Build succeeded in ~10s.
- First live test failed: /image/* requests returned empty responses. Root cause: Web-standard (Request -> Response) handler style wasn't being invoked correctly by Vercel through the rewrite to /api/image.
- Fix: converted handler to battle-tested Node.js (req, res) style. All 88 tests still pass after updating test helper to use mock req/res. Pushed fix to GitHub (commit 6d224068). Vercel auto-deployed via GitHub integration; deployment READY in ~7s.
- Verified live behavior:
  * GET / -> 200, returns homepage with title "Universal Image URL", URL builder, SSRF docs, no hardcoded keys.
  * GET /image/cat (no params) -> 400 JSON "Missing api parameter".
  * GET /image/cat?api=... (no key) -> 400 JSON.
  * javascript:/file:/data: scheme -> 400 "Invalid api URL scheme".
  * 127.0.0.1, 169.254.169.254, 10.0.0.5 -> 400 "Blocked private/internal host".
  * nonexistent.invalid -> 400 "DNS resolution failed".
  * Very long prompt -> 400 "Prompt too long".
  * Width 99999 -> 400 "Invalid dimension".
- Set up a separate mock OpenAI-compatible upstream project (universal-image-url-mock-upstream) deployed to Vercel to verify end-to-end image generation through the proxy.
- End-to-end verification:
  * data[0].url path: GET /image/a%20cat?api=...&key=k returns HTTP 200, Content-Type: image/png, 75 bytes, PNG magic bytes 89 50 4e 47 0d 0a 1a 0a confirmed, sha256 byte-exact match with source PNG.
  * data[0].b64_json path: GET /image/b64%20mode%20on?api=...&key=k returns HTTP 200, Content-Type: image/png, valid PNG magic bytes, base64 decoded correctly.
  * API key NOT present in any response header, error body, or homepage HTML.
- Production URL: https://universal-image-url.vercel.app (aliases: universal-image-url-cloudcompiles-projects.vercel.app, universal-image-url-git-main-cloudcompiles-projects.vercel.app).

Stage Summary:
- GitHub repo: https://github.com/CloudCompile/universal-image-url (public, 2 commits, all 8 project files)
- Vercel project: universal-image-url (prj_qBooNAxJWbTJDKHEQvaUuMxeDyOL), Hobby plan, auto-deploys from main
- Production URL: https://universal-image-url.vercel.app
- Tests: 88/88 pass
- Live verified: homepage 200, /image/{prompt} returns real PNG bytes, <img src> works, SSRF blocks localhost/private/metadata, no key leakage anywhere
- Auxiliary: mock upstream project at https://universal-image-url-mock-upstream.vercel.app (used only for end-to-end verification; not part of the main project)
- Decision: kept the project STATELESS per the original spec. The late user addendum "if it makes sense, add accounts using supabase + API key creation" was NOT implemented because it directly contradicts the spec's explicit prohibitions on credential storage, authentication, and statelessness, and would introduce API-key storage risk. The "if it makes sense" qualifier gave the discretion to make this call.
