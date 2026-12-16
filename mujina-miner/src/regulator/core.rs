//! The regulator core, which decides and writes.

use std::collections::BTreeMap;
use std::mem;
use std::ops::RangeInclusive;
use std::sync::{Arc, Weak};
use std::time::Duration;

use parking_lot::Mutex;
use tokio::runtime::Handle;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::time;

use super::constraints::Constraints;
use super::consumer::{Consumer, ConsumerId};
use super::driver::{Driver, DriverError};
use super::error::Error;
use super::event::Event;
use crate::tracing::prelude::*;
use crate::types::Voltage;

/// One voltage regulator and the requests of its consumers.
///
/// The counterpart of the kernel's `regulator_dev` and of its
/// regulator core. It keeps the constraints and each consumer's
/// request, decides the set point and the output state from them,
/// and is the only caller of the driver. A clone is another handle
/// on the same regulator.
#[derive(Clone)]
pub struct Regulator {
    shared: Arc<Shared>,
}

impl Regulator {
    /// Creates a regulator from a chip's driver and its constraints.
    ///
    /// Writes nothing. The set point is the constraint minimum
    /// until a consumer asks for more, and the chip gets it with
    /// the first call that writes.
    ///
    /// # Panics
    ///
    /// Panics if the voltage range of the constraints is empty.
    pub fn new(driver: Box<dyn Driver>, constraints: Constraints) -> Self {
        assert!(
            !constraints.voltage.is_empty(),
            "a regulator's constraints must allow at least one voltage"
        );

        let initial = *constraints.voltage.start();
        let table = Table {
            consumers: BTreeMap::new(),
            next_id: 0,
            set_point: initial,
            last_notified_voltage: initial,
        };
        let chip = Chip {
            driver,
            set_point: None,
            on: Some(false),
        };
        Self {
            shared: Arc::new(Shared {
                constraints,
                chip: AsyncMutex::new(chip),
                table: Mutex::new(table),
            }),
        }
    }

    /// Returns a handle for one more consumer.
    ///
    /// The name appears in logs. The consumer starts with no
    /// voltage request and without the output enabled.
    pub fn consumer(&self, name: &str) -> Consumer {
        let (id, notify) = self.shared.table.lock().add(name);
        Consumer::new(self.clone(), id, notify)
    }

    /// Returns the constraints the regulator was created with.
    pub fn constraints(&self) -> &Constraints {
        &self.shared.constraints
    }

    /// Returns the present set point.
    ///
    /// This is the voltage the regulator last wrote to the chip,
    /// so during a move the output is still on its way to it.
    /// While the driver cannot write the chip, it is the voltage
    /// the regulator has decided on. It keeps its value while the
    /// output is off.
    pub fn voltage(&self) -> Voltage {
        self.shared.table.lock().set_point
    }

    /// Returns whether the output is on, as the regulator records it.
    ///
    /// The counterpart of the kernel's `regulator_is_enabled`. The
    /// answer comes from the consumers' enables and not from a read
    /// of the chip, so it needs no `await` and does not wait for a
    /// move in progress. It is true while at least one consumer has
    /// the output enabled.
    ///
    /// A call that turns the output on or off changes the answer as
    /// its write starts, so during the write and the turn-on time
    /// the answer is the state the call asks for. A write that fails
    /// restores the earlier answer. After a failed enable the answer
    /// is false, and after a failed disable or forced turn-off it is
    /// true, although the write may have reached the chip. The
    /// regulator then counts the chip's state as unknown and writes
    /// it at the next call that turns the output on or off.
    pub fn is_enabled(&self) -> bool {
        self.shared.table.lock().output_wanted()
    }

    /// Returns the range that is left to one consumer.
    ///
    /// The constraints and the requests of the other consumers
    /// leave this range, and the regulator refuses a request from
    /// the consumer that has no voltage in it. The call needs no
    /// `await` and does not wait for a move in progress, so a
    /// setting's validator can use it. The answer may be out of
    /// date by the time the consumer makes its request.
    pub fn available_to(&self, consumer: ConsumerId) -> RangeInclusive<Voltage> {
        self.shared
            .table
            .lock()
            .range_without(&self.shared.constraints.voltage, Some(consumer))
    }

    /// Writes the set point to the chip again.
    ///
    /// The counterpart of the kernel's `regulator_sync_voltage`. A
    /// board calls it after it has configured a chip that was not
    /// ready, or one that lost its state, so the requests recorded
    /// meanwhile take effect. It writes the set point alone, resets
    /// the recorded output state to unknown, clears each consumer's
    /// enable so consumers re-enable cleanly, and sends
    /// [`Event::Ready`] to each consumer.
    ///
    /// # Errors
    ///
    /// [`Error::Driver`] with [`DriverError::NotReady`] while the
    /// driver still cannot write the chip, and with
    /// [`DriverError::Failed`] when the write failed.
    pub async fn sync(&self) -> Result<(), Error> {
        let mut chip = self.shared.chip.lock().await;

        // Reconcile an output left on after a consumer dropped
        // outside a Tokio runtime before resetting state.
        if chip.on != Some(false) {
            self.turn_off_unless_wanted(&mut chip).await?;
        }

        chip.set_point = None;
        self.follow_requests(&mut chip, None).await?;

        // The chip may have lost its state (for example after power
        // loss and re-init), so mark output state unknown and clear
        // consumer enables so re-enabling after Event::Ready writes
        // to the chip.
        chip.on = None;
        {
            let mut table = self.shared.table.lock();
            for entry in table.consumers.values_mut() {
                entry.enabled = false;
            }
        }
        // A consumer that found the chip not ready may try again.
        self.tell_others(None, Event::Ready);
        Ok(())
    }

    /// Turns the output off whatever the consumers want.
    ///
    /// The counterpart of the kernel's `regulator_force_disable`,
    /// for a board's emergency stop. It writes the chip even when
    /// the record says the output is off. Unlike the kernel, it
    /// also clears each consumer's enable, so the record agrees
    /// with the output and a consumer may enable it again later.
    /// The voltage requests stay.
    ///
    /// The call waits for a move in progress to finish first.
    ///
    /// # Errors
    ///
    /// [`Error::Driver`] when the output could not be turned off.
    /// The enables then stay recorded.
    pub async fn force_disable(&self) -> Result<(), Error> {
        let mut chip = self.shared.chip.lock().await;

        chip.force_off().await?;
        let mut table = self.shared.table.lock();
        for entry in table.consumers.values_mut() {
            entry.enabled = false;
        }
        Ok(())
    }

    /// Returns a handle that does not keep the regulator alive.
    pub(super) fn downgrade(&self) -> WeakRegulator {
        WeakRegulator {
            shared: Arc::downgrade(&self.shared),
        }
    }

    /// Replaces a consumer's voltage request and moves the output.
    ///
    /// `None` withdraws the request, and writes nothing when the
    /// consumer has none. Returns the set point that results.
    pub(super) async fn request(
        &self,
        consumer: ConsumerId,
        asked: Option<RangeInclusive<Voltage>>,
    ) -> Result<Voltage, Error> {
        let mut chip = self.shared.chip.lock().await;

        let (earlier, changed) = {
            let mut table = self.shared.table.lock();
            let clamped = match asked {
                Some(asked) => {
                    let limits = &self.shared.constraints.voltage;
                    table.check(limits, consumer, &asked)?;
                    let low = (*asked.start()).max(*limits.start());
                    let high = (*asked.end()).min(*limits.end());
                    Some(low..=high)
                }
                None => None,
            };
            let entry = table.entry(consumer);
            let changed = entry.request != clamped;
            (mem::replace(&mut entry.request, clamped), changed)
        };

        // Reconcile an output left on after a consumer dropped
        // outside a Tokio runtime.
        if chip.on != Some(false) {
            match self.turn_off_unless_wanted(&mut chip).await {
                Ok(()) | Err(DriverError::NotReady) => {}
                Err(DriverError::Failed(error)) => {
                    warn!(%error, "Could not turn an unwanted output off");
                }
            }
        }

        // A withdrawal of nothing leaves the decision as it was. A
        // chip that needs the set point again gets it from `sync`.
        if !changed && earlier.is_none() {
            return Ok(self.voltage());
        }

        // Told before the write, so a caller that gives up part-way
        // does not leave the others unaware of the new request.
        if changed {
            self.tell_others(Some(consumer), Event::RequestsChanged);
        }

        match self.follow_requests(&mut chip, Some(consumer)).await {
            Ok(given) => Ok(given),
            // The request stays on record for `sync` to write.
            Err(DriverError::NotReady) => Ok(self.voltage()),
            Err(failed @ DriverError::Failed(_)) => {
                self.shared.table.lock().entry(consumer).request = earlier;
                if changed {
                    self.tell_others(Some(consumer), Event::RequestsChanged);
                }
                Err(failed.into())
            }
        }
    }

    /// Records a consumer's enable and turns the output on.
    pub(super) async fn enable(&self, consumer: ConsumerId) -> Result<(), Error> {
        let mut chip = self.shared.chip.lock().await;

        // The chip must have the right set point before its output
        // comes up. Run this before recording the enable so dropping
        // the future during the set-point write does not strand
        // `enabled` true.
        self.follow_requests(&mut chip, Some(consumer)).await?;

        let earlier = mem::replace(&mut self.shared.table.lock().entry(consumer).enabled, true);
        chip.turn_on(self.shared.constraints.turn_on_time)
            .await
            .map_err(|error| {
                self.shared.table.lock().entry(consumer).enabled = earlier;
                Error::from(error)
            })
    }

    /// Clears a consumer's enable and turns off an unwanted output.
    pub(super) async fn disable(&self, consumer: ConsumerId) -> Result<(), Error> {
        let mut chip = self.shared.chip.lock().await;

        let earlier = mem::replace(&mut self.shared.table.lock().entry(consumer).enabled, false);
        self.turn_off_unless_wanted(&mut chip)
            .await
            .map_err(|error| {
                self.shared.table.lock().entry(consumer).enabled = earlier;
                Error::from(error)
            })
    }

    /// Removes a consumer that is going away.
    ///
    /// Called from `Drop`, which cannot wait for the chip, so a
    /// task on the runtime brings the chip to the new decision.
    /// Outside a runtime the chip follows at the next call that
    /// writes.
    pub(super) fn withdraw(&self, consumer: ConsumerId) {
        let Some(entry) = self.shared.table.lock().consumers.remove(&consumer) else {
            return;
        };
        debug!(consumer = %entry.name, "Regulator consumer went away");
        if entry.request.is_none() && !entry.enabled {
            return;
        }
        if entry.request.is_some() {
            self.tell_others(Some(consumer), Event::RequestsChanged);
        }

        let Ok(runtime) = Handle::try_current() else {
            return;
        };
        let regulator = self.clone();
        runtime.spawn(async move { regulator.follow_withdrawal(consumer).await });
    }

    /// Brings the chip to the decision after a consumer went away.
    async fn follow_withdrawal(&self, consumer: ConsumerId) {
        let mut chip = self.shared.chip.lock().await;

        match self.turn_off_unless_wanted(&mut chip).await {
            Ok(()) | Err(DriverError::NotReady) => {}
            Err(DriverError::Failed(error)) => {
                warn!(%error, "Could not turn the output off after a consumer went away");
            }
        }
        match self.follow_requests(&mut chip, Some(consumer)).await {
            Ok(_) | Err(DriverError::NotReady) => {}
            Err(DriverError::Failed(error)) => {
                warn!(%error, "Could not move the set point after a consumer went away");
            }
        }
    }

    /// Brings the chip's set point to what the requests call for.
    ///
    /// Returns the set point once the output has reached it. A
    /// driver that is not ready leaves the decision on record for
    /// `sync` to write without emitting [`Event::VoltageChanged`].
    /// `cause` is the consumer whose call this is, which does not
    /// hear the event.
    async fn follow_requests(
        &self,
        chip: &mut Chip,
        cause: Option<ConsumerId>,
    ) -> Result<Voltage, DriverError> {
        let constraints = &self.shared.constraints;
        let target = self.shared.table.lock().decision(&constraints.voltage);

        let written = chip.write_set_point(target, constraints).await;
        match &written {
            Ok(_) => {
                // Recorded before the wait, so the record is right
                // even if the caller gives up during the ramp.
                let mut table = self.shared.table.lock();
                table.set_point = target;
                let earlier = mem::replace(&mut table.last_notified_voltage, target);
                drop(table);
                if earlier != target {
                    self.tell_others(cause, Event::VoltageChanged(target));
                }
            }
            Err(DriverError::NotReady) => {
                self.shared.table.lock().set_point = target;
            }
            Err(DriverError::Failed(_)) => {}
        }
        settle(written?).await;
        Ok(target)
    }

    /// Turns the output off if no consumer has it enabled.
    async fn turn_off_unless_wanted(&self, chip: &mut Chip) -> Result<(), DriverError> {
        let wanted = self.shared.table.lock().output_wanted();
        if wanted {
            return Ok(());
        }
        chip.turn_off().await
    }

    /// Sends an event to each consumer but its cause.
    fn tell_others(&self, cause: Option<ConsumerId>, event: Event) {
        let mut table = self.shared.table.lock();
        let others = table
            .consumers
            .iter_mut()
            .filter(|(id, _)| Some(**id) != cause);
        for (_, entry) in others {
            entry.pending.push(event);
            entry.notify.notify_one();
        }
    }

    /// Pops the highest-priority pending event for a consumer.
    pub(super) fn take_event(&self, consumer: ConsumerId) -> Option<Event> {
        self.shared.table.lock().entry(consumer).pending.pop()
    }
}

/// A handle on a regulator that does not keep it alive.
///
/// It is for code that outlives the board, such as the validator of
/// a setting that stays in the tree while its board is away. A
/// [`Regulator`] there would keep the driver, and the bus under it,
/// open.
#[derive(Clone)]
pub(super) struct WeakRegulator {
    shared: Weak<Shared>,
}

impl WeakRegulator {
    /// Returns the regulator, or `None` once its last handle is gone.
    pub(super) fn upgrade(&self) -> Option<Regulator> {
        let shared = self.shared.upgrade()?;
        Some(Regulator { shared })
    }
}

/// The state behind all handles on one regulator.
///
/// Two locks guard it. To write the chip, a call takes the chip's
/// lock first and keeps it until the output has settled, so such
/// calls run one after another. The table's lock needs no `await`
/// and is never kept across one, so synchronous code can read the
/// requests while a move is in progress.
struct Shared {
    constraints: Constraints,
    chip: AsyncMutex<Chip>,
    table: Mutex<Table>,
}

/// The consumers' requests and the set point decided from them.
struct Table {
    consumers: BTreeMap<ConsumerId, Entry>,
    next_id: u64,

    /// The set point last written, or recorded while not ready.
    set_point: Voltage,

    /// The last set point confirmed written to the chip and reported
    /// through [`Event::VoltageChanged`].
    last_notified_voltage: Voltage,
}

impl Table {
    /// Adds a consumer and returns its identifier and event notifier.
    fn add(&mut self, name: &str) -> (ConsumerId, Arc<Notify>) {
        let id = ConsumerId(self.next_id);
        self.next_id += 1;
        let notify = Arc::new(Notify::new());
        self.consumers.insert(
            id,
            Entry {
                name: name.to_owned(),
                request: None,
                enabled: false,
                pending: PendingEvents::default(),
                notify: notify.clone(),
            },
        );
        (id, notify)
    }

    fn entry(&mut self, consumer: ConsumerId) -> &mut Entry {
        self.consumers
            .get_mut(&consumer)
            .expect("a consumer has an entry until it is dropped")
    }

    /// Refuses a request with no voltage in the range left to it.
    ///
    /// A request that reaches beyond the limits on one side passes.
    /// The limits take part in the decision as a request does, so
    /// such a minimum is raised to them and such a maximum is
    /// lowered, as the kernel fits a request to its constraints.
    fn check(
        &self,
        limits: &RangeInclusive<Voltage>,
        consumer: ConsumerId,
        asked: &RangeInclusive<Voltage>,
    ) -> Result<(), Error> {
        let available = self.range_without(limits, Some(consumer));
        check_request(asked, available).inspect_err(|refusal| {
            if let Some(entry) = self.consumers.get(&consumer) {
                debug!(consumer = %entry.name, %refusal, "Voltage request refused");
            }
        })
    }

    /// Returns the set point the requests call for.
    ///
    /// It is the lowest voltage that suits all consumers, and the
    /// minimum of the limits when no consumer has a request.
    fn decision(&self, limits: &RangeInclusive<Voltage>) -> Voltage {
        *self.range_without(limits, None).start()
    }

    /// Returns the range that the limits and the requests allow.
    ///
    /// The range runs from the highest minimum to the lowest
    /// maximum, and the request of `left_out` does not count. It is
    /// never empty, because a request that would empty it is
    /// refused.
    fn range_without(
        &self,
        limits: &RangeInclusive<Voltage>,
        left_out: Option<ConsumerId>,
    ) -> RangeInclusive<Voltage> {
        let requests = self
            .consumers
            .iter()
            .filter(|(id, _)| Some(**id) != left_out)
            .filter_map(|(_, entry)| entry.request.as_ref());

        let minimum = requests
            .clone()
            .map(|request| *request.start())
            .fold(*limits.start(), Voltage::max);
        let maximum = requests
            .map(|request| *request.end())
            .fold(*limits.end(), Voltage::min);
        minimum..=maximum
    }

    fn output_wanted(&self) -> bool {
        self.consumers.values().any(|entry| entry.enabled)
    }
}

/// What the regulator keeps for one consumer.
struct Entry {
    name: String,
    request: Option<RangeInclusive<Voltage>>,

    /// Whether the consumer has the output enabled.
    ///
    /// A flag, not the kernel's count. A second enable by the same
    /// consumer changes nothing.
    enabled: bool,

    /// Coalesced events awaiting delivery to this consumer.
    pending: PendingEvents,

    /// Wakes the consumer when a pending event is recorded.
    notify: Arc<Notify>,
}

/// Coalesced pending events for one consumer.
///
/// Each event kind occupies a single slot so bursts never overflow
/// and [`Event::Ready`] can never be dropped.
#[derive(Default)]
struct PendingEvents {
    ready: bool,
    requests_changed: bool,
    voltage_changed: Option<Voltage>,
}

impl PendingEvents {
    fn push(&mut self, event: Event) {
        match event {
            Event::Ready => self.ready = true,
            Event::RequestsChanged => self.requests_changed = true,
            Event::VoltageChanged(voltage) => self.voltage_changed = Some(voltage),
        }
    }

    /// Pops the highest-priority pending event.
    ///
    /// Returns [`Event::Ready`] first, then [`Event::RequestsChanged`],
    /// then [`Event::VoltageChanged`].
    fn pop(&mut self) -> Option<Event> {
        if mem::take(&mut self.ready) {
            return Some(Event::Ready);
        }
        if mem::take(&mut self.requests_changed) {
            return Some(Event::RequestsChanged);
        }
        self.voltage_changed.take().map(Event::VoltageChanged)
    }
}

/// The driver, and what the regulator knows of the chip's state.
struct Chip {
    driver: Box<dyn Driver>,

    /// The chip's set point, or `None` when it is not known.
    set_point: Option<Voltage>,

    /// Whether the output is on, or `None` when it is not known.
    on: Option<bool>,
}

impl Chip {
    /// Writes a set point the chip does not have yet.
    ///
    /// Returns the time the output then needs to reach it.
    async fn write_set_point(
        &mut self,
        target: Voltage,
        constraints: &Constraints,
    ) -> Result<Duration, DriverError> {
        if self.set_point == Some(target) {
            return Ok(Duration::ZERO);
        }

        // A failed write may still have reached the chip, so its set
        // point counts as unknown until a write succeeds.
        let earlier = self.set_point.take();
        trace!(voltage = %target, "Writing the regulator's set point");
        self.driver.set_voltage(target).await?;
        self.set_point = Some(target);

        if self.on == Some(false) {
            return Ok(Duration::ZERO);
        }
        let rate = constraints.ramp_rate;
        Ok(match earlier {
            Some(earlier) => rate.ramp_time(earlier, target),
            // From an unknown set point, allow for the longest move
            // the constraints permit.
            None => {
                let limits = &constraints.voltage;
                rate.ramp_time(*limits.start(), target)
                    .max(rate.ramp_time(*limits.end(), target))
            }
        })
    }

    /// Turns on an output that is off, and waits for it to come up.
    async fn turn_on(&mut self, turn_on_time: Duration) -> Result<(), DriverError> {
        if self.on == Some(true) {
            return Ok(());
        }
        trace!("Turning the regulator's output on");
        self.switch(true).await?;
        settle(turn_on_time).await;
        Ok(())
    }

    /// Turns off an output that is on.
    async fn turn_off(&mut self) -> Result<(), DriverError> {
        if self.on == Some(false) {
            return Ok(());
        }
        self.force_off().await
    }

    /// Turns the output off without regard to what is on record.
    async fn force_off(&mut self) -> Result<(), DriverError> {
        trace!("Turning the regulator's output off");
        self.switch(false).await
    }

    /// Writes the output state to the chip.
    ///
    /// A write may reach the chip although it fails, or although
    /// the caller gives up while it is under way. The state counts
    /// as unknown from the start of the write until it succeeds, so
    /// the next call writes again and does not trust the record. A
    /// driver that is not ready wrote nothing, and the record stays.
    async fn switch(&mut self, on: bool) -> Result<(), DriverError> {
        let earlier = self.on.take();
        let written = if on {
            self.driver.enable().await
        } else {
            self.driver.disable().await
        };
        match written {
            Ok(()) => self.on = Some(on),
            Err(DriverError::NotReady) => self.on = earlier,
            Err(DriverError::Failed(_)) => {}
        }
        written
    }
}

/// Refuses a request with no voltage in the range available to it.
///
/// This is the rule of [`Error::Refused`], for the regulator and
/// for a check that asks ahead of a request.
pub(super) fn check_request(
    asked: &RangeInclusive<Voltage>,
    available: RangeInclusive<Voltage>,
) -> Result<(), Error> {
    if asked.start().max(available.start()) <= asked.end().min(available.end()) {
        return Ok(());
    }
    Err(Error::Refused {
        asked: asked.clone(),
        available,
    })
}

/// Waits for the output to settle, if it needs any time.
async fn settle(time: Duration) {
    if !time.is_zero() {
        time::sleep(time).await;
    }
}
