# Remote workers: run the tools on another server or container

Issue #135. The PDM's background work — CAD conversions, previews and model
exports, flat patterns, nesting, Onshape imports — runs on **worker** processes
that claim jobs from the server's Postgres queue. The Docker stack already
ships a dedicated worker container; a worker can run on **any server or
container** that can reach the server's Postgres and object storage. That is
how the heavy tools (Dutchman, the SolidCraft CAD CLI, the nesting solver) move
off the server machine: start a worker there, name it, and give it the job
kinds it should take.

The worker connects out — Postgres and the object store only — so the remote
machine needs no inbound port and no PDM installation. It runs the same image
as the server, keeps its own tool copies current the same way, and shows up in
**System › System › Workers** (host admins) with its name, the kinds it
claims, its build and host, whether it is beating, and how many jobs it holds.

## Routing work: `PDM_WORKER_KINDS`

Every worker claims queued jobs whose kind it lists. Two environment variables
configure a worker (they apply wherever a worker runs — the dedicated container
or the in-process worker of an API process):

| Variable | Default | Meaning |
|---|---|---|
| `PDM_WORKER_NAME` | the `HOSTNAME` environment variable, else the machine's hostname, else `worker` | The worker's registry name. Give every worker its own; ephemeral names (a container id) leave stale rows behind. |
| `PDM_WORKER_KINDS` | unset — every job kind | Comma-separated list of the job kinds this worker claims. |

Routing is then a matter of the two sides' lists:

- **Strict offload** — disjoint lists. The local worker lists the kinds it
  keeps; the remote worker lists the heavy ones. Each kind runs only where its
  list says.
- **Shared load** — overlapping lists. Both workers claim the overlap, so two
  machines share a kind (the queue hands each job to one of them).
- **A kind no online worker lists** stays `queued` — visible in Jobs and in the
  Workers card — until a worker that lists it comes back. There is no silent
  fallback to the server box.

A worker logs a warning at start for a kind it does not know (a spelling
mistake would otherwise strand those jobs).

## Which tool is which job kind

| Tool | Job kinds | What a worker runs |
|---|---|---|
| Dutchman | `cad.solidcraft`, `onshape.import` | `dutchman convert`, `dutchman onshape fetch` |
| SolidCraft CAD CLI | `design.analyze`, `preview.render`, `preview.model`, `cad.convert`, `sheet.flat-pattern` | `solidcraft-cli eval` / `snapshot` / `convert` / `run` |
| Nesting | `laser.nest` | the pinned `sparrow` binary |
| CamCraft | — (agent jobs `cam.build`, `cam.sheet`) | nothing on a worker — see below |
| ArtCraft / SolidCraft web editors | — | nothing on a worker — see below |

Notes:

- `cad.solidcraft` decodes the native formats with Dutchman and falls back to
  the SolidCraft CLI for meshes and IGES. Route it to a worker whose image
  carries both (the standard image does).
- `onshape.import` needs the organization's Onshape API keys — the worker
  reads them from the database like any other job, so nothing extra travels.
- The CamCraft connectors run on the **desktop agents**: a CAM job queued to a
  pool is claimed by any signed-in agent of that pool (an engineer's PC, a
  headless CAM PC). That routing needs no worker change.
- The ArtCraft editors (PdfCraft / CadCraft) and the SolidCraft web editor run
  in the browser, served from the portal's own origin. No worker work is
  involved, so there is nothing to offload for them.

## Running a worker on another server or container

Requirements for the remote machine:

1. **The PDM image** (same tag as the server — it carries the tools, and the
   runtime update loops keep its copies current; each worker updates its own
   copy).
2. **Postgres reachable** (`PDM_DATABASE_URL` pointing at the server's
   database). The remote worker connects out to it; keep the database's
   exposure restricted to your LAN or VPN — a worker holds the same database
   credentials as the server.
3. **The S3/MinIO object store reachable** (`PDM_S3_ENDPOINT`,
   `PDM_S3_BUCKET`, `PDM_S3_ACCESS_KEY`, `PDM_S3_SECRET_KEY`). The local-file
   storage backend (`PDM_STORAGE_LOCAL`) cannot be shared across machines — a
   remote worker needs the S3 backend like a production stack has.
4. Whatever the tools need: GPU devices for preview rendering (`/dev/dri`
   pass-through, `SOLIDCRAFT_GPU`), CPU and memory for conversions.

A compose override for a worker on another host (`192.168.88.14` is the PDM
server here):

```yaml
# pdm-remote-worker.yml — run it on the machine that should do the heavy work.
services:
  pdm-worker-remote:
    image: docker-pdm:V.01-NN          # the same tag as the server
    restart: unless-stopped
    environment:
      PDM_DATABASE_URL: postgresql://pdm:SECRET@192.168.88.14:15432/pdm
      PDM_S3_ENDPOINT: http://192.168.88.14:19000
      PDM_S3_BUCKET: pdm
      PDM_S3_ACCESS_KEY: pdm
      PDM_S3_SECRET_KEY: SECRET
      PDM_WORKER: "1"
      PDM_WORKER_NAME: orion32g
      # Take the heavy kinds off the server box:
      PDM_WORKER_KINDS: cad.solidcraft,onshape.import,laser.nest
      PDM_SOLVECRAFT_CLI: /usr/local/bin/solidcraft-cli
      PDM_SPARROW_CLI: /usr/local/bin/sparrow
    # For preview rendering, give it the GPU like the server stack does:
    # devices:
    #   - /dev/dri
    # group_add:
    #   - "44"
    #   - "105"
```

And the matching half on the server side: the local worker gets the complement,
so no kind runs in two places by accident:

```yaml
  # in the server stack's worker service
  environment:
    PDM_WORKER_NAME: pdm-worker
    PDM_WORKER_KINDS: design.analyze,preview.render,preview.model,cad.convert,sheet.flat-pattern
```

Leave `PDM_WORKER_KINDS` unset on a worker to keep the default behaviour (it
claims every kind).

Things the remote worker does that are worth knowing:

- It applies pending database migrations at boot, behind the same advisory lock
  as the server — safe to start beside it. Keep every worker on the server's
  image tag.
- It runs the API listener too (it is the same binary); publish no port for it.
- Its Onshape folder sync does not run there — folder sync belongs to the API
  process that receives the request.

## Task limits and dead workers

The System panel's **Tasks at once** setting is **per worker**: every worker —
on the server box or on another machine — runs up to that many jobs at once,
so a worker on another server or container adds capacity instead of eating the
server box's slots. A worker with no saved setting uses `PDM_WORKER_CONCURRENCY`
(built-in 2). The host's setting applies to each worker on its next poll.

A worker beats into the registry every 20 s. When a worker stops beating for a
minute — it died, or lost its network — the workers put its `running` jobs back
in the queue on their next poll (each counts as one attempt; a job fails once
its attempts run out), and the System panel marks the worker offline. A job
whose worker is merely slow is left alone; a job of a worker the registry does
not know (an older build, a worker that died before its first beat) is not
requeued blindly, since something still has to settle it. Leases, cancel,
progress, retries and the audit trail work unchanged.

## Watching the workers

**System › System › Workers** (host admins) lists every registered worker: its
name, the job kinds it claims (an empty list reads as *every job kind*), its
build and host, whether it is online (a beat within the last minute — workers
beat every 20 s) and how many jobs it holds. A heartbeat prunes the rows a
worker has not beaten for 30 days. The Jobs view shows what is queued behind
them: a job whose kind no online worker lists waits there, not on the server
box.