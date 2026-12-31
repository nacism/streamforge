# Next.js (App Router)

Place lib/streamforge.ts in your application and import it only from a route
handler, trusted Server Action, or Server Component. Set STREAMFORGE_SERVER
and STREAMFORGE_API_KEY on the server. Do not use NEXT_PUBLIC_ variables.
Call functions only after checking your application's authentication and
tenant-to-key mapping; do not make a public anonymous download proxy.

Example in an authenticated server action:

```ts
import { enqueueDownload, getJob } from "@/lib/streamforge";

const job = await enqueueDownload({ url: authorizedMediaUrl, output: "mp4" });
const current = await getJob(job.id);
```

This example omits `max_output_bytes`: the API uses the server's safety limit,
not the Telegram file limit, even when both clients share the same server.
Set the optional field only when your application needs a stricter size budget.
Automatic YouTube selection can report a downgrade in `quality_selection`.

For serving a finished file, authorize the browser user in your own route and
pipe the upstream response body to it. Do not redirect the browser with the
StreamForge key. If exposing SSE, proxy it from your trusted server and
disable streaming buffers.
