# Scheduling and update modes

The `freshdock.mode` label on an opted-in container decides whether freshdock acts
and when. The scheduler ([`freshdock run`](cli-reference.md#freshdock-run)) drives
all of it.

## Modes

| Mode | When it acts | What it does |
|---|---|---|
| `live` | every `--interval` seconds (default 300) | Pull and recreate on every new digest. |
| `nightly` | cron `0 4 * * *` (04:00 daily) | Recreate if a newer image exists. |
| `weekly` | cron `0 4 * * 0` (04:00 Sunday) | Recreate if a newer image exists. |
| `monthly` | cron `0 4 1 * *` (04:00 on the 1st) | Recreate if a newer image exists. |
| `watch` | every `--interval` seconds | Report only: emit an `available` notification, never pull or restart. |
| `off` | never | Ignored by the scheduler. |

A single daemon mixes modes freely. When `freshdock.enable=true` but no mode is set, the default
is `watch`, or `[settings] default_mode` if configured (see
[configuration](configuration.md#settings)).

`watch` de-duplicates: it alerts once per distinct new digest, not every poll, so
you aren't re-notified until you act or the upstream digest changes again.

`live` and `watch` containers are checked on the fixed interval set by
`freshdock run --interval <seconds>` (default 300). A container is due when it has
never been checked, or when at least `--interval` seconds have passed since its
last check.

## Calendar modes (`nightly`, `weekly`, `monthly`)

These fire on a cron schedule. Override any default schedule with a
`freshdock.schedule` label (ignored for `live`, `watch`, and `off`):

```yaml
labels:
  - "freshdock.enable=true"
  - "freshdock.mode=weekly"
  - "freshdock.schedule=0 2 * * 1"   # 02:00 every Monday
```

The schedule is evaluated once per scheduler tick (`--tick`, default 60 s), so a
calendar fire can be at most one tick late.

### Cron syntax

Standard 5 fields: `minute hour day-of-month month day-of-week`.

| Field | Range |
|---|---|
| minute | `0-59` |
| hour | `0-23` |
| day-of-month | `1-31` |
| month | `1-12` |
| day-of-week | `0-6` (Sunday = 0; names not supported) |

Each field accepts:

| Syntax | Meaning |
|---|---|
| `*` | any value |
| `N` | an exact value |
| `A-B` | an inclusive range |
| `*/n`, `A-B/n`, `N/n` | a step |
| `N,M,O` | a comma-separated list |

Example: `*/15 9-17 * * 1-5` is every 15 minutes, 09:00 to 17:00, Monday to
Friday.

When day-of-month and day-of-week are both restricted (neither is `*`), a tick
matches if either one matches, the Vixie-cron union rule. `0 4 13 * 5` fires at
04:00 on the 13th and every Friday.

## Timezone, DST, and missed windows

- Schedules are evaluated in the host's system local time, not UTC. Set the
  container's `TZ`/timezone if you want a specific zone.
- Across a spring-forward, a schedule landing in the skipped hour (e.g.
  `30 2 * * *`) does not fire that day. The 04:00 defaults steer clear of the
  transition hour.
- Schedule state is in memory only, so there is no backfill. A window missed
  while the daemon was down is not caught up; it fires at the next occurrence.

## What happens when a container is due

1. The image digest is probed against its registry.
2. For `watch`: if a newer digest appeared, an `available`
   [notification](notifications.md) is dispatched (once per distinct digest). A
   `watch` container that is behind its own tag notifies too, so the digest in
   the notification can be one that is already present locally.
3. For the updating modes: if a newer digest exists, the container is recreated
   and [health-gated, with rollback on failure](health-and-rollback.md).

The digest is compared per container. Docker can record one image under several
manifest digests, and the container counts as up to date when upstream's digest
is any of them; otherwise a republished multi-arch index would recreate a healthy
container on every run. A container that runs a different image than its tag
resolves to locally is behind it and is updated as well, which is what keeps a
second container on a shared tag from being hidden by the first one's update.

A digest that failed the health gate is not retried until upstream publishes a
new one; `freshdock recreate` still forces it. That memory is in-process only:
restarting the daemon, or a container leaving the running list for a poll, lets
the same digest be tried once more.

Inside a multi-service Compose project, step 3 becomes a project rollout. The
one-shot services the project waits on are re-run first, the rest follow in
`depends_on` order, and the whole project is checked once rather than container by
container. A project holding only the container that triggered it keeps the
ordinary path. See [Compose projects](compose.md).

## Stale image alerts

An opt-in check, separate from updates, for a container that has been running the
same old image for months.

| | |
|---|---|
| Turn it on | `FRESHDOCK_STALE_DAYS=60` or `[settings] stale_days = 60`. Unset or `0` is off. |
| What is measured | The build date (`Created`) of the image the container runs, read from the local daemon (on nerdctl, from the image config with `ctr`). Nothing is fetched from a registry. |
| Who is checked | Every enabled container whose mode is not `off`: `live`, `watch`, the calendar modes, and digest-pinned containers alike. Under `watch_all`, freshdock's own container is skipped unless labelled explicitly. |
| Per container | `freshdock.stale-days=<days>` overrides the fleet threshold, or turns the check on for that container alone. `freshdock.stale-days=0` or `freshdock.notify=false` excludes it. An invalid value turns the check off for that container and logs one warning; updates are unaffected. |
| Cadence | At most one sweep an hour, right after a scheduler tick, so a container updated in that tick is judged on its new image. |
| Message | One [`stale`](notifications.md#stale-image-alerts) notification per sweep for every container due a reminder, listing the first 20. `freshdock.notify=true` is not needed. |
| Reminders | At most once every `stale_reminder_days` per container (default 7, `FRESHDOCK_STALE_REMINDER_DAYS`). If targets subscribe to `stale` and every delivery fails, the message is retried at the next sweep. Once the container runs an image younger than its threshold, the reminder is cleared, so it is reported at once if it goes stale again. |
| Restarts | Reminder state is in memory, so a restarted daemon sends the current list once more. |
| Skipped | An image with no build date, or one dated before 2013 (reproducible builds often stamp 1970 or 1980). |

Things to know:

- The build date is not the publish date. An old build pushed under a new tag keeps
  its old date.
- A `nightly`, `weekly` or `monthly` container can be reported shortly before its
  window applies a pending update.
- `off` containers are not checked. To audit a container without ever updating it,
  use `freshdock.mode=watch`.

### Per-project thresholds

There is no per-project setting; put the label on each service. A YAML anchor keeps
it in one place:

```yaml
x-freshdock: &freshdock
  freshdock.enable: "true"
  freshdock.stale-days: "30"

services:
  api:
    image: ghcr.io/example/api:1.4
    labels: *freshdock
  worker:
    image: ghcr.io/example/worker:1.4
    labels: *freshdock
```
