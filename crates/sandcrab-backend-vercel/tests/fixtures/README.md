# Recorded provider exchanges

Real request and response pairs from the Vercel Sandbox REST API, recorded on 2026-12-02 (Hobby plan,
region `iad1`) by the scripts in [`spikes/vercel-contract/`](../../../../spikes/vercel-contract/) and
sanitized. They are the contract the owned REST client and the fake provider are tested against. What
they mean is in the spike's [`RESULTS.md`](../../../../spikes/vercel-contract/RESULTS.md) and in
[design §12](../../../../docs/design/cloud-backend-vercel.md#12-provider-facts).

## Format

One JSON file per exchange:

```json
{
  "request":  { "method": "POST", "path": "/v2/…?teamId=<TEAM_ID>", "headers": {}, "body": {} },
  "response": { "status": 200, "headers": {}, "body": {} }
}
```

- `request.body` is the JSON body, or a string such as `<619 bytes: up.tar.gz>` for a binary upload.
- `response.body` is the JSON body. For a streamed answer (`application/x-ndjson`) it is the array of
  its lines, in order.
- `response.headers` keeps only `content-type`, `content-length`, `retry-after`, `x-ratelimit-*`,
  `www-authenticate` and `allow`. `x-ratelimit-remaining` and `x-ratelimit-reset` are `<varies>`.
- Timestamps are the real ones (milliseconds since the epoch).

## Placeholders

| Placeholder | Stands for |
| --- | --- |
| `<AUTHORIZATION>`, `<INVALID_AUTHORIZATION>` | The whole `Authorization` header value |
| `<TEAM_ID>`, `<PROJECT_ID>` | The account's ids |
| `<SESSION_ID>` | A session id |
| `<SANDBOX_NAME>` | A sandbox name |
| `<PORT_HOST>`, `<PORT_SUBDOMAIN>` | Host name and subdomain of a port URL |
| `cmd_<ID>` | A command id |
| `sha256:<DIGEST>` | An image digest |
| `<TEAM_SLUG>`, `<PROJECT_SLUG>` | The team slug and project name in a team-scoped image reference |
| `<OPAQUE>` | Any other opaque value (the list cursor) |

`sc-contract-…` names and `sbx_doesnotexist` are made up by the spike and are not secrets.

The secret check of the `provider-contract` step in
[`docs/plans/vercel-backend.flow.yaml`](../../../../docs/plans/vercel-backend.flow.yaml) must print
nothing for this directory. It also reads this file, which is why the patterns are not spelled out here.
`spikes/vercel-contract/curate.py` refuses to write a fixture that matches them or that holds a real value.

## Index

| Files | What |
| --- | --- |
| `create_v2_deny_all`, `create_v3_no_image`, `create_v3_image_custom_policy` | Create at `/v2` without an image (legacy runtime), at `/v3` without one (managed Ubuntu image) and at `/v3` with a managed image and the policy "all but link-local" |
| `create_v3_template_image_by_digest` | Create at `/v3` from the `base` template image that `templates/push-vercel.sh` pushed, by digest with the bare repository name; the answer reports it team-scoped (recorded 2026-12-03 by the live e2e in image mode) |
| `create_*_err_*` | Refusals of create: missing project, unknown field, timeout, vCPUs, tags, plan limit, name taken, image not found |
| `auth_err_403_*` | Invalid and missing token: `403`, not `401` |
| `session_get_*`, `sandbox_get_*` | Status by session id and by name: running, stopped on request, stopped by timeout, not found |
| `list_*` | Listing by name prefix (needs `sortBy=name`), by tag, by cursor; a stopped sandbox still listed; a `limit` above 50 refused (recorded 2026-12-03 by the live e2e) |
| `fs_mkdir`, `fs_write*` | File write (`tar.gz`, `x-cwd`), its refusals, a 64 MiB body |
| `cmd_*` | Command with `wait` and `logs` (stream), detached, status, logs, `sudo`, refusals. `cmd_*_template_image`: on that template image, commands run as root in its `WORKDIR` and there is no `sudo`; `crabd prepare` without `sudo: true` (2026-12-03) |
| `policy_*` | Network policy changed on a running session, every form tried |
| `extend_timeout*`, `stop*`, `delete*` | TTL change, stop (twice), delete (twice), delete of a running sandbox |

Not recorded, because not reachable without spending or without a credential the spike did not have:
a `429`, a `402`, and `image_not_ready`. See the risks in the design.
