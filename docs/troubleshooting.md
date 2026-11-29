# Troubleshooting

Symptom-first fixes for the most common first-run issues. Each section links to the
reference page with the full story.

## Contents

- [freshdock can't reach the daemon / wrong socket](#freshdock-cant-reach-the-daemon--wrong-socket)
- [`permission denied` on the Docker socket](#permission-denied-on-the-docker-socket)
- [`no CA certificates were found`](#no-ca-certificates-were-found)
- [freshdock sees my container but never updates it](#freshdock-sees-my-container-but-never-updates-it)
- [My container doesn't appear in `check` at all](#my-container-doesnt-appear-in-check-at-all)
- [`check` reports an update that never goes away](#check-reports-an-update-that-never-goes-away)
- [A container is reported as `pinned (no check)`](#a-container-is-reported-as-pinned-no-check)
- [A container is reported as `local build (no check)`](#a-container-is-reported-as-local-build-no-check)
- [Updates fail with a read-only socket](#updates-fail-with-a-read-only-socket)
- [A sidecar on `network_mode: container:X` lost its network](#a-sidecar-on-network_mode-containerx-lost-its-network)
- [My app updated but its database migration didn't run](#my-app-updated-but-its-database-migration-didnt-run)
- [A compose rollout aborted](#a-compose-rollout-aborted)
- [nerdctl: `could not reach containerd`](#nerdctl-could-not-reach-containerd)
- [nerdctl: an update was refused](#nerdctl-an-update-was-refused)
- [I expected a stale image alert and got none](#i-expected-a-stale-image-alert-and-got-none)
- [Portainer mode: update skipped, no webhook](#portainer-mode-update-skipped-no-webhook)
- [Portainer mode: the webhook fires but the container is not updated](#portainer-mode-the-webhook-fires-but-the-container-is-not-updated)
- [Where are the logs?](#where-are-the-logs)

---

## freshdock can't reach the daemon / wrong socket

freshdock probes, in order: `DOCKER_HOST` (any scheme: `unix://`, `tcp://`,
`http://`, `https://`, `ssh://`), then `/var/run/docker.sock`, then Podman's
sockets (`$XDG_RUNTIME_DIR/podman/podman.sock`,
`/run/user/$UID/podman/podman.sock`, `/run/podman/podman.sock`). The startup log
says which family answered and which API version was negotiated:

```
INFO freshdock::docker: connected to the local Docker socket
INFO freshdock::docker: negotiated Docker API version api_version=1.53
```

If those lines are missing, freshdock never reached a daemon; it fails at connect
time rather than part-way through a cycle. Point it at the right socket with
`DOCKER_HOST=unix:///path/to/podman.sock` (or a `tcp://` endpoint). `DOCKER_HOST`,
once set, is authoritative: there is no fallback to the local socket if that
endpoint is dead.

In CI, the live test suites skip themselves when no daemon answers. Set
`FRESHDOCK_LIVE_REQUIRED=1` (as the repo's own live gate job does) to turn that skip
into a failure, so a missing daemon can't pass as a green run.

See [Deployment: which socket freshdock uses](deployment.md#which-socket-freshdock-uses).

## `permission denied` on the Docker socket

freshdock can't reach `/var/run/docker.sock`. As a container, make sure the socket
is mounted; as a host binary, the user needs to be in the `docker` group (or run via
systemd with `SupplementaryGroups=docker`).

See [Deployment: Docker socket permissions](deployment.md#docker-socket-permissions).

## `no CA certificates were found`

The TLS root store is empty, so no HTTPS call to a registry or a notification
target could be verified. `check` and `run` refuse to start; `recreate` builds no
HTTP client, so it is unaffected. The official image ships a bundle. For a custom
image, install `ca-certificates` (Debian/Ubuntu/Alpine package name) or mount the
host bundle:

```bash
--mount type=bind,src=<host bundle>,dst=/etc/ssl/certs/ca-certificates.crt,readonly
```

The host path differs per distribution: Debian/Ubuntu/Alpine
`/etc/ssl/certs/ca-certificates.crt`, Fedora/RHEL `/etc/pki/tls/certs/ca-bundle.crt`,
openSUSE `/etc/ssl/ca-bundle.pem`.

If `SSL_CERT_FILE` or `SSL_CERT_DIR` is set, only that location is read and the
usual system paths are skipped, so a stale value in either produces this error on
a host that does have a bundle. Unset them, or point them at a real one.

## freshdock sees my container but never updates it

Almost certainly the container is in `watch` mode, the default for an enabled
container with no `freshdock.mode` label. `watch` detects and notifies, but never
pulls or restarts; that is the opt-in-by-design safety net, not a bug. To update,
set an updating mode:

```yaml
    labels:
      - "freshdock.enable=true"
      - "freshdock.mode=nightly"   # or live / weekly / monthly
```

Or change the fleet-wide fallback with `[settings] default_mode` /
`FRESHDOCK_DEFAULT_MODE`.

See [Scheduling & update modes](scheduling.md#modes).

A scheduled run (`nightly`/`weekly`/`monthly`), and any run that found, applied or
failed an update, ends with one summary line. A `live`/`watch` poll where nothing
happened logs it at debug only, so it doesn't repeat every few minutes; set
`RUST_LOG=freshdock=debug` to see it for those too:

```text
INFO freshdock::scheduler: scheduler: run summary checked=3 up_to_date=2 unknown_digest=1 available=0 updated=0 not_updated=0 pinned=0 failed=0
```

- `up_to_date` for a container you expected to move usually means its tag is a
  fixed version (`5.1.3`). freshdock follows the digest behind the tag you run and
  never switches to a newer tag; change the tag yourself to upgrade.
- `unknown_digest` means freshdock has nothing local to compare against, typically
  a locally built image. For a container you labelled, a warning naming it is
  logged the first time.
- `not_updated` is an update that was due but rolled back or was deferred by a
  hook; `failed` is an inspect, registry or recreate error. The lines above the
  summary say which.
- `pinned` is covered [below](#a-container-is-reported-as-pinned-no-check).

## My container doesn't appear in `check` at all

The `freshdock.enable=true` label is missing (or typo'd). freshdock is opt-in: an
unlabelled container is invisible by design, and a misspelled label name is
indistinguishable from no label, so there is no error for it. Verify with:

```bash
docker inspect --format '{{json .Config.Labels}}' <container> | grep freshdock
```

See [Configuration: labels](configuration.md#labels).

## `check` reports an update that never goes away

Older versions compared upstream against a single entry of the local image's
`RepoDigests`. Docker records one image under several manifest digests once a
multi-arch index is republished without a change to your platform's manifest, so the
comparison could never match again: `update? = yes` survived `docker pull`,
`freshdock recreate`, and every scheduled run.

Upgrade past [#74](https://github.com/Turbootzz/freshdock/issues/74). On an older
build, drop the stale digest references:

```bash
docker image inspect <image> --format '{{json .RepoDigests}}'
docker rmi <repo>@sha256:<stale digest>
```

See [`freshdock check`](cli-reference.md#freshdock-check).

## A container is reported as `pinned (no check)`

Its image is pinned to a digest (`repo@sha256:<digest>`), so there is no moving tag
to follow and freshdock will never update it. Switch to a tag (`repo:1.27`) if you
want updates.

Earlier releases also showed this for a container whose tag had moved on locally,
typically a second container on the same tag right after the first one was
updated. The container is now probed by the reference it was created from, so
that case reports a real `update?` verdict and is updated like any other.

A container created from an image id rather than a tag is genuinely pinned. That
includes a sidecar freshdock repaired while its tag pointed at a newer image than
the one it ran (see [the sidecar section](#a-sidecar-on-network_mode-containerx-lost-its-network)),
and any sidecar an earlier release repaired. Put it back on a tag with
`docker compose up -d <service>`, or recreate it from its tag by hand.

See [Configuration: pinned images](configuration.md#labels).

## A container is reported as `local build (no check)`

Its image has no digest from a registry: you built it (`docker build`,
`nerdctl build`), committed it or loaded it from a file. There is nothing upstream
to compare it with, so freshdock never updates it and doesn't ask the registry
(which would deny a repository that doesn't exist, as if it needed credentials).
Rebuild and recreate it yourself.

An image that did come from a registry shows this if it was only ever loaded or
retagged under another name: pull it once by its own name. On nerdctl, freshdock
reads where an image came from with `ctr`; see
[Deployment: nerdctl](deployment.md#with-nerdctl-containerd).

## Updates fail with a read-only socket

A socket mounted `:ro` is enough for `check` and `watch`, but an updating mode
(`live` / `nightly` / `weekly` / `monthly`) has to stop, create, and start
containers, which needs a writable socket mount (drop the `:ro`).

With Portainer, [Portainer mode](portainer.md) applies updates through Portainer
webhooks instead, so the socket can stay read-only.

See [Deployment: socket read-only vs writable](deployment.md#socket-read-only-vs-writable).

## A sidecar on `network_mode: container:X` lost its network

It shouldn't any more. Recreating X necessarily destroys the network namespace its
sidecars share, so freshdock repairs them. The rules:

- Before stopping X, freshdock finds every running container whose
  `HostConfig.NetworkMode` is `container:X`, and re-creates each one afterwards.
  This also happens after a rollback, since restarting the restored container gives
  it a fresh namespace too.
- The repair runs before X's `-old-` archive is removed, because Docker refuses to
  remove a container whose namespace a running container still holds.
- Compose's `network_mode: service:X` becomes `container:<id of X>` on disk. That
  dead id is rewritten to the new container's id on the way through. A literal name
  reference is left alone, and after a rollback nothing is rewritten, because the
  restored container owns its original id again.
- The sidecar needs no freshdock labels: it is not being updated, only repaired, so
  the `freshdock.enable` gate does not apply to it.
- It is re-created from its own tag while that tag still points at the image it
  runs, so a labelled sidecar stays managed. Once the tag has moved locally, it
  is re-created from the exact image ID instead, so a repair can never sneak an
  upgrade in; a warning says it is now pinned. No health gate and no lifecycle
  hooks run.
- A sidecar that explicitly opts out with `freshdock.enable=false` or
  `freshdock.mode=off` is skipped, with a warning naming it. It keeps a dead
  namespace until you restart it yourself. An *absent* label is not an opt-out,
  since repairing unlabelled bystanders is the point.
- freshdock itself is skipped, with a warning, when deployed with
  `network_mode: container:<vpn>` and pointed at that same container. Stopping it
  would kill the daemon mid-cycle, so restart the freshdock container by hand
  afterwards.
- Re-attachment is best-effort. A failure logs
  `failed to re-attach network-namespace dependent`, naming the container; the
  update itself still stands.
- When the failure lands after the sidecar was renamed away, freshdock renames it
  back and starts it again, so a failed repair leaves a running container rather
  than a stopped `-old-` one. If even that fails, the warning names the archive you
  have to recover by hand.
- Known limits: sidecars referencing X by an id prefix shorter than 12 characters
  are not recognised, and dependency chains are not followed transitively.

See [Manual test: network-namespace dependents](manual-tests/network-dependents.md).

## My app updated but its database migration didn't run

A one-shot `migrate` service sits in `exited (0)` after its last run, so a
per-container updater never sees it. The app image moves, the app is recreated, and
the migration stays on the old code: new application code against an old schema.
Nothing crashes, so no health gate catches it.

freshdock handles this natively as long as the migration is wired up the normal
Compose way:

```yaml
  web:
    depends_on:
      migrate:
        condition: service_completed_successfully
```

That condition is what marks `migrate` as a one-shot the project waits on. freshdock
then re-runs it before recreating `web`, even though `migrate` has no freshdock
labels of its own.

If it still doesn't run, check in this order:

- **Is the condition actually `service_completed_successfully`?** A bare
  `depends_on: [migrate]` (or `condition: service_started`) does not mark it as a
  one-shot, and freshdock will not touch an unlabelled container without it.
- **Is `compose_aware` on?** It is by default; `FRESHDOCK_COMPOSE_AWARE=0` or
  `[settings] compose_aware = false` disables it.
- **Does the migration opt out?** `freshdock.enable=false`,
  `com.centurylinklabs.watchtower.enable=false`, or `freshdock.mode=off` on the
  one-shot are honoured, one-shot or not.
- **Do the two share an image?** The rollout is triggered by a container freshdock
  watches, and only members on that same image are updated. In the usual pattern
  `migrate` and `web` both run `app:latest`, which is what makes the link.
- **Was it still running?** A one-shot that is mid-run is left alone rather than
  stomped; it is picked up on the next cycle.

Full rules: [Compose projects](compose.md#what-gets-updated).

## A compose rollout aborted

```text
rollout ABORTED: shop-migrate-1 exited with code 1. The services after this
point were not touched and are still running their previous image.
```

This is the safety behaviour, not a bug: a one-shot the project waits on did not
exit `0`, so freshdock stopped rather than starting new code against a migration
that did not complete. Your stack is still running its previous image.

The failed container is kept on purpose, and so is the archive of its previous
instance, since the logs are the only record of what went wrong:

```bash
docker logs shop-migrate-1
```

Fix the cause, then re-run it with `freshdock recreate <the labelled service>`, or
wait for the next scheduled cycle. Nothing is rolled back automatically: the command
already ran and may have applied part of its work, so restoring the previous
container object would change nothing about your database while throwing the
evidence away. See [when a one-shot fails](compose.md#when-a-one-shot-fails).

## nerdctl: `could not reach containerd`

```
WARN freshdock::nerdctl: freshdock is not running as root; rootful nerdctl needs root, and rootless nerdctl is not supported yet uid=1000
Error: container runtime error: nerdctl could not reach containerd. freshdock supports rootful nerdctl only: run it as root, on the host where containerd runs
```

freshdock ran `nerdctl version` and nerdctl reported no containerd. With rootful
nerdctl that almost always means freshdock is not running as root: the containerd
socket is readable by root only. Run it as root (the systemd unit in
[Deployment](deployment.md#with-nerdctl-containerd) does). Rootless nerdctl, where
each user has their own containerd, is not supported yet.

`could not run nerdctl: No such file or directory` means the binary is not on the
service's `PATH`; set `FRESHDOCK_NERDCTL_PATH`. A connected start logs:

```
INFO freshdock::nerdctl: connected to containerd through nerdctl nerdctl=v2.3.4 containerd=v2.3.2 namespace=default
```

If that line names the wrong namespace, and `check` lists none of your containers,
set `FRESHDOCK_CONTAINERD_NAMESPACE` to the one you use with `nerdctl --namespace`.

```
WARN freshdock::nerdctl: cannot run containerd's ctr, so freshdock cannot tell pulled images from local builds; it will report containers but update none. Install ctr next to nerdctl or on PATH, then restart freshdock
```

Until it can run `ctr`, `freshdock check` shows every container as
`source unknown (see log)`, and the daemon updates none of them. It warns once
for each explicitly labelled container (`no local digest to compare against`),
not on every poll.

freshdock looks for `ctr` in the directory of `FRESHDOCK_NERDCTL_PATH`, then on
`PATH`. If containerd listens somewhere other than
`/run/containerd/containerd.sock` (an `address` in `nerdctl.toml`), set
`CONTAINERD_ADDRESS` for the service so `ctr` finds it too.

The daemon checks for `ctr` only when it starts, so after installing `ctr` or
fixing its connection, restart it (`systemctl restart freshdock`). Until then it
keeps updating nothing, and the warning above is gone from the next start's log
once `ctr` works.

## nerdctl: an update was refused

```
Error: not supported: web has settings freshdock can't reproduce with nerdctl, so it was not updated: label nerdctl/ip
Error: not supported: web has settings nerdctl does not report, so freshdock can't carry them over and it was not updated. The rebuilt container would differ at: Spec.process.user.additionalGids ...
```

On nerdctl, freshdock rebuilds a container's `nerdctl create` flags from what
nerdctl reports, then tries them on a throwaway copy before stopping anything. If
the copy would differ from the original, the update is refused and the container
keeps running untouched; the message names what could not be carried over. The
first form names a setting freshdock knows it can't reproduce, the second a field
where the throwaway copy came out different.

Common causes: a static `--ip`, an explicit `--group-add`, `--userns-remap`, an
environment variable with a multi-line value or trailing whitespace, or a
container created with different nerdctl global flags.

The same refusal can name another container:

```
Error: not supported: vpn shares its network namespace with app, which would have to be re-created after the update but has settings freshdock can't reproduce with nerdctl, so vpn was not updated: environment variable CERT has a multi-line value
```

Updating `vpn` would leave `app` on a dead network namespace, and re-creating
`app` to fix that would fail, so `vpn` is left alone too. Fix the setting on
`app`, or opt `app` out with `freshdock.enable=false` (it then keeps a dead
namespace after `vpn`'s update until you restart it).

A refused update also happens when published ports can't be read: the
container is not running when freshdock looks, and neither nerdctl's
`network-config.json` nor the `nerdctl/ports` label of an older container
lists them. It is tried again on the next pass.

```
Error: not supported: freshdock could not tell which image web runs, or could not read the config of the image it runs, so it can't tell the image's own settings from the container's ...
```

freshdock leaves the image's own settings (its `ENV`, labels, command and so
on) to the new image, which needs the old image's config, read with `ctr`. It
can't be read when `ctr` doesn't work (see
[above](#nerdctl-could-not-reach-containerd)), or when containerd was too busy
to answer; the update is tried again on the next pass.

It also happens when the container's tag moved before freshdock first saw it,
and the image the container really runs has no name left. The log then says,
once:

```
WARN freshdock::nerdctl: the container runs an image its tag no longer names, and freshdock can't tell which ...
```

Re-create the container from its tag to put it back on its tag's image. The
container keeps running untouched until then.

A container an earlier freshdock updated may still carry the old image's
values from before this was fixed (an old version number in its environment,
say). They now count as the container's own and stay. Re-create the container
once by hand to clear them: `nerdctl stop` and `nerdctl rm` it, then
`nerdctl compose up -d` (or `nerdctl run` it again). Stop and remove it first:
containerd restarts a container compose replaces, and `up` then fails on a
name or port conflict.

Recreate the container by
hand without that setting, or keep it in `watch` mode so freshdock only reports
updates. See [Deployment: with nerdctl](deployment.md#what-is-different-on-nerdctl).

## I expected a stale image alert and got none

Every reported container logs `stale: running image is older than its threshold` at
`warn`. If that line is missing:

| Cause | Fix |
|---|---|
| No threshold | Set `FRESHDOCK_STALE_DAYS` or a `freshdock.stale-days` label. With the fleet setting on, startup logs `stale image alerts enabled`. |
| Mode `off`, or not enabled | Neither is checked. To audit without updating, set `freshdock.mode=watch`, plus `freshdock.enable=true` on a container that is not enabled yet (unless `watch_all` is on). |
| `freshdock.stale-days=0` or `freshdock.notify=false` | Either label excludes the container. |
| Invalid `freshdock.stale-days` | The check is off for that container; a warning naming the label and value is logged once. |
| No usable build date | Images dated 1970 or 1980 by reproducible builds are skipped. `docker image inspect --format '{{.Created}}' <image>` (or `nerdctl image inspect`) shows the date; `RUST_LOG=freshdock=debug` logs the skip. |
| Already reported | A container is reminded at most every `stale_reminder_days` (default 7). |

If the log line is there but no message arrived, check the target's `triggers`: a
list without `"stale"` does not receive it.

See [Scheduling: stale image alerts](scheduling.md#stale-image-alerts).

## Portainer mode: update skipped, no webhook

The log says `update available but not applied` with
`no Portainer webhook found`, and an `available` notification names the same reason.

| Check | Fix |
|---|---|
| Is the stack named like the compose project? | freshdock matches `com.docker.compose.project` to the stack name on the configured `endpoint_id`. |
| Does the stack have a webhook? | Editor stack: Editor tab, enable Create a stack webhook. Git stack: GitOps updates, mechanism Webhook. |
| A container outside a stack? | Enable Container webhook in the container details. |
| Can the API key's user see it? | The user needs access to the stack and the container on that environment. Container webhooks come from Portainer's webhook list, which Portainer CE returns only to administrators; if a read-only key never finds a container webhook, this is the likely cause. |
| `compose_aware = false`? | Then only container webhooks are looked up. |

Some skips are on purpose: a container with a `freshdock.lifecycle.pre-update`
hook, a container webhook target with `network_mode: container:` sidecars, and a
stack that also runs freshdock itself, an opted-out container, a hooked container or
a container sharing its namespace with one outside the stack, when there is no
container webhook to use instead. See [Portainer mode](portainer.md#how-a-container-is-matched).

## Portainer mode: the webhook fires but the container is not updated

A `failed` notification follows the webhook. The reason says which case it is:

| Reason | Fix |
|---|---|
| accepted but the container was not replaced (enable Force redeployment ...) | Turn on Force redeployment for the git stack; without it the webhook only acts on a new commit. |
| Portainer ran the deploy, but compose did not recreate the container | Nothing in that service changed, so compose left it alone. Normal for `freshdock recreate` on an up-to-date member. |
| replaced but still runs the same image | Turn on Re-pull image for the git stack, or check the registry has the new image. |
| Portainer reported the deploy as failed: ... | Portainer's own message follows; check the stack in Portainer. |
| Portainer could not be reached during the redeploy | Portainer went down mid-deploy; check the stack and the container by hand. |
| not replaced within the deploy timeout | A slow pull or a hung deploy. Raise `deploy_timeout`, and check the stack in Portainer. |

The same upstream digest is not fired again; a new image upstream retries.

`still busy (HTTP 409) after 6 attempts` in the log is not notified: another
deployment was running, or Portainer cannot auto-update the stack (for example, the
account that created it was removed). The next due cycle tries again.

## Where are the logs?

- Container: `docker logs freshdock`
- systemd: `journalctl -u freshdock`

Verbosity is controlled by `RUST_LOG` (default `info`); `RUST_LOG=freshdock=debug`
is the useful next step. Secrets (tokens, passwords, webhook URLs) are redacted at
every level, including `trace`.

See [Configuration: environment variables](configuration.md#environment-variables).

---

Still stuck? [Open an issue](https://github.com/Turbootzz/freshdock/issues) with the
`freshdock check` output and a `RUST_LOG=freshdock=debug` log excerpt.
