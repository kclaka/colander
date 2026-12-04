# HTTP forwarding and caching

The proxy forwards end-to-end request headers and bodies and uses the configured
upstream authority for Host. Hop-by-hop headers, including fields named by
Connection, are removed in both directions. Cache hits receive the same filtering
as misses, and Colander owns its X-Cache, X-Cache-Policy and X-Mode headers.

Only ordinary GET requests are eligible for shared caching. Authorization,
Cookie, Range, conditional requests, requests with bodies, and request cache
control directives bypass lookup and storage. Responses with Set-Cookie, Vary,
Content-Range, private, no-cache or no-store bypass storage. Vary is conservatively
bypassed until variant-aware keys are implemented. Host and the complete request
URI separate cached representations. Successful unsafe methods invalidate the
GET entry for the requested URI in both policies. An earlier GET can finish for
its caller. The proxy discards that GET's pending cache fill if an intervening
write succeeded. When a policy reload overlaps the write, invalidation applies
to the cache active when the origin returns success.

Concurrent eligible GETs for the same host and URI share one pending origin
fetch. Once it fills the cache, waiting requests look up the entry normally,
receive `X-Cache: HIT`, and count once in each active policy's statistics.
The fetching request receives `X-Cache: MISS`. A successful write wakes waiters
to look up the new generation immediately.

When a response cannot be stored (for example, `Vary`, `no-store`, or an
oversized body), each waiter can forward its own request and apply the usual
admission rules. A canceled fetch allows a waiter to take over. The original
request deadline covers both waiting and forwarding. Requests that bypass cache
lookup go directly to the origin.

The proxy reads directives across repeated `Cache-Control` fields. Quoted
arguments can contain commas and escaped quotes. For example, an extension such
as `note="first, no-cache, last"` carries one value. A separate `no-cache`
directive makes the response ineligible for storage. The proxy uses `s-maxage`,
`max-age`, `Expires`, then the configured default TTL, in that order. The
`Expires` lifetime runs from the origin's `Date` to `Expires`. If `Date` is
absent, the interval starts when the proxy receives the headers.
Malformed or duplicate freshness directives bypass storage. The same applies to
an invalid or repeated `Date`, `Age`, or `Expires` used in the calculation.

The proxy compares the time since the origin's `Date` with the upstream `Age`
plus request transit time and uses the larger value. Reading the body and holding
the entry in cache both consume its remaining lifetime. A hit reports the resulting
`Age` in seconds. [HTTP freshness and age calculations](https://www.rfc-editor.org/rfc/rfc9111.html#section-4.2)

upstream.timeout_ms bounds receiving upstream headers and reading response bodies.
Timeouts before response headers are returned produce 504; a timeout during a
streamed body terminates that body. Non-cacheable responses and responses larger
than max_body_size_bytes stream through without storing the entire body. Candidate
responses are buffered only to the cache limit plus the current HTTP data frame.
