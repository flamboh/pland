# Cloudflare Drop API research

Research date: 2026-07-11. Primary sources only.

## Conclusion

Cloudflare Drop does **not currently have a documented public API**. Cloudflare documents Drop as a browser-based folder/ZIP uploader, and documents `wrangler deploy --temporary` as the supported agent/CLI route. The Drop web app does call publicly reachable Cloudflare endpoints, but its provisioning and claim-token upload routes are absent from Cloudflare's API reference and OpenAPI-derived SDK surface. They should be treated as **undocumented browser/internal APIs**, not a stable contract for `pland`.

There are three distinct layers:

1. **Documented public API:** authenticated Workers Static Assets upload endpoints (`assets-upload-session`, asset payload upload, and Worker script upload). These require a normal Cloudflare account and API token. ([Cloudflare Direct Uploads](https://developers.cloudflare.com/workers/static-assets/direct-upload/), [Create Assets Upload Session API](https://developers.cloudflare.com/api/resources/workers/subresources/scripts/subresources/assets/subresources/upload/methods/create/))
2. **Supported Wrangler abstraction:** `wrangler deploy <directory> --temporary` on Wrangler 4.102.0+. This provisions a short-lived account, uploads the site, and prints live and claim URLs. Cloudflare explicitly recommends this for AI-generated/background-agent deployments. ([Claim deployments docs](https://developers.cloudflare.com/workers/platform/claim-deployments/), [Wrangler deploy reference](https://developers.cloudflare.com/workers/wrangler/commands/workers/#deploy))
3. **Undocumented Drop/browser API:** the shipped JavaScript at [cloudflare.com/drop](https://www.cloudflare.com/drop/) reveals provisioning, proof-of-work, claim-token upload, and standard Workers API calls. These endpoints are callable by the browser without pre-existing credentials, but Cloudflare has not documented them as a supported API. ([official Drop application bundle inspected 2026-07-11](https://www.cloudflare.com/_summon/assets/index-D79nefMC.js), [official UploadStage bundle](https://www.cloudflare.com/_summon/assets/UploadStage-Chaz4kJE.js))

The safest first implementation in Rust is to shell out to a pinned Wrangler version and parse its labeled output. A native Rust implementation of the undocumented flow is technically possible from the exposed sources, but would couple `pland` to an unversioned internal protocol and require handling secret account/claim credentials correctly.

## What Cloudflare officially documents

Cloudflare's Drop announcement says users upload a folder or ZIP of HTML, CSS, JavaScript, images, and fonts and receive a live preview for one hour, which can be claimed into a Cloudflare account. It describes only the browser UI and does not publish an API or `wrangler drop` command. ([Workers changelog, Cloudflare Drop, 2026-07-08](https://developers.cloudflare.com/changelog/product/workers/#2026-07-08))

The separately documented temporary-account feature exposes this behavior through:

```sh
npx wrangler deploy ./site --temporary
```

Wrangler creates or reuses a temporary preview account, deploys to a public `workers.dev` URL, and prints a claim URL. If unclaimed, the account and resources are deleted after 60 minutes. Cloudflare says claim URLs grant account ownership and must be treated as sensitive. ([Claim deployments docs](https://developers.cloudflare.com/workers/platform/claim-deployments/))

Cloudflare's API reference contains the normal Workers Static Assets endpoints, but no `provisioning/previews`, Drop, or claim-token deployment resource. The normal API requires an API token (preferred) or global API key with Workers Scripts Write permission. ([Cloudflare API overview](https://developers.cloudflare.com/api/overview/), [Workers API](https://developers.cloudflare.com/api/resources/workers/), [Create Assets Upload Session API](https://developers.cloudflare.com/api/resources/workers/subresources/scripts/subresources/assets/subresources/upload/methods/create/))

## Undocumented Drop/browser protocol

The following is observable in Cloudflare's own currently shipped browser code. It is evidence of implementation, **not a support guarantee**.

### 1. Obtain and solve a provisioning challenge

```http
POST https://api.cloudflare.com/client/v4/provisioning/previews/challenge
Content-Type: application/json

{}
```

The response's `result` contains:

```json
{
  "challengeToken": "...",
  "seed": "<base64url, exactly 32 decoded bytes>",
  "k": 8000,
  "g": 2000
}
```

`k` and `g` vary; the example values are the service's approximate upper range stated in Wrangler source, not fixed response values. Wrangler caps accepted work at `k * g <= 64,000,000`. ([workers-auth temporary provisioning source](https://github.com/cloudflare/workers-sdk/blob/cbdd10777650ceb659e9e41ec858cb313a3dd47a/packages/workers-auth/src/temporary.ts), [proof-of-work source](https://github.com/cloudflare/workers-sdk/blob/cbdd10777650ceb659e9e41ec858cb313a3dd47a/packages/workers-auth/src/pow.ts))

The proof is an inherently sequential SHA-256 chain:

- Decode `seed` as base64url and compute `h0 = SHA256(seed)`.
- For each of `k` segments, compute `g` successive `SHA256(previous_hash)` operations.
- Record `h0` plus the hash at every segment boundary: `k + 1` 32-byte checkpoints.
- Concatenate checkpoints and encode with **standard base64** as `solution.checkpoints`.

Cloudflare's Wrangler implementation explicitly says it cannot be parallelized. A native Rust version can implement this with a SHA-256 crate, but the CPU cost is intentionally nontrivial and the protocol can change. ([proof-of-work source](https://github.com/cloudflare/workers-sdk/blob/cbdd10777650ceb659e9e41ec858cb313a3dd47a/packages/workers-auth/src/pow.ts))

### 2. Provision the temporary account

Drop sends:

```http
POST https://api.cloudflare.com/client/v4/provisioning/previews
Content-Type: application/json

{
  "client": "web",
  "source": "drop",
  "termsOfService": "https://www.cloudflare.com/terms/",
  "privacyPolicy": "https://www.cloudflare.com/privacypolicy/",
  "acceptTermsOfService": "yes",
  "challengeToken": "...",
  "solution": { "checkpoints": "<standard-base64>" }
}
```

Wrangler uses the same endpoint and proof body but currently omits `client` and `source`. Both clients require affirmative terms acceptance. ([official Drop application bundle](https://www.cloudflare.com/_summon/assets/index-D79nefMC.js), [Wrangler temporary provisioning source](https://github.com/cloudflare/workers-sdk/blob/cbdd10777650ceb659e9e41ec858cb313a3dd47a/packages/workers-auth/src/temporary.ts))

The response contains two credential groups:

```json
{
  "result": {
    "account": {
      "id": "...",
      "name": "...",
      "apiToken": "...",
      "tokenId": "...",
      "expiresAt": "..."
    },
    "claim": {
      "token": "...",
      "url": "https://dash.cloudflare.com/claim-preview?claimToken=...",
      "expiresAt": "..."
    }
  }
}
```

Wrangler validates `account.id`, `account.name`, `account.apiToken`, `account.expiresAt`, `claim.url`, and `claim.expiresAt`, then caches the sensitive account token. Drop additionally consumes `claim.token`. ([Wrangler temporary provisioning source](https://github.com/cloudflare/workers-sdk/blob/cbdd10777650ceb659e9e41ec858cb313a3dd47a/packages/workers-auth/src/temporary.ts), [official Drop application bundle](https://www.cloudflare.com/_summon/assets/index-D79nefMC.js))

### 3. Register and upload static assets

Drop generates a script name `drop-<first 12 chars of a UUID>` and uses the temporary account API token as a normal Bearer token:

```http
POST /client/v4/accounts/{account_id}/workers/scripts/{script_name}/assets-upload-session
Authorization: Bearer {temporary_api_token}
Content-Type: application/json

{"manifest": {"/index.html": {"hash": "...", "size": 1234}}}
```

This endpoint is documented. Its response contains an upload JWT plus `buckets`, which list hashes that need uploading. The documented JWT lifetime is one hour. ([Cloudflare Direct Uploads](https://developers.cloudflare.com/workers/static-assets/direct-upload/), [Create Assets Upload Session API](https://developers.cloudflare.com/api/resources/workers/subresources/scripts/subresources/assets/subresources/upload/methods/create/))

For each bucket, Drop sends multipart fields keyed by hash to:

```http
POST /client/v4/accounts/{account_id}/workers/assets/upload?base64=true
Authorization: Bearer {upload_jwt}
Content-Type: multipart/form-data
```

The file field value is base64 text, not raw file bytes. Each response can supply a new JWT; the last/completion JWT is used in Worker metadata. This upload endpoint and flow are documented. ([Cloudflare Direct Uploads](https://developers.cloudflare.com/workers/static-assets/direct-upload/), [official UploadStage bundle](https://www.cloudflare.com/_summon/assets/UploadStage-Chaz4kJE.js))

Drop computes each asset hash as the first 32 hex characters of SHA-256 over `base64(file_bytes) + file_extension`. This is visible in the current browser bundle and should not be assumed stable beyond the present implementation. ([official UploadStage bundle](https://www.cloudflare.com/_summon/assets/UploadStage-Chaz4kJE.js))

### 4. Claim-authorized preview asset request

The Drop app also posts a multipart payload to this **undocumented** endpoint:

```http
POST https://api.cloudflare.com/client/v4/provisioning/previews/accounts/{account_id}/scripts/{script_name}/assets?base64=true
X-Claim-Token: {claim_token}
Content-Type: multipart/form-data
```

Multipart parts are:

- `metadata`: JSON with compatibility date `2025-05-19`, the completion asset JWT, `not_found_handling: "single-page-application"`, and an `ASSETS` binding.
- `manifest`: the same JSON asset manifest.
- One part per unique asset hash, containing base64 text.

This route and `X-Claim-Token` auth scheme appear only in the shipped Drop code among the primary sources checked; they are not in the Cloudflare API reference. Its exact role is not explained publicly. A direct implementation should not depend on it without Cloudflare confirming it as supported. ([official Drop application bundle](https://www.cloudflare.com/_summon/assets/index-D79nefMC.js), [Cloudflare API reference](https://developers.cloudflare.com/api/))

### 5. Publish and enable the `workers.dev` URL

Drop then uses documented/general Workers endpoints with the temporary API token:

```http
PUT /client/v4/accounts/{account_id}/workers/scripts/{script_name}
Authorization: Bearer {temporary_api_token}
Content-Type: multipart/form-data

metadata={
  "compatibility_date":"2025-05-19",
  "assets": {
    "jwt":"<completion_jwt>",
    "config":{"not_found_handling":"single-page-application"}
  },
  "bindings":[{"name":"ASSETS","type":"assets"}]
}
```

It enables the script subdomain with `POST /accounts/{account_id}/workers/scripts/{script_name}/subdomain`, reads the account subdomain with `GET /accounts/{account_id}/workers/subdomain`, and constructs:

```text
https://{script_name}.{account_subdomain}.workers.dev
```

([official Drop application bundle](https://www.cloudflare.com/_summon/assets/index-D79nefMC.js), [Cloudflare Direct Uploads](https://developers.cloudflare.com/workers/static-assets/direct-upload/))

## Browser-side limits observed

The current Drop UI validates:

- A ZIP or individual file must be at most 25 MiB.
- A non-ZIP folder must contain fewer than 2,000 files (maximum 1,999 under the current `< 2000` check).
- Total input size must be at most 100 MiB.
- `index.html` must be present at the root or one directory below it.
- Requests time out after 30 seconds individually; asset bucket uploads use up to four concurrent workers.

These are client-side Drop checks, not documented API limits. Wrangler temporary-account documentation instead gives Workers Static Assets limits of 1,000 files and 5 MiB per asset. A native client must obey the stricter documented temporary-account limits unless Cloudflare specifies otherwise. ([official Drop application bundle](https://www.cloudflare.com/_summon/assets/index-D79nefMC.js), [official UploadStage bundle](https://www.cloudflare.com/_summon/assets/UploadStage-Chaz4kJE.js), [Claim deployments docs](https://developers.cloudflare.com/workers/platform/claim-deployments/#supported-products-and-limits))

## Implications for a Rust `pland` implementation

### Recommended now: Wrangler subprocess adapter

Use a pinned Wrangler version and invoke `wrangler deploy <staged-directory> --temporary` without a TTY. Capture stdout, extract the labeled `Claim URL:` and deployed `https://…workers.dev` URL, and verify the live URL with an HTTP GET.

Advantages:

- Uses Cloudflare's documented and supported agent path.
- Delegates proof-of-work changes, upload hashing/bucketing, credential caching, terms behavior, and API evolution to Cloudflare.
- Avoids embedding an undocumented claim-token endpoint and temporary API token lifecycle in `pland`.

Costs:

- Requires Node/Wrangler at runtime unless bundled or installed on demand.
- `wrangler deploy` currently lacks JSON output, so parsing is text-based.
- Wrangler's global temporary-account cache should be isolated per `pland` operation/session to avoid cross-process token reuse.

([Claim deployments docs](https://developers.cloudflare.com/workers/platform/claim-deployments/), [Wrangler temporary flag source](https://github.com/cloudflare/workers-sdk/blob/cbdd10777650ceb659e9e41ec858cb313a3dd47a/packages/wrangler/src/core/temporary-commands.ts))

### Native Rust option: experimental, feature-gated

A native client can reproduce the sequence above with an HTTP client, multipart support, SHA-256, base64/base64url, JSON, and ZIP/directory traversal. No browser cookie or OAuth token appears necessary for provisioning; authorization emerges from proof-of-work and explicit terms acceptance, then the returned temporary API and claim tokens.

However, native support should be labeled experimental and kept behind a replaceable provider boundary because:

- Provisioning request/response schemas have no public API contract or OpenAPI-generated models.
- The `X-Claim-Token` upload endpoint is entirely undocumented.
- `client: "web"`, `source: "drop"`, hash construction, metadata compatibility date, timeouts, and asset upload duplication are implementation details that can change with a new hashed JS bundle.
- Claim URLs/tokens and temporary API tokens are credentials. They must never enter logs, telemetry, command histories, or public comments.
- The client must present/record explicit user acceptance of Cloudflare's Terms and Privacy Policy; copying Wrangler's noninteractive behavior has legal/product implications beyond protocol mechanics.
- Abuse controls and temporary-account creation rate limits are intentionally unspecified.

If avoiding Node is a hard requirement, a better supported native path is the documented Workers Static Assets direct-upload API using a user's permanent Cloudflare API token. That loses Drop's accountless experience but provides a stable public contract. ([Cloudflare Direct Uploads](https://developers.cloudflare.com/workers/static-assets/direct-upload/), [Cloudflare API overview](https://developers.cloudflare.com/api/overview/))

## Decision

For `pland` v1, implement Cloudflare temporary publishing through Wrangler. Keep the deployment interface provider-neutral so a native Rust backend can replace it if Cloudflare documents the provisioning API or adds structured Wrangler output. Do not ship a production dependency on the browser-internal Drop endpoints based solely on reverse-reading the current bundle.
