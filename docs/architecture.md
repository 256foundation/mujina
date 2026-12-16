# Mujina Miner Architecture

This document is an architectural overview of mujina-miner, Bitcoin
mining software written in Rust. It stays at the high level; for
specific files, types, and APIs, read the code.

## Overview

The miner is three subsystems working together: **Boards** do the
hashing and keep the hardware configured, powered, cooled, and
monitored; **the Mining core** schedules work from sources to chips
according to policy; and **the API** exposes telemetry and commands to
external clients.

```
     USB & hotplug                         HTTP clients
           |                                     |
           v                                     v
     +-----------+   reports & settings    +-----------+
     |  Boards   |<----------------------->|    API    |
     +-----------+                         +-----------+
            \                                   /
         HashThreads                telemetry & commands
                   \                     /
                    v                   v
                   +---------------------+
                   |     Mining core     |
                   +---------------------+
                              ^
                              |
                         Job sources
                        (Stratum, etc.)
```

The **backplane** glues Boards to everything else. It watches
transport events (USB hotplug today), spawns and tears down boards as
they come and go, and hands their HashThreads to the scheduler.

The **[systree](../mujina-miner/src/systree/README.md)** is one tree of
named values for the whole miner. Each value is an attribute with a
path, like a file in a filesystem. A board attaches its attributes
under its own path as it starts. A report is an attribute the board
writes and a client reads, such as a temperature. A setting is an
attribute a client writes and the board obeys, such as a fan duty. A
setting takes its value from configuration layers (compiled defaults,
configuration files, saved configuration, and the environment).

The subsystems don't call each other directly. Boards and the
scheduler write their attributes into the systree, and the API serves
the tree to HTTP clients. The scheduler also publishes a miner-level
stream covering each registered job source, and takes commands
through a channel. Neither the backplane nor the scheduler knows the
API exists.

The remaining sections cover each subsystem. **Boards** covers how the
hardware is organized and how drivers reach it. **Mining core** covers
how work and shares flow and how the scheduler mediates. **API**
covers what's exposed and how clients reach it. **Example
compositions** shows how the implemented boards fit it all together.

## Boards

```
                Board
                  |
          +-------+--------+
          |                |
          v                v
        ASICs        Peripherals
                     & mgmt-MCU services
          |                |
          |          hw_traits
          |          (I2C, GPIO, RGB, ...)
          |                |
          |          Mgmt protocol
          |                |
          +-------+--------+
                  |
                  v
              Transport
```

**Peripherals** are the non-ASIC chips on a board: fan controllers,
temperature sensors, power regulators. Their drivers are written
against hardware-interface traits, mainly I2C. The same driver can run
over a native Linux I2C bus (if the chip hangs off the host), an
adapter that tunnels I2C over the board's management protocol, or a
mock in tests. The EMC2101 fan controller driver runs unchanged on any
board that has one.

A **regulator** has more than one consumer. The hash thread needs
enough voltage for its clock, and a client may bound what the thread
gets. The `regulator` module puts one `Regulator` between them and the
regulator chip's driver, after the Linux kernel's regulator framework.
Each consumer asks for a range of voltage. The regulator sets the
lowest voltage that satisfies all consumers, refuses a request that
leaves no valid voltage, and alone writes the chip. A board builds one
from the chip's driver and its own hardware limits, and gives each
consumer (such as the hash thread and the API client) a handle.

**Mgmt-MCU services** live on the board's management MCU itself, not
on separate chips: GPIO pins, status LEDs, ADC channels. Their drivers
still use hw_traits for testability, but the trait implementations
come from the management protocol rather than from a chip-specific
driver.

**ASICs** don't go through hw_traits. Each chip family speaks its wire
protocol directly over serial bytes. A BM1370 driver exists to produce
BM1370 frames; there's no useful "swap the I/O" story that would
justify an abstraction, just needless indirection. The abstraction
that matters for ASICs is higher up: every mining worker exposes a
`HashThread` interface to the scheduler, regardless of chip family.

**Management protocols** let a board's MCU multiplex its operations
(GPIO, LED, I2C passthrough) onto one serial link. They also supply
the hw_trait implementations that peripheral and mgmt-MCU service
drivers use.

**Transport** carries raw bytes (USB serial today) and knows nothing
about protocols.

Each board composes the above for its specific hardware and owns the
lifecycle of what it builds.

A board's **monitor** reads the board's sensors at 2 s intervals and
publishes the readings in the systree. When a sensor reads at or above
its fault temperature, or the chip temperature fails to read while the
chips run, the monitor raises the board's fault and tells the hash
thread to stop. For most sensors, the monitor waits for three failing
passes in a row before faulting. The thread owns the chips' power and
turns it off. The monitor runs on, so the readings stay current, and
it tells the thread to run again when a client clears the fault.

## Mining core

```
  Job source  -->  Scheduler  -->  HashThread  -->  Chip(s)
                       ^                |
                       +---- shares ----+
```

**Job sources** produce mining work. A source might be a Stratum v1
pool, a synthetic generator for testing, or anything else that
supplies jobs. Multiple sources can run at once; the scheduler
mediates.

**The scheduler** is the hub. It pulls work from registered sources,
fans it out to hashing workers, collects the shares that come back,
filters them against the pool target, and sends the pool-worthy ones
to the originating source.

**HashThreads** are how the scheduler sees hashing workers. A board
exposes one or more of them: a single-chip Bitaxe exposes one, a
multi-chip chain exposes one per chain, the CPU backend exposes one
per configured thread. Whatever shape a board takes internally, the
scheduler sees a uniform interface for handing out work and receiving
shares.

**Chips** do the actual SHA-256 hashing, beneath the HashThread.

### Share filtering

Shares are filtered in three stages on the way back:

1. **Chip hardware target**: each chip is configured with a low
   difficulty target so it produces frequent shares for health
   monitoring, typically one per second per chip.
2. **Thread processing**: the HashThread hashes each reported share
   to determine what difficulty it actually meets, then forwards every
   share to the scheduler. Since the hash has to be computed to know
   the difficulty, filtering in the thread wouldn't save any work.
   Forwarding everything also gives the scheduler ground truth for
   per-thread hashrate.
3. **Scheduler filtering**: the scheduler checks each share against
   the pool target and sends only the pool-worthy ones to the source.
   Sub-pool shares still feed internal statistics and health
   monitoring.

## API

```
     CLI & other clients
             |
             v  (HTTP REST)
         API server
             |
             +<--> systree    (reports out, settings in)
             +<--> scheduler  (telemetry out, commands in)
```

The daemon exposes its state and a growing command surface over a REST
API. Talking to the daemon from outside goes through this API;
`mujina-cli` uses it today, but anything speaking HTTP can.

A URL below `/api/v0` is a path into the systree, so one mechanism
serves a single attribute, a whole board, or the entire miner. A read
returns the subtree at the path. A read of a path with a `*` returns a
JSON object keyed by each matched full path, mapping each path to its
matched leaf value or nested branch subtree. A write sets a setting,
and the component that attached the setting acts on the new value. A
Bitaxe applies a new fan duty this way, and the scheduler applies the
miner's share of full power. A client's core voltage bounds register
as another consumer request on that board's regulator alongside the
hash thread's request. A write of null to a `fault` clears a fault
that a board or a thread raised, and is not saved. See
[REST API](api.md) for how to list the paths, and for the
configuration layers behind a setting.

Two documents are not in the tree yet. The scheduler publishes the
miner's totals and its job sources on a telemetry channel, which the
API serves at `/miner` and `/sources`. Pause and resume reach the
scheduler through a command channel.

The API publishes an OpenAPI schema and serves a Swagger UI covering
`/miner`, `/sources`, `/health`, and the generic systree routes (`/`
and `/{path}`). Individual systree attributes are typed in Rust rather
than in fixed document structs, so they have no schema entries. The
`/api/v0` prefix signals that the contract is unstable.

A WebSocket channel for streaming telemetry is on deck, so UIs can
reflect live changes without polling.

The server binds to localhost by default. There's no authentication,
so binding to a public address would be unsafe; the daemon logs a
warning when started with a non-loopback bind.

## Example compositions

Three boards are implemented today, each using the abstractions
differently.

**Bitaxe Gamma**, a single-chip board:
- ASICs: 1 BM1370 (BM13xx family)
- HashThreads exposed: 1
- Peripherals: EMC2101 fan controller, TPS546 power regulator
- Management channel: RHAP over USB serial

**EmberOne00**, a multi-chip chain:
- ASICs: 12 BM1362 (BM13xx family)
- HashThreads exposed: 1 (one thread drives the chain)
- Peripherals: TPS546 power regulator, TMP1075 / TMP451 temperature
    sensors, RGB status LED
- Management channel: RHAP over USB serial

**CPU backend**, a virtual board:
- ASICs: none; software SHA-256 instead
- HashThreads exposed: N (configurable)
- Peripherals: none
- Management channel: none

All three slot into the same scheduler, API, and job sources. That's
the point of the abstractions above.
