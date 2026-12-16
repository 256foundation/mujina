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
| `_fraction`  | share of a whole, 0--1 |

An attribute's name ends in its unit, and its Rust type supplies
the suffix, so all attributes of one type take the same suffix.
Hashrate is `hashes_per_s`.

### Numbers

Numeric settings accept bare JSON numbers, not quoted strings.
Integers and decimals are both accepted, so `1` and `1.0`, or
`60` and `60.5`, are all valid.

### Chips

A thread driving a chain of BM13xx chips exposes a `chips` subtree
with one node per chip, keyed by chain index. Each chip node
reports:

- `address`: the chip's assigned serial address
- `nonces`: total nonces reported since the thread started
- `hardware_errors`: reported nonces whose hash missed the chip's
    ticket mask
- `core_register_reports`: unsolicited core register responses sent
    by the chip, including during bring-up
- `estimated_hashes_per_s`: hashrate estimated from the chip's
    nonces over the last five minutes

A BM1362 encodes its address into each nonce, so the daemon
attributes each nonce to its chip. A BM1370 does not, so its nonces
are attributed only on a single-chip chain.

### Power

`target_power_fraction` at the root of the tree is the share of
full power a client asks of the whole miner, 0.0--1.0, where 0.0 is
off and 1.0, the default, is full. The scheduler gives each thread
that share. A BM13xx thread has a `target_power_fraction` of its
own, unset by default. A value written there takes the place of the
miner's share for that thread, and writing `null` or deleting it
returns the thread to the miner's share. A CPU thread has
`target_duty_percent` in its place (see [CPU mining](cpu-mining.md)).

Each thread type defines how it scales its power. A BM13xx thread
models its power as core voltage squared times clock, picks the
clock whose modeled power is that share of full, and ramps the
chain to that operating point. An operating point is a clock and
the voltage the chips need at it, and each step of a ramp is a
transition. The voltage in the model is the one its voltage curve
gives, or the one the regulator gives when that is higher (see
[Voltage](#voltage)). At 0.0 the thread keeps the chain in reset
with the rail off, and keeps its work for when the share comes
back. A CPU thread scales its default duty.

Each thread reports the rate at which it hashes in `hashes_per_s`.
The rate is one the thread knows, and never an estimate from the
shares it found. A BM13xx thread computes it from its clock and
its chain, so it moves as soon as the operating point does. A CPU
thread counts each hash, so its rate is exact and covers the last
five seconds. A BM13xx thread that ends by itself, as when the
stream of responses from its chips closes, sets its `status` to
`absent` and its `hashes_per_s` to 0.

A board may cap its thread's power. Each thread reports
`power_ceiling_fraction`, the highest share of full power the board
allows, and `power_fraction`, the share it runs at. That share is
the requested share or the ceiling, whichever is smaller, and less
when a voltage limit stops its clock short (see [Voltage](#voltage)).
A CPU thread reports its duty as a fraction of 100% (0.0--1.0), so
the default 50% duty reads `0.5`, 100% duty reads `1.0`, and
`power_ceiling_fraction` reads `1.0`.

An EmberOne keeps its chip diode under
`chip_temperature_throttle_c`, a setting on the thread defaulting
to 68 C. On each 2 s pass, the board moves the ceiling by half a
percent of full power for each degree the chip sits from that
temperature, down when over and up when under. The ceiling creeps
rather than jumps, so it settles where the chip stays at the
throttle temperature instead of hunting with the die. The board
sends the thread a new ceiling only when the ceiling has moved by
5% of full power or reached 0.0 or 1.0, so a client sees
`power_ceiling_fraction` change in steps. A thread reporting a
ceiling under 1.0 is throttled by heat. The requested share stands
and is honored again as the chip cools. The throttle temperature is
one value for the chain, read at the one diode the board measures.
A client may set it in the range 40--80 C. The board throttles at
5 C under the chip's fault temperature where that is lower, so that
it throttles before it stops the chain (see [Faults](#faults)).

```bash
# Run the whole miner at half power
curl -X PUT -H 'content-type: application/json' -d '0.5' \
  http://127.0.0.1:7785/api/v0/target_power_fraction

# Set one thread to 75% regardless of the miner's share
curl -X PUT -H 'content-type: application/json' -d '0.75' \
  http://127.0.0.1:7785/api/v0/boards/emberone-00-184d7fe4/threads/0/target_power_fraction
```

### Voltage

A regulator sets the lowest voltage that suits all who ask it. A
BM13xx thread asks for what its chips need at their clock, from a
voltage curve for the chip model, and a client may add a request
of its own. `voltage_v` under the regulator is the voltage
measured at its output.

A client asks through two settings on the regulator,
`target_min_voltage_v` and `target_max_voltage_v`, each unset by
default:

- The minimum alone is a floor. The regulator gives the thread's
    need or the floor, whichever is higher.
- The maximum alone is a cap. The thread's clock stops where its
    need reaches the cap.
- The two set equal fix the voltage. Write both in one PATCH. Two
    PUTs pass through a minimum above the maximum, which the daemon
    refuses.

A client's request does not override the thread's. A maximum
below what the thread needs now is refused with 400. The answer
gives the range asked and the range left, and the low end of the
range left is what the thread needs:

```
1.000 V to 1.100 V is not available; the board and the other consumers leave 1.150 V to 1.300 V
```

A client that wants less voltage lowers the thread first, with
`target_power_fraction`. A minimum above what the chip model
allows, and a minimum above the maximum, get the same answer. A
thread whose chain is off (stopped, failed to start, or at a
power fraction of zero) asks for no voltage, so a client may then
write a maximum below what the thread needed while it ran. A
maximum from a configuration file is in place before the thread
starts, so it limits the thread from the beginning. When a reload
of the configuration files leaves the two settings in conflict
with another consumer, both return to unset, and the daemon logs
a warning.

Both settings stay inside the board's own limits, which are
1.0--1.3 V on a Bitaxe Gamma and 3.0--4.0 V on an EmberOne, whose
rail feeds twelve chips in series.

When a maximum stops a thread short of its target clock, the thread
runs at the clock it reached and reports that clock in
`hashes_per_s` and `power_fraction`. It resumes ramping when the
client raises or deletes the maximum. A transition that fails, as
at a failed write to the chips, also leaves the thread at the clock
it reached, reporting that clock. The next event from the regulator
or change of the power fraction makes the thread try again. Under a
minimum above its curve, a thread runs a slower clock, so that it
draws the share of full power it was asked for.

`chip_voltage_offset_v` on the thread shifts the curve itself. It
is in volts for each chip, 0.0 by default, added at any clock,
and a negative value lowers the voltage. On an EmberOne an offset
of -0.01 lowers the rail by 0.12 V. The thread ramps to the new
voltage, about ten seconds for 0.2 V on a Bitaxe. The power
model follows the shifted curve, so full power is still the
default clock, and below full power an offset also moves the clock
a little. The board's limits still apply. The voltage does not go
below the board's minimum, and the thread does not reach a clock
whose voltage would pass the maximum.

```bash
# Never let a Bitaxe's core rail pass 1.2 V
curl -X PUT -H 'content-type: application/json' -d '1.2' \
  http://127.0.0.1:7785/api/v0/boards/bitaxe-gamma-e2f56f9b/regulators/core/target_max_voltage_v

# Fix it at 1.15 V
curl -X PATCH -H 'content-type: application/json' \
  -d '{"target_min_voltage_v": 1.15, "target_max_voltage_v": 1.15}' \
  http://127.0.0.1:7785/api/v0/boards/bitaxe-gamma-e2f56f9b/regulators/core

# Try 20 mV less at any clock
curl -X PUT -H 'content-type: application/json' -d '-0.02' \
  http://127.0.0.1:7785/api/v0/boards/bitaxe-gamma-e2f56f9b/threads/0/chip_voltage_offset_v
```

### Faults

A board and a BM13xx thread each have a `fault` and a `status`.
While all is well, `fault` is null and `status` reads `present`.
When the board or the thread fails, its `fault` gives the reason
and its `status` reads `faulted`. The two change together.

| Where  | `fault`               | Reason                                 |
|--------|-----------------------|----------------------------------------|
| Board  | `over_temperature`    | A sensor reached its fault temperature |
| Board  | `temperature_unknown` | The chip's temperature did not read    |
| Thread | `start_failed`        | The chips did not start                |

A board's monitor reads its sensors in 2 s passes. A board faults
at once or after 3 bad passes in a row:

- A Bitaxe faults after 3 passes with its chip at or above the
    chip's fault temperature, or with the chip's temperature not
    read. It counts no pass while the chip is in reset or recently
    left reset.
- An EmberOne faults at once when its chip's temperature, a mean
    of the last 8 readings, is at or above the chip's fault
    temperature. It faults after 3 passes with a board sensor at or
    above its fault temperature. Both apply with the core rail on or
    off, so a board can fault with its chain off. It counts a chip
    temperature that does not read only while the rail is on.

A board that finds a second reason while its fault is set keeps
the first reason in `fault`.

A fault stays until a client clears it, and the chain does not
start again before that. A client clears a fault with a write of
null to it:

```bash
curl -X PUT -H 'content-type: application/json' -d 'null' \
  http://127.0.0.1:7785/api/v0/boards/bitaxe-gamma-e2f56f9b/fault
```

The daemon does not save that write, so a restart does not repeat
it. A `fault` takes no value but null, and a rule with a `*` cannot
clear one.

A board that faults stops its chain. Its thread turns the chips and
the core rail off, reports a `hashes_per_s` of zero, and keeps its
work. If the write that powers down the chain fails, the thread
retries every second until it succeeds. The thread did not fail, so
its own `status` stays `present`. The board goes on reading its
sensors, so its temperatures stay current while it cools. A Bitaxe
cannot read its chip's temperature while the chip is off, so that
one value reads null there. A Bitaxe also runs its fan at full
speed from the stop until a client writes the fan's duty or clears
the fault.

While its fault is set, a board refuses a clear, with 400, if a
sensor it can read is at or above its fault temperature. A clear
of a fault that is not set passes. The check uses the fault
temperatures from before the request, so a PATCH that clears a
fault and changes a fault temperature is checked against the old
temperature. After a clear the thread starts the chain again if
it has work. A board that is still too hot stops again.

The fault temperatures are settings. `chip_temperature_fault_c` on
the thread is the chip's, 85 C on an EmberOne and 80 C on a Bitaxe.
`pcb_temperature_fault_c` on an EmberOne is for its two board
sensors, 70 C. A client may lower a fault temperature down to 0 C
and may not raise it above the built-in default. A chip's fault
temperature may be lowered alone, past the throttle temperature.
The EmberOne then throttles 5 C under it.

```bash
# Stop an EmberOne's chain at 60 C, and throttle it from 55 C
curl -X PUT -H 'content-type: application/json' -d '60' \
  http://127.0.0.1:7785/api/v0/boards/emberone-00-184d7fe4/threads/0/chip_temperature_fault_c
```

A thread faults with `start_failed` when its chips do not come up:
they do not answer, their count is wrong, or a register does not
read back as written. The thread turns the chips and the rail off
and waits for a clear. A regulator that is not ready does not raise
a fault. For example, an EmberOne on USB with its 12 V supply off
waits for the regulator, and its thread starts once the 12 V supply
comes on.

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
