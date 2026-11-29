# Portainer mode

Portainer mode lets freshdock run with **read-only** Docker access. freshdock still
detects updates itself, but instead of recreating a container through the socket it
fires that container's Portainer webhook, then watches the read-only socket until the
replacement is up and healthy.

It is opt-in. Git stacks work on Portainer Community Edition; editor-stack webhooks,
container webhooks and the Read-only role need Business Edition. Without a
`[portainer]` config, freshdock behaves exactly as described everywhere else in
these docs.

Why: write access to the Docker socket is root on the host. A socket proxy cannot
inspect request bodies, so it cannot allow "update containers" without also allowing
"create a privileged container". Portainer mode needs no Docker writes at all.

## Requirements

| Requirement | Notes |
|---|---|
| Portainer CE or BE | Git stacks with a GitOps webhook work on CE (verified on 2.45.4). Editor-stack webhooks, container webhooks and the Read-only role are BE features; the free BE license (up to 3 nodes) is enough. |
| A Docker standalone environment, not Edge | Swarm, Kubernetes and Edge environments are not supported. |
| The `docker` runtime | `runtime = "nerdctl"` together with a `[portainer]` config is a startup error. |
| One freshdock per environment | `endpoint_id` must be the Portainer environment of the Docker host freshdock watches. |
| An API key of a user with access to the environment | On BE, a user with the Read-only role. The user must see the stacks, containers and webhooks that should auto-update. freshdock warns at startup when the endpoint is missing or hidden from the key, or no stack is visible. |

## Configuration

Set all three of `url`, `api_key` and `endpoint_id`, or none. A partial or invalid
config is a startup error, so a typo can never fall back to local socket writes.

| TOML key (`[portainer]`) | Env var | Notes |
|---|---|---|
| `url` | `FRESHDOCK_PORTAINER_URL` | `http://` or `https://`. A path prefix is fine (`https://host/portainer`). No credentials, query or fragment. |
| `api_key` | `FRESHDOCK_PORTAINER_API_KEY` | Sent as `X-API-Key` on API reads only, never with a webhook. Redacted in logs. |
| `endpoint_id` | `FRESHDOCK_PORTAINER_ENDPOINT_ID` | The environment id, the number in Portainer URLs like `#!/1/docker/containers`. |
| `deploy_timeout` | `FRESHDOCK_PORTAINER_DEPLOY_TIMEOUT` | Seconds to wait for one redeploy. Default `600`. |

The env vars use the `FRESHDOCK_PORTAINER_` prefix like every other freshdock
variable. Bare `PORTAINER_URL`, `PORTAINER_API_KEY` and `PORTAINER_ENDPOINT_ID` are
not read.

```toml
[portainer]
url         = "http://portainer:9000"
api_key     = "ptr_xxx"
endpoint_id = 1
# deploy_timeout = 600
```

## A read-only socket needs a proxy

Mounting the socket with `:ro` does **not** make the Docker API read-only; every API
call still works through it. Put a filtering proxy in front and refuse every write:

```yaml
services:
  socket-proxy:
    image: tecnativa/docker-socket-proxy:latest
    environment:
      CONTAINERS: "1"
      IMAGES: "1"
      POST: "0"
    volumes:
      - /var/run/docker.sock:/var/run/docker.sock:ro
    restart: unless-stopped

  freshdock:
    image: ghcr.io/turbootzz/freshdock:latest
    command: ["run"]
    environment:
      DOCKER_HOST: "tcp://socket-proxy:2375"
      FRESHDOCK_PORTAINER_URL: "http://portainer:9000"
      FRESHDOCK_PORTAINER_API_KEY: "${PORTAINER_API_KEY:-}"
      FRESHDOCK_PORTAINER_ENDPOINT_ID: "1"
    restart: unless-stopped
```

| Proxy setting | Value | Why |
|---|---|---|
| `CONTAINERS` | `1` | List and inspect containers. |
| `IMAGES` | `1` | Inspect the local image to compare digests. |
| `POST` | `0` | Refuse every write. |
| `VERSION` | default (`1`) | API version negotiation at startup. |
| `INFO` | not needed | freshdock never calls `/info`. |

Runnable stack:
[`portainer-readonly.yml`](https://github.com/Turbootzz/freshdock/blob/main/examples/compose/portainer-readonly.yml).

## Portainer setup

| What you deploy | Where in Portainer | Notes |
|---|---|---|
| Web editor or upload stack | The stack's Editor tab, enable Create a stack webhook | Re-pulls images on redeploy by default. |
| Git stack | GitOps updates, mechanism Webhook, with Force redeployment and Re-pull image on | Without Force redeployment the webhook only redeploys on a new commit. CE 2.45 re-pulls even with Re-pull image off. |
| Single container | Container details, enable Container webhook | Pulls the latest image and recreates the container. |

**A stack webhook redeploys the whole stack.** Every service in it is redeployed and
its image re-pulled, including services that are not enabled for freshdock. So
freshdock does not fire a stack webhook when the stack contains a container it must
not touch (see below). Keep such a service in a separate stack if that matters.

**Run freshdock and its socket proxy as their own stack**, separate from the apps
they update. freshdock never fires the webhook of the stack it runs in, so an app in
that stack could only be updated through its own container webhook.

## How a container is matched

1. With `compose_aware` on (the default), the `com.docker.compose.project` label is
   matched to a stack name on the configured environment. A stack with a webhook
   gets its stack webhook fired, unless a container in it blocks that (table below).
2. Otherwise, the container webhook is looked up by the container's **current** id.
   The id changes on every recreate, so it is looked up each time.
3. Neither usable: the update is skipped and an `available` notification says why,
   once per new image.

| A container in the stack, stopped ones included... | Why it blocks the stack webhook |
|---|---|
| is freshdock itself | The redeploy would replace freshdock while it waits on the result. |
| opts out (`freshdock.enable=false`, the watchtower `enable=false`, or `freshdock.mode=off`) | An opt-out always applies. |
| has a `freshdock.lifecycle.pre-update` hook | The hook is a veto freshdock cannot run. |
| is running and shares its network namespace with a container outside the stack | That container would lose networking and freshdock cannot repair it. |

Two stacks with the same name on the environment are skipped, never guessed between.
Stacks with the same name on other environments are ignored.

## After the webhook fires

| Step | Stack webhook | Container webhook |
|---|---|---|
| Busy (HTTP 409) | Retried every 10 s, up to 6 attempts. | Same. |
| No answer within 120 s, or a 5xx answer | The redeploy may be running anyway, so it is watched like an accepted webhook, never sent again. | Same. |
| Waiting | While Portainer reports the stack as deploying, then until the container has a new id. A finished deploy that left the container alone ends the wait at once, whether it was seen deploying or only shows up as a new entry in the stack's deploy history (a no-op deploy can be over in under a second); 60 s with neither counts as "nothing changed". | Until a container with the same name and a new id is running. |
| Deploy failed (status 4) | Ends the wait; the notification quotes Portainer's message. | - |
| Stack status unreadable for the whole wait | Reported as "Portainer could not be reached during the redeploy". | - |
| Siblings | After the container is replaced, until every stack container has a new id, the deploy is reported finished, or 60 s pass. | - |
| Upper bound | `deploy_timeout`, counted from the webhook answer. A Docker or Portainer read already in flight may finish shortly after it. | Same. |
| Image check | The container must now run a different image id. | Same. |
| Crash on start | A replacement that exits at once is reported as unhealthy right away. | Same. |
| Health gate | Every stack container that came back with a new id. A container still being created counts as starting. | The container. |

A redeploy that does not land, or a replacement that fails its health gate, is
notified as `failed` and not fired again for the same upstream digest. A Portainer
API error, or a 409 on every attempt, is logged and retried the next time the
container is due.

## What changes in this mode

| Feature | In Portainer mode |
|---|---|
| Rollback | None. The health gate still runs and a failure is notified, but nothing is rolled back. |
| `freshdock.lifecycle.pre-update` | The hook is a veto freshdock cannot run. On the container itself it blocks the update. On another container in its stack it blocks the stack webhook, and the container webhook is used if there is one. A blocked update is skipped and notified. |
| `freshdock.lifecycle.post-update` | Not run; warned once per container. |
| `cleanup`, `prune_dangling`, `freshdock.cleanup` | Ignored and warned about (at startup, or once per container for the label). They need image deletes. |
| Compose rollout, one-shots, `depends_on` order | Left to Portainer's compose redeploy. |
| `compose_aware = false` | Only container webhooks are used. |
| `network_mode: container:X` sidecars | A container webhook for X is skipped while anything shares its network namespace, and a stack webhook while anything outside the stack does, since freshdock cannot re-attach them. |
| `watch` mode | Unchanged: reported, never applied. |
| `freshdock recreate <name>` | Same opt-in gate, then the same webhook. A new image is not required, but for a stack compose only recreates a service whose image or configuration changed, so recreating an up-to-date stack member reports that nothing was replaced. |
| `freshdock check` | Unchanged and never calls Portainer; one extra line names the backend. |
| freshdock updating itself | Works when freshdock is labelled explicitly: its webhook replaces it. `watch_all` still skips freshdock's own container. |

## TLS and network

| Setup | Notes |
|---|---|
| `http://portainer:9000` on a private Docker network | Simplest. The API key and webhook tokens cross that network unencrypted. |
| `https://` with a public certificate | Works as is. |
| `https://` with a self-signed certificate (`:9443`) | Point `SSL_CERT_FILE` at a bundle with the system roots **and** the Portainer CA, e.g. `cat /etc/ssl/certs/ca-certificates.crt portainer-ca.pem > bundle.pem`. When it is set, only that file is read, so a file with just the Portainer CA breaks registry HTTPS. There is no option to skip verification. |
| A URL that Portainer redirects | Redirects are not followed, so the API key never reaches another host. Use the final URL. |

## Limits

- Swarm services, Kubernetes, Edge environments, and several environments from one
  freshdock are not supported.
- freshdock cannot check that `endpoint_id` is the Docker host it watches. With a
  wrong id, a same-named stack elsewhere can be redeployed once; the update then
  fails as not replaced and is not fired again for that digest.

See also: [Troubleshooting](troubleshooting.md#portainer-mode-update-skipped-no-webhook)
and the [manual test playbook](manual-tests/portainer.md).
