# Remote HTTP protocol v1.0

The headless native process owns the session. This API is separate from the desktop control channel, MCP and the standalone browser app. T04 exposes authenticated discovery and cached state; it does not expose a modelling command dispatcher, a writer lease or a browser bundle.

## Start and authenticate

```sh
solidcraft --serve --workspace /absolute/private/workspace --listen 127.0.0.1:8080
```

On supported Unix hosts the server creates `.solidcraft-server/http.token` inside the private workspace. It writes 32 bytes of OS randomness as 64 lowercase hex characters, grants access only to the current user, and keeps an existing valid token across restarts without replacing it. `--token-file PATH` reads an existing regular file owned by the current user with mode `0400` or `0600`; it never creates or overwrites that file. A file may end with one newline. Symlinks and unsafe permissions are refused. The startup output gives the path, not the credential.

Read the token from that file locally and paste it into the trusted client. Send it only in `Authorization: Bearer <token>`. Never send it in an address, query, fragment, cookie or request body. The browser bundle in T06 will use tab storage for the bearer, and keep writer credentials separately in memory. Until then, use a local HTTP client that can supply an Authorization header without putting the secret in shell history or a trace.

For remote access, forward a loopback port, for example `ssh -L 127.0.0.1:8090:127.0.0.1:8080 user@server`, and use the `http://127.0.0.1:8090` origin. Do not expose this service through a public bind or reverse proxy. The request must have one `Host` naming `localhost` or a numeric loopback address, with an optional port. If `Origin` is present, it must be `http` with the same host and effective port as `Host` (default 80). A different loopback spelling is still a different origin. The port is not compared with the native listener's port. Requests without `Origin`, including ordinary same-origin GETs, are allowed. There is no CORS, cross-origin embedding, WebSocket upgrade or cookie authentication.

## Routes

| Method and path | T04 behaviour |
|---|---|
| `GET /api/v1/handshake` | Returns `protocol_version`, `server_epoch`, `asset_build_id` and supported capabilities. No embedded assets means a null build ID. Mutation capabilities are false. |
| `GET /api/v1/state` | Reads the last completed state from the native owner's cache, including process/document ID, revision, lifecycle and persistence. No scene/snapshot is advertised until T05 publishes immutable resources. |
| `POST /api/v1/operations` | Reserves the operation submission route. Validates the versioned request; does not reserve a sequence, enqueue work or dispatch an action. |
| `POST /api/v1/writer-lease` | Reserves acquire, resume, takeover and release. No leases are issued or changed. |
| `GET /api/v1/operations/{id}` | Reserves operation status. No remote operations exist in T04. |
| `GET /api/v1/snapshots/{id}`, `GET /api/v1/scenes/{id}` | Reserve reads by exact immutable ID. No resources are published in T04. |

Every API path, including unknown routes and unsupported methods, requires the bearer. API responses are never cached. Non-API paths use a separate static asset allowlist, not the working directory, workspace or token directory. Until T06 supplies assets, those paths return not found. The eventual entry document must not be cached; only fingerprinted assets may be immutable. The served browser client must use a distinct origin from the standalone browser app and must not install a service worker.

## Wire and refusal rules

The shared Rust wire types are in `crates/remote-protocol/src/wire.rs`. JSON counters and counter-based IDs are canonical decimal strings (for example `"9007199254740993"`); protocol major/minor numbers are small JSON integers. IDs are not filesystem paths. The process epoch changes on restart. A client must compare major and actual asset build before rendering/editing; an absent or different bundle is not considered compatible. A document revision is not a snapshot or scene ID. The client must only use resources named by its installed coherent snapshot.

Operation and lease requests carry the client's version, build identity and server epoch. An operation also carries writer ownership, sequence, document identity and revision, snapshot identity, and a typed action. The service accepts only explicitly supported actions; there is no generic command, script, plugin or path argument. A transport refusal contains a stable code, a bounded message and `"admitted": false`; it never includes input or credentials. This means no work was admitted for that request, not that an older operation with the same ID could not have run after T08 activates admission. Admitted operation outcomes are a separate contract and report model, presentation and persistence independently. Neither a disconnect nor a poll timeout implies cancellation or rollback.

Control bodies require unencoded JSON and are capped at 1 MiB, including when chunked. The server caps HTTP headers at 16 KiB and 32 fields, allows 10 seconds each to read headers and a control body, and closes connections after a response or after 30 seconds. At most 16 connections can handle requests; excess connections are closed without reading their requests. Wrong types, malformed UTF-8/JSON, unknown request fields and unsupported actions produce bounded refusals. Framing that cannot be parsed as HTTP may be rejected before the application can return a protocol reply.

Native `WakeAfter` effects never cross the wire. Focus, menu and tool/module close effects identify their originating snapshot and instance and can be associated with an operation. Apply a current effect once in that presentation instance; ignore stale/repeated delivery and do not replay transient effects on a fresh attach. A presentation close never shuts down the native server.
