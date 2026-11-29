# Manual smoke test: Portainer mode

Verifies [Portainer mode](../portainer.md) (issue #114) against a real Portainer,
which no CI job can run. Sections 2 and 4 (editor stack, container webhook) need
Business Edition; the rest also runs on CE. The unit tests in
[src/portainer/redeploy.rs](https://github.com/Turbootzz/freshdock/blob/main/src/portainer/redeploy.rs)
and the wiremock tests in
[tests/portainer_mock.rs](https://github.com/Turbootzz/freshdock/blob/main/tests/portainer_mock.rs)
cover the logic; this playbook checks the Portainer behaviour they assume.

## Prerequisites

- Portainer CE or BE (the free 3-node BE license is enough) managing the local
  Docker host as a standalone, non-Edge environment. Note its environment id.
- On a fresh Portainer 2.45, `POST /api/users/admin/init` needs the `X-Setup-Token`
  header; the token is printed in Portainer's logs at first start.
- A Portainer user with read-only access to that environment, and an API key for
  it (My account, Access tokens).
- The `portainer-readonly.yml` example running, with `PORTAINER_API_KEY` set and
  freshdock able to reach Portainer.
- A notification target, or the expected notifications never arrive. Add one to the
  freshdock service, for example `FRESHDOCK_NOTIFY_OPS_URL: "https://<your hook>"`
  (any target from [Notifications](../notifications.md) works).

## 1. Writes are refused

```bash
docker run --rm --network <proxy network> curlimages/curl \
  -s -o /dev/null -w '%{http_code}\n' -X POST http://socket-proxy:2375/containers/x/stop
```

Expect `403`. `docker logs freshdock` shows
`redeploy backend: portainer (Docker access is read-only)` and
`portainer: API reachable`.

## 2. Editor stack

1. Deploy a stack from the web editor with one service on an old tag you can move,
   labelled `freshdock.enable=true`, `freshdock.mode=live`, `freshdock.notify=true`.
2. Editor tab: enable Create a stack webhook, update the stack.
3. Move the tag upstream (or retag locally and push to a test registry).
4. Wait one poll. Expect the log line `firing the redeploy webhook` with
   `webhook="stack webhook"`, then `updated through Portainer`, and a `succeeded`
   notification.
5. Check the Portainer stack list while it runs: the stack shows as deploying.

## 3. Git stack

1. Deploy a stack from git with GitOps updates, mechanism Webhook, its service
   labelled `freshdock.enable=true`, `freshdock.mode=live`, `freshdock.notify=true`.
   Leave Force redeployment and Re-pull image **off**.
2. Move the image tag without a new commit. Expect a `failed` notification saying
   the container was not replaced and to enable Force redeployment, and no second
   attempt on later polls. (Portainer CE 2.45 re-pulls even with Re-pull image off.)
3. Turn both options on and move the tag again. Expect a normal update.

## 4. Container webhook

1. Run a container outside any stack, labelled for freshdock, and enable Container
   webhook in its details page.
2. Move its tag. Expect `webhook="container webhook"` and an update.
3. Recreate the container by hand and repeat: the webhook must still be found
   under the new container id.

## 5. Skips

| Setup | Expected |
|---|---|
| Stack without a webhook, container without one | `available` notification: no Portainer webhook found. Once per new image. |
| `freshdock.lifecycle.pre-update` on any stack service, no container webhook | Skipped with the pre-update reason; nothing redeployed. |
| A stack service with `freshdock.enable=false`, no container webhook | Skipped naming the opted-out service; with a container webhook, only the updated container is redeployed. |
| freshdock in the same stack as the updated app, no container webhook | Skipped: the stack also runs freshdock itself. |
| A sidecar on `network_mode: container:<name>` of a container-webhook container | Skipped with the network-namespace reason. |
| Wrong `api_key` | Startup warning `API key rejected or lacks access`; daemon keeps running. |

## 6. Manual recreate

```bash
docker exec freshdock /usr/local/bin/freshdock recreate <container>
```

| Target | Expected |
|---|---|
| A container with a container webhook | One `redeployed ... through Portainer` line, even when the image did not change. |
| A stack service whose image and configuration did not change | `recreate failed for <name>: Portainer ran the deploy, but compose did not recreate the container because nothing in it changed`. Compose leaves an unchanged service alone. |
| A stack service after moving its tag upstream | One `redeployed ... through Portainer` line. |

## Cleanup

Remove the test stacks and containers from Portainer, and revoke the API key if it
was created only for this test.
