# ADR-0002: HTTP Representation Identity and Resume Validation

- **Status:** Accepted (Validation against `testserver/` required in Phase 0 Gate 1)

## Context
Resuming or splitting a partial download based only on URL, filename, or `Content-Length` can silently splice bytes from two different server file versions of identical byte length, corrupting the final file (`I-04`).

## Decision
1. Enforce RFC 9110 strong representation identity checks (`ETag`, `Last-Modified`, `If-Range`); weak `ETag`s (`W/...`) MUST NOT be used with `If-Range`.
2. Disable automatic decompression and send `Accept-Encoding: identity` so server offsets map 1:1 to `.part` offsets; reject ranged mode if an unexpected `Content-Encoding` is returned.
3. Enforce strict response validation before writing any byte:
   - `206`: verify matching starting offset and consistent total length.
   - `200` on ranged resume: never append; restart from offset 0 or fall back to single-stream.
   - `416`: revalidate representation and local completion.
   - Missing trustworthy validator or changed strong `ETag`: invalidate segments/restart or run conservative single-stream.
4. Expired URL refreshes may retain `.part` data only when the replacement URL proves equivalent strong representation identity.
5. Start with `reqwest::Client::http1_only()` cached per network profile behind a transport capability trait so HTTP/2 and HTTP/3 can be evaluated in v1.x.

## Alternatives Considered
- **Accept `Content-Length`-only resume:** Unacceptable silent corruption risk when files are replaced in place with identical sizes.
- **Raw `hyper` client from Day 1:** Unnecessary proxy/redirect/TLS reimplementation before bottlenecks are measured.

## Consequences
- Servers lacking strong validators safely fall back to restart or single-stream instead of corrupting files.
- Separate TCP connections per HTTP/1.1 segment are verified deterministically.

## Validation Requirements
- Phase 0 Gate 1: Automated suite against `testserver/` covering `200`, `206` offset/total mismatches, `416`, changed validators, weak ETags, unexpected encodings, and $N$-segments = $N$-TCP-connections.
