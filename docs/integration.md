# Integrate StreamForge with your application

Make StreamForge a backend dependency. Your own API authenticates users, maps them to a StreamForge tenant, stores job ownership, and enforces the product's source and rate rules. The browser never receives a StreamForge key. A typical lifecycle is **submit → observe → fetch**.

## Minimal HTTP flow

Run in a trusted **Bash** shell on the same host as the loopback API. Set the private tenant key in the shell, keep it out of repository files, and use only a URL you are authorized to download. The example uses curl, jq, and process substitution so the key is not a curl argument.

~~~bash
read -rsp 'StreamForge tenant key: ' STREAMFORGE_API_KEY; printf '\n'
export STREAMFORGE_API_KEY
sf=http://127.0.0.1:8080
sf_api() {
  curl --noproxy '*' --fail-with-body --silent --show-error \
    --header @<(printf 'X-API-Key: %s\n' "${STREAMFORGE_API_KEY:?Set the tenant key}") "$@"
}
read -rp 'Authorized media URL: ' url

# Persist one idempotency key and the same body per logical submission.
# If retrying after an uncertain response, reuse both rather than regenerating them.
submission_id="$(python3 -c 'from uuid import uuid4; print(uuid4())')"
body="$(jq -cn --arg url "$url" '{url:$url,output:"mp4"}')"
job="$(sf_api -H "Idempotency-Key: $submission_id" --json "$body" "$sf/api/v1/jobs" |
  jq -er '.id')"
sf_api "$sf/api/v1/jobs/$job"
~~~

The sample omits a client-specific quality budget. If your app requires one, for example 49,000,000 bytes for a Telegram-like uploader, add `"max_output_bytes": 49000000` to the JSON body **before the first submission**. The effective cap is the smaller of the requested cap and server ceiling. A downgrade explanation may appear in `quality_selection`, and final file size in `artifacts[].bytes`. An estimate is not a promise of availability or final size. A generic integration should omit the cap unless it has its own file limit.

Poll `GET /api/v1/jobs/:id` with a delay and treat `completed`, `failed`, `cancelled` and `expired` as terminal. To receive snapshots and changes instead, open an authenticated SSE stream:

~~~bash
sf_api --no-buffer -H 'Accept: text/event-stream' "$sf/api/v1/jobs/$job/events"
~~~

The first SSE event is a snapshot, not an event replay. Reconnect with the same tenant and read current state. Honor `Retry-After` when present. Cancel pending work with `POST /api/v1/jobs/:id/cancel`, not by disconnecting a polling client. On completion, read the actual artifact ID (typically `media`), then fetch before retention expires:

~~~bash
sf_api "$sf/api/v1/jobs/$job" |
  jq -e '.state == "completed" and any(.artifacts[]; .id == "media")'
# Proceed only after the check above succeeds.
./target/release/streamforge --server "$sf" fetch "$job" --artifact media --out "./streamforge-$job.mp4"
unset STREAMFORGE_API_KEY
~~~

The CLI creates a new file rather than replacing an existing one. The underlying endpoint is `GET /api/v1/jobs/:id/files/:artifact`, with authenticated byte ranges. Apply your own ownership checks before exposing it through your app.

## Next.js App Router

Use the [server-only wrapper](../examples/nextjs/README.md) for enqueue/status in a trusted Route Handler or Server Action. Set `STREAMFORGE_SERVER` and `STREAMFORGE_API_KEY` on the server, never under `NEXT_PUBLIC_`. Point the server at a fixed trusted loopback or protected internal origin; never accept an arbitrary StreamForge origin from a browser. Create a tenant mapping rather than sharing a privileged key with untrusted clients.

An authenticated file/SSE route should:

1. Verify the logged-in user and job ownership against your own state, validate UUID/artifact identifiers, and choose the scoped tenant credential.
2. Fetch the fixed StreamForge endpoint from the server with the tenant header, `redirect: "error"`, `cache: "no-store"`, and a signal tied to the outgoing request. Never send the key in a URL or redirect clients to an upstream private route.
3. Return a streamed `Response(upstream.body, …)` rather than buffering the file. Forward only relevant media/attachment and byte-range headers. For SSE, preserve the event-stream content type, disable ingress buffering and avoid applying a short JSON-request timeout to the stream.

For example, after authentication and ownership checks, a route can pipe an authorized artifact as follows. `origin` and `tenantKey` come from trusted server configuration, and `id` and `artifact` are validated server-side values:

~~~ts
const headers = new Headers({ "X-API-Key": tenantKey });
const range = request.headers.get("Range");
if (range) headers.set("Range", range);
const path = "/api/v1/jobs/" + encodeURIComponent(id) + "/files/" + encodeURIComponent(artifact);
const upstream = await fetch(new URL(path, origin), {
  headers,
  signal: request.signal,
  redirect: "error",
  cache: "no-store",
});
if (upstream.status !== 200 && upstream.status !== 206) {
  await upstream.body?.cancel();
  return new Response(null, { status: upstream.status });
}
const allowed = new Headers({ "Cache-Control": "private, no-store" });
for (const name of ["Content-Type", "Content-Disposition", "Content-Range", "Accept-Ranges"]) {
  const value = upstream.headers.get(name);
  if (value) allowed.set(name, value);
}
return new Response(upstream.body, { status: upstream.status, headers: allowed });
~~~

Use the same pattern for `/events` with `Accept: text/event-stream`, a matching stream timeout in your deployment, and no caching or ingress buffering. Do not log request URLs that contain private media link query parameters. For exact request/response fields, use the local OpenAPI at `/openapi.json` or [API notes](api.md).
