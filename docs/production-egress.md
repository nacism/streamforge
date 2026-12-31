# Production egress policy for external YouTube

The external adapter launches pinned yt-dlp with a controlled environment and tool paths. It does **not** apply the native HTTP client's destination checks to the extractor's network activity. A checksum, local proxy, TUN route, non-root UID, systemd cgroup, or `trusted_egress = true` does not by itself block outbound access. Leave that acknowledgment **false** until the destination policy is enforced and verified on the actual deployment.

## Required boundary

1. Run the application and its subprocesses as a dedicated unprivileged account on an isolated host, container or namespace. Keep the executable, tools, config and any helper directories administrator-owned and non-writable. Do not grant the service or proxy access to host credentials, management sockets or production workloads.
2. Enforce **deny-by-default** outgoing connections for the service/process family, for IPv4 and IPv6. In the Ubuntu external profile the only outbound connection from that boundary should be to the specific local CONNECT proxy listener. Allow required local HTTP replies without giving the process access to unrelated loopback ports. TUN and normal routing are not enforcement.
3. Isolate the proxy independently. Allow CONNECT to approved YouTube/CDN hostnames on TLS port 443 only, with an explicit deny-all rule. Validate resolved destinations after DNS; reject IP literals and private, loopback, link-local, metadata and otherwise non-public destinations, including IPv6 forms. Prevent unapproved DNS and proxy routes. Do not place an open proxy on a public interface. Scope and maintain destination allowlists for the authorized workload; do not broaden them just to silence an extraction error.
4. Configure the application with the literal loopback URL and actual port of that policy-enforcing proxy. If the application runs in a normal container loopback is inside that container. `http://proxy:3128` is not a valid external proxy setting in the present implementation. The bundled Compose is native-only, not an external-network recipe.
5. The external profile deliberately uses empty direct-source and webhook allowlists. Keep it separate from workloads that require arbitrary outgoing or webhook traffic; do not route such traffic through the same trust boundary by accident.

## Acceptance checks before enabling

Run tests **from the exact service principal and network boundary**, not an unrestricted admin shell. Use only owned test destinations and a small authorized provider sample.

- [ ] Direct public IPv4 and IPv6 egress cannot succeed, including direct DNS or other nonproxy routes.
- [ ] An unrelated local listener is unreachable from the worker. Proxy requests for a controlled denied/private fixture, disallowed hostname, non-TLS port and IP-literal destinations are rejected. Validate metadata and private-network denial using a controlled canary, not credentials or real metadata.
- [ ] A narrow allowed request works through the proxy, while a disabled proxy fails without a direct fallback.
- [ ] Cancel and stop a test job. The cgroup/namespace is empty after stop; no detached child can keep writing to job state.
- [ ] Confirm the ordinary application tenant can do submit → status → fetch and cannot use a different tenant's job. Keep the API itself private.

Record exactly what was tested, then set the acknowledgment in the **installed private config**, not the checked-in template. A local TCP/preflight check only confirms that something listens; it does not prove any of these controls. If enforcement cannot be verified, keep external mode off or use the single-user private test procedure on [Windows](windows.md). Never turn a private test mode into a public deployment.

References: [systemd resource controls](https://www.freedesktop.org/software/systemd/man/latest/systemd.resource-control.html), [Squid ACL documentation](https://www.squid-cache.org/Doc/config/acl/), [Docker networking](https://docs.docker.com/reference/compose-file/networks/).
