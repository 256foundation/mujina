# REST API

Mujina exposes an HTTP API on port 7785 (ASCII "MU") for
monitoring and control. It binds to localhost by default. Set
`MUJINA_API_LISTEN` to override the listen address:

```bash
MUJINA_API_LISTEN="0.0.0.0" cargo run
```

The port defaults to 7785 if not specified, or you can
override it with `MUJINA_API_LISTEN="0.0.0.0:9000"`.

The API currently has no authentication or encryption, so
binding to a non-localhost address exposes it to the network
without access control. These will be addressed later.

An OpenAPI spec is served at `/api/v0/openapi.json`. A Swagger
UI is available at `/swagger-ui` for interactive browsing.

## Versioning

All endpoints live under `/api/v0/`. The v0 prefix signals an
unstable API: breaking changes are expected until Mujina
matures. Once the API stabilizes it will move to v1, and
backwards-incompatible changes will increment the version
number from there.

## Data model

The API is a view over the systree, the one tree of the miner's
values. A URL below `/api/v0` is the JSON Pointer into that tree,
so `/boards` returns all boards and
`/boards/bitaxe-gamma-e2f56f9b/regulators/core/voltage_v` returns
one reading. The same URL a client reads is the URL it writes.

A setting is a value a client may write, such as a fan's
`target_duty_percent`. The daemon reports the other values. A GET
of `/api/v0/boards` on a running daemon, or
`mujina-cli api boards`, returns each value the boards have,
nested by path. A read with `?origins=true` also lists the
settings among them by full path (see [The systree](#the-systree)),
so any value absent from that list is reported by the daemon.

Two documents are not in the tree yet and answer at their own
paths. `/miner` gives the scheduler's totals and `/sources` gives
the job sources. Both move into the tree when it has what they
report.

## Conventions

### Null values

Sensor readings (`rpm`, `temperature_c`, `voltage_v`, etc.) are
nullable. A null value means the hardware read failed or the
sensor is not present. Clients should treat null as "unknown,"
not zero.

Settings such as `target_duty_percent` are also nullable. Null
means no client has set the value and the daemon decides it, which
for a fan is full power until a thermal control loop exists. Null
is a value a client can write, not an absence.

### Units

All values are in raw SI-ish units. Clients are responsible for
formatting and unit conversion.

| Field suffix | Unit                   |
|--------------|------------------------|
| `_secs`      | seconds                |
| `_c`         | degrees Celsius        |
| `_v`         | volts                  |
| `_a`         | amperes                |
| `_w`         | watts                  |
| `_hz`        | hertz                  |
| `rpm`        | revolutions per minute |
| `_per_s`     | events per second      |
| `_percent`   | percent                |

An attribute's name ends in its unit, and its Rust type supplies
the suffix, so all attributes of one type take the same suffix.
Hashrate is `hashes_per_s`.

### Naming

A board's key is its model and its serial joined, one segment, as
in `bitaxe-gamma-e2f56f9b`, so `/boards` stays a flat list. It
reads as `{}` while no board is attached. Sources are identified
by a URL-friendly `name` field.

## Endpoints

The OpenAPI spec at `/api/v0/openapi.json` is the authoritative
reference for `/miner`, `/sources`, and `/health`, and also lists the
generic systree routes (`/` and `/{path}`). This table is a summary
and may not be exhaustive.

### Miner (aggregate)

| Method | Path         | Description                      |
|--------|--------------|----------------------------------|
| GET    | `/miner`     | Full state snapshot              |
| PATCH  | `/miner`     | Update miner config (e.g. pause) |

### Sources

| Method | Path              | Description          |
|--------|-------------------|----------------------|
| GET    | `/sources`        | List job sources     |
| GET    | `/sources/{name}` | Single source detail |

### Health

| Method | Path      | Description          |
|--------|-----------|----------------------|
| GET    | `/health` | Returns "OK"         |

### The systree

| Method | Path      | Description                                 |
|--------|-----------|---------------------------------------------|
| GET    | `/{path}` | The subtree at this path                    |
| PUT    | `/{path}` | Replace the value at this path              |
| PATCH  | `/{path}` | Replace the values a partial document gives |
| DELETE | `/{path}` | Forget what a client wrote at or under it   |

```bash
curl http://127.0.0.1:7785/api/v0/boards/bitaxe-gamma-e2f56f9b
curl -X PUT -H 'content-type: application/json' -d '60' \
  http://127.0.0.1:7785/api/v0/boards/bitaxe-gamma-e2f56f9b/fans/0/target_duty_percent
```

A PUT takes one value. A PUT whose body is a mapping is refused
with 400, and the answer points to PATCH, which takes a partial
document.

For GET, PUT, and PATCH, the daemon answers 404 only when nothing
exists at or under the URL. A request to a URL that exists answers
400 when it cannot be served, such as a PUT to a branch, a PATCH
with a name that matches nothing under the URL, or a value that an
attribute refuses. Error responses across the API return
`application/json` with a JSON error envelope:

```json
{"error": "no attribute at /boards/bitaxe-gamma-e2f56f9b/bogus"}
```

When multiple writes in one PATCH are refused, the `error` string
lists each refusal on its own line.

A setting takes its value from the configuration layers. From
lowest to highest they are the default built into the daemon, the
configuration files, saved configuration, and the environment. An
entry is one path, or one rule with a `*`, and its value, in one
layer. Within a layer, selector specificity decides. A client's
writes live in the saved layer with a session flag, so specificity
stays consistent across restarts while writes from the current run
still outrank the environment and report origin `api`.

The daemon locates its configuration files in this order, treating
empty environment variable values as unset:

1. `MUJINA_CONFIG_FILE`: reads one YAML file. Client writes take
    effect for the current run and are not saved to disk.
2. `MUJINA_DIR`: reads `config.yaml` and `config.d/*.yaml` from that
    directory and saves client writes to `saved-config.yaml` inside
    it.
3. `.mujina/`: walks up from the working directory looking for a
    `.mujina` directory, using the same layout as `MUJINA_DIR`.
4. Defaults: runs on compiled defaults and the environment, and
    saves nothing.

A read with `?origins=true` answers with two documents. `values`
is what the read gives without the query. `origins` maps the full
path of each setting in it to the layer its value came from:
`builtin`, `admin` (a configuration file), `saved`, `environment`,
or `api`. A value the daemon reports has no origin. The query
works on a rule's URL too. A read of
`/boards/bitaxe-gamma-e2f56f9b/fans/0?origins=true` gives:

```json
{
  "values": {"duty_percent": 60.0, "rpm": 4100, "target_duty_percent": 60.0},
  "origins": {"/boards/bitaxe-gamma-e2f56f9b/fans/0/target_duty_percent": "api"}
}
```

A name in saved configuration is a value or a branch, and never
both. A write whose path crosses a saved entry, with a branch in
one where the other has a value, is refused with 400, and the
answer gives the entry. A DELETE of the entry by its own URL
removes it.

A board leaves the tree when it is unplugged, unless an entry in
any layer includes the board's own key, as in
`/boards/bitaxe-gamma-e2f56f9b/fans/0/target_duty_percent`.
Such a board stays with its `model`, its settings, and a `status`
of `absent`, and without its readings, until the last such entry
goes. A rule with a `*` in the key includes no one board, so it
keeps none. A board plugged back in starts over with fresh
readings and the settings its entries give it.

A path follows RFC 6901, so a `/` inside a name is written `~1`
and a `~` is written `~0`. A percent-encoded slash, `%2F`, does
not stand for one, because the URL is decoded before the pointer
is read. A trailing slash adds an empty last name, so `/boards/`
is not `/boards`.

A PATCH is taken whole or not at all. Where an attribute refuses
one of its values, the others are not written either, and the
answer lists each value refused, one to a line. The settings in
one PATCH change together. `PATCH /api/v0` itself takes a document
for the whole miner.

A `*` in a write is a standing rule. It applies to each matching
attribute, including attributes that appear later. A `*` alone
stands for any one name, and a `*` beside other text matches
within that one segment, so `/boards/emberone-00-*/threads/*`
matches all threads of all EmberOnes. Where two rules match, the
one spelling out more of the path wins. A rule that matches
nothing yet is accepted. A rule whose path is a branch on the way
to an attribute that exists is refused with 400, as the same
write without the `*` is.

A DELETE forgets what a client wrote at the path and under it, so
the layer beneath takes over again, and answers with what is then
in effect there. `DELETE /boards/emberone-00-184d7fe4` forgets what
a client wrote for that board. It leaves a rule for all boards in
place, since a rule is forgotten only by a DELETE of its own URL.
A DELETE answers 404 when a client wrote nothing at or under its
URL, and 400 when removing an entry leaves a remaining saved entry
in conflict with a pair constraint.

A PUT, a PATCH, or a DELETE that leaves nothing at its URL answers
204 with no content. A DELETE does so when it forgets the last
entry for a board that is not plugged in.

A rule is refused when an attribute it matches now refuses the
value, when it matches a value the daemon reports or a `fault`, or
when it descends below an existing leaf attribute. The answer to a
wildcard PUT, PATCH, GET, or DELETE is a JSON object keyed by full
matched path, mapping each path to its leaf value or nested branch
subtree, and is `{}` while nothing matches:

```json
{"/boards/bitaxe-gamma-e2f56f9b/fans/0/target_duty_percent": 60.0}
```

All paths are relative to `/api/v0`.

## Types

The `/miner` and `/sources` documents are defined in Rust in the
`api_client::types` module
(`mujina-miner/src/api_client/types.rs`), and the OpenAPI schema
is derived from them automatically. The values in the systree are
typed at their attributes rather than in a document struct, so
they have no schema entry.
