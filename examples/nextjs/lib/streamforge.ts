import "server-only";

type Output = "original" | "mp4" | "mkv" | "webm" | "m4a" | "mp3";
type JobRequest = {
  url: string;
  format_ids?: string[];
  output?: Output;
  max_output_bytes?: number;
  audio_only?: boolean;
  transcode?: boolean;
  caption_ids?: string[];
  include_thumbnail?: boolean;
  priority?: number;
};

type Job = {
  id: string;
  state: "queued" | "running" | "completed" | "failed" | "cancelled" | "expired";
  artifacts: { id: string; name: string; bytes: number }[];
  quality_selection?: {
    selected_resolution: number;
    highest_compatible_resolution: number;
    max_output_bytes: number;
    reason: "size_limit" | "unknown_size";
  };
};

async function call<T>(path: string, init?: RequestInit): Promise<T> {
  const base = (process.env.STREAMFORGE_SERVER ?? "http://127.0.0.1:8080").replace(/\/+$/, "");
  const key = process.env.STREAMFORGE_API_KEY;
  if (!key) throw new Error("Missing StreamForge API key");
  const headers = new Headers(init?.headers);
  headers.set("X-API-Key", key);
  const response = await fetch(base + "/api/v1/" + path, {
    ...init,
    headers,
    redirect: "error",
    cache: "no-store",
    signal: AbortSignal.timeout(65_000),
  });
  if (!response.ok) throw new Error("StreamForge request failed (" + response.status + ")");
  return response.json() as Promise<T>;
}

export function enqueueDownload(request: JobRequest): Promise<Job> {
  return call("jobs", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(request),
  });
}

export function getJob(id: string): Promise<Job> {
  if (!/^[\da-f]{8}-(?:[\da-f]{4}-){3}[\da-f]{12}$/i.test(id)) {
    throw new Error("Invalid job ID");
  }
  return call("jobs/" + id);
}
