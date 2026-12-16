# Systree

The systree is a single tree of named attributes for the entire
`mujina-miner` daemon, specified by MIP-0001. Components attach
measurements, configuration settings, and faults to paths in the tree;
the REST API and YAML configuration files read and write those same
paths.

This document has two parts. The first part describes the external
model seen through YAML configuration files and the REST API. The
second part describes the Rust API for exposing attributes from boards,
peripherals, and subsystems.

## Part 1: User Mental Model

### Paths and hierarchy

Each attribute in the systree sits at a path formatted as an RFC 6901
JSON Pointer, such as:

```text
/boards/bitaxe-gamma-e2f56f9b/regulators/core/voltage_v
```

The empty pointer (`""`, served at `/api/v0/`) is the root of the
miner. Inside a single segment name, a literal `/` escapes as `~1` and
a literal `~` escapes as `~0`. A trailing slash adds an empty segment,
so `/boards/` is distinct from `/boards`.

Under `/api/v0`, the URL path is the JSON Pointer into the systree.
Root settings such as `/target_power_fraction` and collections such as
`/boards/<key>/...` live in the tree today. `/miner` and `/sources`
still answer at their own routes until their fields move into the tree.

Branches such as `/boards/<key>/threads/0` exist because attributes lie
beneath them. Collections (`/boards`) and collection members
(`/boards/<key>`) have no scalar value. Instead, they attach branch
markers so an empty `/boards` collection renders as `{}` rather than
returning 404.

A board's key joins its model prefix and sanitized serial number in a
single segment (for example, `bitaxe-gamma-e2f56f9b`,
`emberone-00-184d7fe4`, or `cpu-miner-0`). Starting the key with the
model lets wildcard selectors target one board model.

YAML configuration files mirror the same tree. Each mapping key is one
path segment, and each scalar is the value at that path:

```yaml
target_power_fraction: 0.8
boards:
  bitaxe-gamma-e2f56f9b:
    regulators:
      core:
        target_max_voltage_v: 1.2
  emberone-00-*:
    threads:
      "*":
        target_power_fraction: 0.75
```

### Reports and settings

Three kinds of leaf attributes exist in the tree:

- **Reports** are read-only observations published by the daemon, such
    as `voltage_v`, `temperature_c`, `rpm`, and `hashes_per_s`. A
    client write to a report fails with 400. Sensor reports are often
    nullable; `null` means the read failed or no sensor is present.
- **Settings** are writable configuration attributes, such as
    `target_duty_percent`, `target_power_fraction`, and
    `chip_temperature_fault_c`. Nullable settings use `null` to mean
    the value is unset and the daemon decides. Writing `null` is an
    explicit value, not an absence.
- **Faults** are latched failure reasons raised by the daemon and
    cleared by a client write of `null` (see [Latched faults]).

Attribute names end in an SI-style unit suffix (`_v`, `_a`, `_w`,
`_hz`, `_c`, `_percent`, `_per_s`, `_fraction`) supplied by the
attribute's Rust type.

A `GET` request with `?origins=true` returns a JSON object with two
fields. `values` matches the normal response, and `origins` maps each
setting's full path to the layer that supplied its current value.
Reports and faults have no origin and do not appear in `origins`.

### Configuration layers and precedence

Configuration layers store what was configured; the systree stores what
is in effect. Layers apply from lowest to highest precedence:

| Origin        | Source                                                      |
|---------------|-------------------------------------------------------------|
| `builtin`     | Compiled default supplied when the setting attaches         |
| `admin`       | YAML configuration files (`config.yaml`, `config.d/*.yaml`) |
| `saved`       | Persisted client writes from `saved-config.yaml`            |
| `environment` | Mapped environment variables read once at startup           |
| `api`         | Client writes made during the current daemon run            |

The `Origin` enum also reserves `package`, `runtime`, and `argument`
slots for future MIP-0001 layers.

Client writes enter the `saved` layer with a session flag. During the
current run, session entries outrank `environment` and report origin
`api`, while competing by selector specificity against persisted
`saved` entries so resolution stays consistent across restarts. In a
configuration directory, client writes flush to `saved-config.yaml`
after a 500 ms debounce using write, sync, and atomic rename.

The daemon locates configuration files in this order, treating empty
environment variables as unset:

1. `MUJINA_CONFIG_FILE`: reads one YAML file. Client writes apply to
    the current run and are not saved to disk.
2. `MUJINA_DIR`: reads `config.yaml` followed by `config.d/*.yaml` in
    lexical order, and saves client writes to `saved-config.yaml`.
3. `.mujina/`: walks up from the working directory for a `.mujina`
    directory, using the same layout as `MUJINA_DIR`.
4. Defaults: runs on compiled defaults and environment variables, and
    saves nothing.

Sending `SIGHUP` reloads the `admin` YAML files without restarting. If
a file fails to parse or fails an attached setting's single-value
validator, the reload fails and the previous `admin` layer remains in
effect.

When resolving a setting, the tree walks matching layers from highest
to lowest. If a layer's value fails the setting's validator, the daemon
logs a warning and falls through to the next lower layer, reaching
`builtin` if none passes.

`DELETE /api/v0/<path>` removes all `saved` entries whose selector
begins with `<path>` (matched segment by segment, with `*` compared
literally) and uncovers the layer beneath.

When a board disconnects, it leaves the tree unless an entry in any
layer includes that board's exact key. A kept board remains with
`status` set to `absent`, its identity attributes (such as `model`),
and its settings, while its other reports and fault are removed. A
wildcard entry never keeps a disconnected board.

### Wildcard selectors

A selector is a path whose segments may contain `*`. Consecutive `*`
characters collapse into one `*`. Selectors support `*` only; `?` and
character classes are not wildcard syntax.

- A bare `*` segment matches any single segment name. It does not span
    multiple segments. `/boards/*/threads/*/target_duty_percent`
    matches that setting on all threads of all boards.
- A `*` beside literal characters matches any run of zero or more
    characters within that one segment.
    `/boards/emberone-00-*/threads/*/target_power_fraction` matches
    only EmberOne boards.

Layer precedence always outranks selector specificity. A wildcard entry
in a higher layer overrides an exact path in a lower layer. Within a
single layer, the tree compares matching selectors segment by segment
from left to right:

1. An exact segment beats a pattern segment, and a pattern segment
    beats a bare `*`.
2. Between two pattern segments, the pattern with more literal
    characters wins.
3. Distinct selectors with equal specificity break ties
    lexicographically by segment text so result order does not depend
    on map or file order.
4. Identical selectors in configuration files break ties in favor of
    the later entry, so a later drop-in file overrides an earlier one.

On the REST API, a `GET` on a wildcard path returns a JSON object keyed
by each full matched path, mapping each path to its leaf value or
nested branch subtree. A `PUT` or `PATCH` with `*` stores a standing
rule that applies to current and future matching settings. The daemon
refuses a wildcard write with 400 if any currently attached matching
attribute rejects the value, if it matches a report or a fault, or if
it crosses a branch/leaf boundary.

### Paired settings

Some settings constrain each other, such as a regulator's
`target_min_voltage_v` and `target_max_voltage_v`. A single-setting
validator inspects only one value, whereas a pair check inspects the
values both settings would take after an update finishes.

Moving both settings across the previous range (or setting minimum and
maximum equal to fix a voltage) requires one `PATCH` containing both
fields. Two separate `PUT` requests would pass through an invalid
intermediate pair and fail with 400.

A `DELETE` also fails with 400 if removing a saved entry leaves a
remaining `saved` or `api` entry in conflict with a pair constraint. If
a file reload or initial attachment produces a pair conflict from lower
layers, the daemon logs a warning and resets both settings in the pair
to their `builtin` defaults.

### Latched faults

A fault attribute (such as `/boards/<key>/fault` or
`/boards/<key>/threads/0/fault`) starts as `null` while the member's
`status` is `present`. When the daemon detects a failure, it raises the
fault reason and sets the member's `status` to `faulted` in one atomic
update.

A fault stays latched until a client clears it by writing `null` to the
fault's exact path:

```bash
curl -X PUT -H 'content-type: application/json' -d 'null' \
    http://127.0.0.1:7785/api/v0/boards/bitaxe-gamma-e2f56f9b/fault
```

Clearing a fault switches `status` back to `present` atomically. A
fault rejects any non-null write and cannot be cleared by a wildcard
rule. Clears are not written to configuration layers, so a restart does
not replay them.

A fault may attach a clear check (for example, checking that board
temperatures are below their fault thresholds). If the check fails
while the fault is active, the API returns 400 and the fault stays
latched. Clearing an inactive fault succeeds without running the check.

## Part 2: Rust Contributor Guide

### Declaring attributes and typed quantities

The systree defines two value traits in `crate::systree`:

- `AttributeValue` (`Clone + PartialEq + Send + Sync + 'static`):
    defines `const UNIT: Option<&'static str> = None` and
    `fn to_json(&self) -> Value`. Required for reports and faults.
- `SettingValue: AttributeValue + Sized`: adds
    `fn from_json(value: &Value) -> Result<Self, ValueError>`. Required
    for settings.

`systree/values.rs` implements both traits for `bool`, `u8`--`u64`,
`i8`--`i64`, `f32`, `f64`, `String`, and `Option<T>`. `Option<T>`
inherits `T::UNIT` and maps `None` to JSON `null`.

Typed physical quantities in `crate::types` define their own unit
suffixes once for the whole codebase:

| Type          | Suffix     | Traits                         |
|---------------|------------|--------------------------------|
| `Voltage`     | `_v`       | `AttributeValue, SettingValue` |
| `Current`     | `_a`       | `AttributeValue`               |
| `Power`       | `_w`       | `AttributeValue`               |
| `Frequency`   | `_hz`      | `AttributeValue, SettingValue` |
| `Temperature` | `_c`       | `AttributeValue, SettingValue` |
| `Ratio`       | `_percent` | `AttributeValue, SettingValue` |
| `HashRate`    | `_per_s`   | `AttributeValue`               |

Pass attribute names without the unit suffix when attaching them.
`Cursor::report` and `Cursor::setting` append `T::UNIT` automatically
(so `"voltage"` with `Option<Voltage>` attaches at `voltage_v`), and a
`debug_assert!` catches a duplicated suffix.

Each attached attribute returns a cloneable typed handle:

- `Report<T>` from `cursor.report(name, initial)`
- `Setting<T>` from `cursor.setting(name, default)` or
    `cursor.setting_checked(name, default, check)`
- `Fault<T>` from `cursor.fault(name, status)` or
    `cursor.fault_checked(name, status, check)`

### Attaching and detaching subtrees

Create a tree with `Tree::new(resolver: Arc<dyn Resolver>) -> Arc<Tree>`
and obtain a root `Cursor` via `tree.root()`. `Cursor` is cheap to
clone (`Arc<Tree>` plus `Path`). Descend with `cursor.child(segment)`
and attach attributes through the resulting cursor so components retain
typed handles and never assemble path strings at runtime.

For dynamic collections whose members come and go, mark the collection
and claim each member with RAII cleanup:

```rust
let boards = tree.root().collection("boards");
let (board, mut claim) = boards.member("bitaxe-gamma-e2f56f9b");
let model = board.report("model", "Bitaxe Gamma".to_string());
claim.keep(&model);

let status = claim.status().clone();
let fault = board.fault("fault", &status);
```

`collection` attaches a branch marker so `/boards` renders as `{}` when
empty. `member` clears any prior state under that key, attaches a
`status: Report<MemberStatus>` initialized to `MemberStatus::Present`,
and returns a `Claim`.

Keep the `Claim` alive for the lifetime of the member. Dropping `Claim`
removes the member's subtree and any pair checks referencing its
settings. If a configuration layer includes the member's exact key, the
tree instead switches `status` to `MemberStatus::Absent`, keeps reports
registered via `claim.keep` and all settings, and removes all other
reports and faults.

Boards should use `BoardAttributes::attach` or
`BoardAttributes::attach_usb` in `crate::board::attributes`, which
sanitize serial numbers (replacing `/`, `*`, `~`, and whitespace with
`_`) and attach the standard `model` and `status` attributes.

### Validation where settings enter

Attach single-setting validators with `Cursor::setting_checked`. The
systree provides two range helpers in `crate::systree`:

- `in_range(range)` for non-optional settings (`Setting<T>`), rejecting
    values outside an inclusive range
- `within(range)` for optional settings (`Setting<Option<T>>`),
    accepting `None` and validating `Some(value)` against the range

```rust
let duty = fan.setting_checked(
    "target_duty",
    None,
    within(Ratio::from_percent(0.0)..=Ratio::from_percent(100.0)),
);
let fault_c = thread.setting_checked(
    "chip_temperature_fault",
    Temperature::from_celsius(80.0),
    in_range(Temperature::from_celsius(0.0)..=Temperature::from_celsius(80.0)),
);
```

Attach cross-setting checks with `Cursor::check_pair(&first, &second,
check)`:

```rust
let min_v = core.setting_checked("target_min_voltage", None, within(limits.clone()));
let max_v = core.setting_checked("target_max_voltage", None, within(limits.clone()));
core.check_pair(&min_v, &max_v, |min, max| match (min, max) {
    (Some(lo), Some(hi)) if lo > hi => Err(format!("{lo} exceeds {hi}")),
    _ => Ok(()),
});
```

`check_pair` runs immediately against the values both settings resolved
to on attach (falling back both to defaults with a warning on conflict)
and runs on each subsequent `store`, `forget`, or `reload` that reaches
either setting. The check drops automatically when either setting
leaves the tree.

Two constraints apply to pair checks and `fault_checked` clear checks:

- Both closures run while the tree's write lock is active. Do not
    attach attributes or open a `ReadGuard` or `WriteGuard` inside a
    check closure.
- Because a kept board's settings can outlive the hardware driver, a
    check that inspects live hardware state should keep a weak
    reference and fall back to static limits once the hardware object
    drops.

### Publishing reports and observing changes

`Report<T>` and `Fault<T>` have no direct `set` method. Publish updates
through a `WriteGuard` obtained from `cursor.write()`:

```rust
let mut guard = board.write();
guard.set(&attrs.voltage, Some(Voltage::from_mv(1150)));
guard.set(&attrs.temperature, Some(Temperature::from_celsius(58.5)));
```

All writes made through one `WriteGuard` become visible atomically to
renders and `ReadGuard` readers. When `WriteGuard` drops, it releases
the tree lock first and then notifies subscribers once per attribute
whose value changed according to `PartialEq`. Raise faults through the
same guard with `guard.raise(&fault, reason)`, which updates the fault
and its linked `MemberStatus` together.

Reading a single attribute needs no guard (`handle.get()`). To read
multiple attributes from one consistent instant, open a `ReadGuard`
with `cursor.read()` and call `guard.get(&handle)` (implemented via
`Readable` for `Report`, `Setting`, and `Fault`). Keep guards short, do
not open a second guard on the same thread while one is active, and do
not attach attributes or call `render_json` while a guard is open.

Components never write to their own `Setting<T>` handles because values
arrive from the configuration layers. Observe changes in one of two
ways:

- For one setting or fault, call `.follow()`, which returns a
    `WatchStream<T>`. Its first `.next().await` yields the current
    value immediately, followed by each subsequent change.
- For multiple settings in a `tokio::select!` loop, call `.subscribe()`
    on each handle before reading the initial values with
    `borrow_and_update()`:

```rust
let mut min_rx = min_v.subscribe();
let mut max_rx = max_v.subscribe();

let initial = (*min_rx.borrow_and_update(), *max_rx.borrow_and_update());
apply(initial).await;

loop {
    tokio::select! {
        Ok(()) = min_rx.changed() => {
            apply((*min_rx.borrow_and_update(), *max_rx.borrow_and_update())).await;
        }
        Ok(()) = max_rx.changed() => {
            apply((*min_rx.borrow_and_update(), *max_rx.borrow_and_update())).await;
        }
    }
}
```

Subscribing before reading guarantees that a write occurring between
the initial read and the first `.changed().await` wakes the loop.
Because the tree commits all settings in one transaction before
notifying subscribers, both new values are already stored when either
receiver wakes.

### Testing patterns

For unit tests that do not exercise configuration layers, pass
`Unconfigured` as the resolver:

```rust
let tree = Tree::new(Arc::new(Unconfigured));
let root = tree.root();
let voltage = root.report("voltage", Some(Voltage::from_mv(1200)));
assert_eq!(root.render_json(), Some(json!({"voltage_v": 1.2})));
```

For tests that exercise client writes, wildcards, pair checks, or
`DELETE` behavior, wire an in-memory `Configuration`:

```rust
let config = Configuration::load(Location::Defaults).unwrap();
let tree = Tree::new(config.clone());
// Attach attributes, then call config.store(&tree, writes)
// or config.forget(&tree, &selector).
```

Two shared helpers reduce boilerplate across tests:

- `crate::testing::limits::attach_limits(&cursor)` attaches a
    `target_min_voltage_v` / `target_max_voltage_v` pair with
    `in_order` validation for testing pair constraints.
- `board::testing::BoardInTree` (internal to the `board` module)
    combines `Configuration::load(Location::Defaults)`, `Tree::new`,
    and `BoardAttributes::attach` with `store`, `clear`, and `read`
    helpers for board-level tests.

[Latched faults]: #latched-faults
