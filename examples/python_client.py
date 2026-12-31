#!/usr/bin/env python3
"""Minimal StreamForge client. No third-party SDK."""
import argparse
import json
import os
from urllib.error import HTTPError
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


class StreamForge:
    def __init__(self):
        self.base = os.environ.get("STREAMFORGE_SERVER", "http://127.0.0.1:8080").rstrip("/")
        self.key = os.environ["STREAMFORGE_API_KEY"]
        self.opener = build_opener(ProxyHandler({}), NoRedirect())

    def json(self, path, body=None, method=None):
        data = json.dumps(body).encode() if body is not None else None
        headers = {"X-API-Key": self.key}
        if data is not None:
            headers["Content-Type"] = "application/json"
        request = Request(self.base + "/api/v1/" + path, headers=headers, data=data, method=method)
        try:
            with self.opener.open(request, timeout=65) as result:
                return json.load(result)
        except HTTPError as exc:
            with exc:
                raise RuntimeError(f"StreamForge HTTP {exc.code}: {exc.read(2048).decode(errors='replace')}") from None

    def enqueue(self, url):
        return self.json("jobs", {"url": url})

    def status(self, identifier):
        import uuid
        return self.json(f"jobs/{uuid.UUID(identifier)}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("url", help="URL of media you are allowed to download")
    parser.add_argument("--enqueue", action="store_true")
    args = parser.parse_args()
    client = StreamForge()
    result = client.enqueue(args.url) if args.enqueue else client.json("extract", {"url": args.url})
    print(json.dumps(result, indent=2, ensure_ascii=False))
