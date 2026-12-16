//! A client's request for voltage, made through two settings.

use std::ops::RangeInclusive;

use tokio_util::sync::CancellationToken;

use super::consumer::Consumer;
use super::error::Error;
use super::event::Event;
use crate::systree::Setting;
use crate::tracing::prelude::*;
use crate::types::Voltage;

/// The request a client makes of a regulator through its settings.
///
/// [`RegulatorAttributes::attach`](super::RegulatorAttributes::attach)
/// gives one with the two settings it follows. The request is a
/// consumer of the regulator like any other. A minimum and a maximum
/// make its range, and a side that is unset is left to the
/// regulator's constraints. With both unset the client asks for
/// nothing.
pub struct ClientRequest {
    consumer: Consumer,
    limits: RangeInclusive<Voltage>,
    minimum: Setting<Option<Voltage>>,
    maximum: Setting<Option<Voltage>>,
    /// Bounds last attempted, so `follow` skips a redundant apply if
    /// `apply_initial` already applied the same values.
    last_bounds: Option<(Option<Voltage>, Option<Voltage>)>,
    /// True when the latest apply failed (`Refused` or `Failed`) and
    /// should be retried on `RequestsChanged` or `Ready`.
    pending: bool,
}

impl ClientRequest {
    /// Applies the settings' current bounds to the regulator.
    ///
    /// A board calls this before starting hash threads and before
    /// spawning [`follow`](Self::follow), so configured bounds are
    /// already in effect before threads make their first requests.
    /// If the regulator refuses or fails, [`follow`](Self::follow)
    /// retries on subsequent [`Event::RequestsChanged`] and
    /// [`Event::Ready`] events.
    pub async fn apply_initial(&mut self) {
        let bounds = (self.minimum.get(), self.maximum.get());
        self.apply_bounds(bounds).await;
    }

    /// Follows both voltage settings until cancelled.
    ///
    /// A board spawns this as a task of its own for each regulator.
    /// If [`apply_initial`](Self::apply_initial) was not called (or
    /// the settings changed since), it applies the current values
    /// first. When an apply fails with `Refused` or `Failed`, it
    /// retries on [`Event::RequestsChanged`] and [`Event::Ready`].
    /// When it ends, the consumer goes away and the request with it.
    pub async fn follow(mut self, cancel: CancellationToken) {
        // Subscribe before checking the settings, so a write between
        // the two wakes the loop.
        let mut minimum = self.minimum.subscribe();
        let mut maximum = self.maximum.subscribe();

        let initial = (*minimum.borrow_and_update(), *maximum.borrow_and_update());
        if self.last_bounds != Some(initial) {
            self.apply_bounds(initial).await;
        }

        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                Ok(()) = minimum.changed() => {
                    // Both settings update together, so both new
                    // values are in place when either wakes the loop.
                    let bounds = (*minimum.borrow_and_update(), *maximum.borrow_and_update());
                    self.apply_bounds(bounds).await;
                }
                Ok(()) = maximum.changed() => {
                    let bounds = (*minimum.borrow_and_update(), *maximum.borrow_and_update());
                    self.apply_bounds(bounds).await;
                }
                event = self.consumer.event() => {
                    if self.pending && matches!(event, Event::RequestsChanged | Event::Ready) {
                        let bounds = (*minimum.borrow_and_update(), *maximum.borrow_and_update());
                        self.apply_bounds(bounds).await;
                    }
                }
            }
        }
    }

    pub(super) fn new(
        consumer: Consumer,
        limits: RangeInclusive<Voltage>,
        minimum: Setting<Option<Voltage>>,
        maximum: Setting<Option<Voltage>>,
    ) -> Self {
        Self {
            consumer,
            limits,
            minimum,
            maximum,
            last_bounds: None,
            pending: false,
        }
    }

    async fn apply_bounds(&mut self, bounds: (Option<Voltage>, Option<Voltage>)) {
        self.last_bounds = Some(bounds);
        self.pending = !self.apply(bounds).await;
    }

    /// Makes the two settings the client's request.
    ///
    /// Returns `true` when the request was accepted and applied (or
    /// recorded while the driver was not ready), or `false` when it
    /// failed and needs a retry on a later regulator event.
    async fn apply(&mut self, (minimum, maximum): (Option<Voltage>, Option<Voltage>)) -> bool {
        let result = match requested_range(&self.limits, minimum, maximum) {
            None => self.consumer.clear_voltage().await,
            Some(range) => self.consumer.set_voltage(range).await.map(drop),
        };

        match result {
            Ok(()) => {
                debug!(?minimum, ?maximum, "Client's voltage bounds applied");
                true
            }
            Err(refusal @ Error::Refused { .. }) => {
                warn!(
                    ?minimum,
                    ?maximum,
                    %refusal,
                    "A client's voltage bounds are not in effect"
                );
                false
            }
            Err(error) => {
                warn!(
                    ?minimum,
                    ?maximum,
                    %error,
                    "Could not apply a client's voltage bounds"
                );
                false
            }
        }
    }
}

/// Returns the range a client's two settings ask for.
///
/// A side that is unset is left to the limits. Returns `None` when
/// both are unset and the client asks for nothing.
pub(super) fn requested_range(
    limits: &RangeInclusive<Voltage>,
    minimum: Option<Voltage>,
    maximum: Option<Voltage>,
) -> Option<RangeInclusive<Voltage>> {
    if minimum.is_none() && maximum.is_none() {
        return None;
    }
    Some(minimum.unwrap_or(*limits.start())..=maximum.unwrap_or(*limits.end()))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use serde_json::{Value, json};
    use tokio_util::sync::DropGuard;

    use super::*;
    use crate::config::{Configuration, Location};
    use crate::regulator::fake::FakeChip;
    use crate::regulator::{Constraints, RampRate, Regulator, RegulatorAttributes};
    use crate::systree::{Selector, Tree, WriteError};

    fn mv(mv: i32) -> Voltage {
        Voltage::from_mv(mv)
    }

    /// Returns a regulator for 1.0--1.3 V and its fake chip.
    fn rail() -> (Regulator, FakeChip) {
        let chip = FakeChip::default();
        let constraints = Constraints {
            voltage: mv(1000)..=mv(1300),
            ramp_rate: RampRate::INSTANT,
            turn_on_time: Duration::ZERO,
        };
        (Regulator::new(Box::new(chip.clone()), constraints), chip)
    }

    /// Attaches a regulator's attributes at the core rail of a
    /// board.
    fn attach(tree: &Arc<Tree>, regulator: &Regulator) -> (RegulatorAttributes, ClientRequest) {
        let core = tree
            .root()
            .child("boards")
            .child("b")
            .child("regulators")
            .child("core");
        RegulatorAttributes::attach(&core, regulator)
    }

    /// Returns the selector of the board's minimum or maximum.
    fn bound(which: &str) -> Selector {
        format!("/boards/b/regulators/core/target_{which}_voltage_v")
            .parse()
            .expect("a valid selector")
    }

    /// Stores one write, as a client's PUT does.
    fn write(
        configuration: &Configuration,
        tree: &Tree,
        selector: Selector,
        value: Value,
    ) -> Result<(), WriteError> {
        configuration
            .store(tree, vec![(selector, value)])
            .map_err(|mut refusals| refusals.remove(0))
    }

    /// Starts the follower, which ends when the guard drops.
    fn follow(request: ClientRequest) -> DropGuard {
        let cancel = CancellationToken::new();
        tokio::spawn(request.follow(cancel.clone()));
        cancel.drop_guard()
    }

    /// Gives the follower its turn to run.
    async fn let_the_follower_run() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    /// A configuration file of its own for a test.
    struct ConfigFile(PathBuf);

    impl ConfigFile {
        /// Writes a file that sets the maximum of each board's core
        /// rail.
        fn with_maximum(volts: f64) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let file = Self(std::env::temp_dir().join(format!(
                "mujina-regulator-{}-{}.yaml",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            )));
            file.set_maximum(volts);
            file
        }

        fn set_maximum(&self, volts: f64) {
            let text = format!(
                "boards:\n  \"*\":\n    regulators:\n      \
                 core:\n        target_max_voltage_v: {volts}\n"
            );
            std::fs::write(&self.0, text).expect("a written file");
        }
    }

    impl Drop for ConfigFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn bounds_the_layers_supply_at_attach_apply_when_the_follower_starts() {
        let configuration = Configuration::load(Location::Defaults).unwrap();
        let tree = Tree::new(configuration.clone());
        let rule: Selector = "/boards/*/regulators/core/target_min_voltage_v"
            .parse()
            .unwrap();
        write(&configuration, &tree, rule, json!(1.2)).unwrap();
        let (regulator, chip) = rail();

        let (attrs, request) = attach(&tree, &regulator);
        assert_eq!(attrs.target_min_voltage.get(), Some(mv(1200)));
        assert_eq!(chip.writes(), []);

        let _follower = follow(request);
        let_the_follower_run().await;

        assert_eq!(chip.set_point(), Some(mv(1200)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_follower_with_no_bounds_writes_nothing() {
        let tree = Tree::new(Configuration::load(Location::Defaults).unwrap());
        let (regulator, chip) = rail();
        let (_attrs, request) = attach(&tree, &regulator);

        let _follower = follow(request);
        let_the_follower_run().await;

        assert_eq!(chip.writes(), []);
    }

    #[tokio::test(start_paused = true)]
    async fn a_reload_to_a_maximum_below_what_a_consumer_needs_leaves_it_unset() {
        let file = ConfigFile::with_maximum(1.25);
        let configuration = Configuration::load(Location::File(file.0.clone())).unwrap();
        let tree = Tree::new(configuration.clone());
        let (regulator, _chip) = rail();
        let (attrs, request) = attach(&tree, &regulator);
        let _follower = follow(request);
        let mut thread = regulator.consumer("thread");
        thread.set_voltage(mv(1200)..=mv(1300)).await.unwrap();
        let_the_follower_run().await;
        assert_eq!(attrs.target_max_voltage.get(), Some(mv(1250)));

        file.set_maximum(1.1);
        configuration.reload(&tree).expect("a file that parses");
        let_the_follower_run().await;

        // The cap is gone with the setting, so the thread may go up
        assert_eq!(attrs.target_max_voltage.get(), None);
        let given = thread.set_voltage(mv(1300)..=mv(1300)).await;
        assert_eq!(given.unwrap(), mv(1300));
    }

    #[tokio::test(start_paused = true)]
    async fn a_bound_the_regulator_refuses_after_the_check_is_not_in_effect() {
        let configuration = Configuration::load(Location::Defaults).unwrap();
        let tree = Tree::new(configuration.clone());
        let (regulator, _chip) = rail();
        let (attrs, request) = attach(&tree, &regulator);

        // The check passes, and the thread raises its request
        // before the follower makes the client's
        write(&configuration, &tree, bound("max"), json!(1.1)).unwrap();
        let mut thread = regulator.consumer("thread");
        thread.set_voltage(mv(1200)..=mv(1300)).await.unwrap();
        let _follower = follow(request);
        let_the_follower_run().await;

        // The setting shows the value, and the thread is not capped
        assert_eq!(attrs.target_max_voltage.get(), Some(mv(1100)));
        assert_eq!(regulator.available_to(thread.id()), mv(1000)..=mv(1300));
    }

    /// A board's core rail with a hash thread that needs 1.1 V, and
    /// the client's bounds followed.
    struct Rail {
        configuration: Arc<Configuration>,
        tree: Arc<Tree>,
        chip: FakeChip,
        thread: Consumer,
        attrs: RegulatorAttributes,
        _follower: DropGuard,
    }

    impl Rail {
        async fn new() -> Self {
            let configuration = Configuration::load(Location::Defaults).unwrap();
            let tree = Tree::new(configuration.clone());
            let (regulator, chip) = rail();
            let mut thread = regulator.consumer("thread");
            thread.set_voltage(mv(1100)..=mv(1300)).await.unwrap();
            let (attrs, request) = attach(&tree, &regulator);
            Self {
                configuration,
                tree,
                chip,
                thread,
                attrs,
                _follower: follow(request),
            }
        }

        /// Stores the bounds in one write, as a client's PATCH does,
        /// and lets the follower apply them.
        async fn bound(&self, bounds: &[(&str, Value)]) -> Result<(), Vec<WriteError>> {
            let writes = bounds
                .iter()
                .map(|(which, value)| (bound(which), value.clone()))
                .collect();
            let stored = self.configuration.store(&self.tree, writes);
            let_the_follower_run().await;
            stored
        }

        fn bounds(&self) -> (Option<Voltage>, Option<Voltage>) {
            (
                self.attrs.target_min_voltage.get(),
                self.attrs.target_max_voltage.get(),
            )
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_minimum_is_a_floor_under_what_another_consumer_asks_for() {
        let rail = Rail::new().await;

        rail.bound(&[("min", json!(1.2))]).await.unwrap();
        assert_eq!(rail.chip.set_point(), Some(mv(1200)));

        // Unset, it leaves the voltage to the thread again
        rail.bound(&[("min", json!(null))]).await.unwrap();
        assert_eq!(rail.chip.set_point(), Some(mv(1100)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_maximum_is_a_cap_on_what_another_consumer_gets() {
        let mut rail = Rail::new().await;

        rail.bound(&[("max", json!(1.15))]).await.unwrap();

        let above = rail.thread.set_voltage(mv(1200)..=mv(1300)).await;
        assert!(matches!(above, Err(Error::Refused { .. })), "{above:?}");
        let at = rail.thread.set_voltage(mv(1150)..=mv(1300)).await;
        assert_eq!(at.unwrap(), mv(1150));
    }

    #[tokio::test(start_paused = true)]
    async fn a_minimum_and_a_maximum_set_equal_fix_the_voltage() {
        let rail = Rail::new().await;

        let fixed = [("min", json!(1.2)), ("max", json!(1.2))];
        rail.bound(&fixed).await.unwrap();

        assert_eq!(rail.chip.set_point(), Some(mv(1200)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_maximum_below_what_another_consumer_needs_is_refused() {
        let mut rail = Rail::new().await;
        rail.thread.set_voltage(mv(1200)..=mv(1300)).await.unwrap();
        let writes = rail.chip.writes();

        let refused = rail.bound(&[("max", json!(1.1))]).await;

        assert!(refused.is_err());
        assert_eq!(rail.bounds(), (None, None));
        assert_eq!(rail.chip.writes(), writes);
    }

    #[tokio::test(start_paused = true)]
    async fn a_minimum_above_what_another_consumer_allows_is_refused() {
        let mut rail = Rail::new().await;
        rail.thread.set_voltage(mv(1100)..=mv(1200)).await.unwrap();
        let writes = rail.chip.writes();

        let refused = rail.bound(&[("min", json!(1.25))]).await;

        assert!(refused.is_err());
        assert_eq!(rail.bounds(), (None, None));
        assert_eq!(rail.chip.writes(), writes);
    }

    #[tokio::test(start_paused = true)]
    async fn a_minimum_above_the_maximum_is_refused() {
        let rail = Rail::new().await;

        let refused = rail
            .bound(&[("min", json!(1.25)), ("max", json!(1.15))])
            .await;

        assert!(refused.is_err());
        assert_eq!(rail.bounds(), (None, None));
    }

    #[tokio::test(start_paused = true)]
    async fn one_write_moves_both_bounds_past_the_values_they_had() {
        let rail = Rail::new().await;
        let low = [("min", json!(1.1)), ("max", json!(1.15))];
        rail.bound(&low).await.unwrap();

        // Neither bound could pass alone, against the other's value
        let high = [("min", json!(1.2)), ("max", json!(1.25))];
        rail.bound(&high).await.unwrap();

        assert_eq!(rail.bounds(), (Some(mv(1200)), Some(mv(1250))));
        assert_eq!(rail.chip.set_point(), Some(mv(1200)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_bound_outside_the_limits_of_the_board_is_refused() {
        let rail = Rail::new().await;

        let too_high = rail.bound(&[("max", json!(1.4))]).await;
        let too_low = rail.bound(&[("min", json!(0.9))]).await;

        assert!(too_high.is_err());
        assert!(too_low.is_err());
        assert_eq!(rail.bounds(), (None, None));
    }

    #[tokio::test(start_paused = true)]
    async fn a_bound_is_refused_with_the_text_of_the_regulators_refusal() {
        let configuration = Configuration::load(Location::Defaults).unwrap();
        let tree = Tree::new(configuration.clone());
        let (regulator, _chip) = rail();
        let (_attrs, _request) = attach(&tree, &regulator);
        let mut thread = regulator.consumer("thread");
        thread.set_voltage(mv(1200)..=mv(1300)).await.unwrap();
        let mut other = regulator.consumer("other");
        let refusal = other.set_voltage(mv(1000)..=mv(1100)).await.unwrap_err();

        let refused = write(&configuration, &tree, bound("max"), json!(1.1)).unwrap_err();

        assert!(
            refused.to_string().ends_with(&refusal.to_string()),
            "{refused}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_follower_that_ends_withdraws_the_request() {
        let configuration = Configuration::load(Location::Defaults).unwrap();
        let tree = Tree::new(configuration.clone());
        let (regulator, chip) = rail();
        let (_attrs, request) = attach(&tree, &regulator);
        let follower = follow(request);
        let thread = regulator.consumer("thread");
        write(&configuration, &tree, bound("min"), json!(1.2)).unwrap();
        let_the_follower_run().await;
        assert_eq!(regulator.available_to(thread.id()), mv(1200)..=mv(1300));

        drop(follower);
        let_the_follower_run().await;

        assert_eq!(regulator.available_to(thread.id()), mv(1000)..=mv(1300));
        assert_eq!(chip.set_point(), Some(mv(1000)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_bound_is_checked_against_the_limits_alone_once_the_regulator_is_gone() {
        let configuration = Configuration::load(Location::Defaults).unwrap();
        let tree = Tree::new(configuration.clone());
        let (regulator, chip) = rail();
        let (attrs, request) = attach(&tree, &regulator);

        // The board goes, and its settings stay in the tree. They
        // do not keep the regulator, or the driver under it.
        drop(request);
        drop(regulator);
        let_the_follower_run().await;
        assert!(chip.is_released());

        write(&configuration, &tree, bound("max"), json!(1.1)).unwrap();
        let refused = write(&configuration, &tree, bound("max"), json!(1.4));

        assert!(matches!(refused, Err(WriteError::Refused(..))));
        assert_eq!(attrs.target_max_voltage.get(), Some(mv(1100)));
    }

    #[tokio::test(start_paused = true)]
    async fn apply_initial_puts_configured_bounds_in_place_before_threads_start() {
        let configuration = Configuration::load(Location::Defaults).unwrap();
        let tree = Tree::new(configuration.clone());
        let rule: Selector = "/boards/*/regulators/core/target_max_voltage_v"
            .parse()
            .unwrap();
        write(&configuration, &tree, rule, json!(1.15)).unwrap();
        let (regulator, _chip) = rail();

        let (_attrs, mut request) = attach(&tree, &regulator);
        request.apply_initial().await;

        // A hash thread starting afterward immediately sees the cap.
        let mut thread = regulator.consumer("thread");
        assert_eq!(thread.available(), mv(1000)..=mv(1150));
        let refused = thread.set_voltage(mv(1200)..=mv(1300)).await;
        assert!(matches!(refused, Err(Error::Refused { .. })));

        // Spawning follow() afterward keeps the cap intact.
        let _follower = follow(request);
        let_the_follower_run().await;
        assert_eq!(thread.available(), mv(1000)..=mv(1150));
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_bound_is_retried_when_other_requests_change() {
        let configuration = Configuration::load(Location::Defaults).unwrap();
        let tree = Tree::new(configuration.clone());
        let (regulator, _chip) = rail();
        let (_attrs, request) = attach(&tree, &regulator);

        write(&configuration, &tree, bound("max"), json!(1.15)).unwrap();
        let mut thread = regulator.consumer("thread");
        thread.set_voltage(mv(1200)..=mv(1300)).await.unwrap();
        let _follower = follow(request);
        let_the_follower_run().await;

        // Refused while the thread requires 1.2--1.3 V.
        assert_eq!(thread.available(), mv(1000)..=mv(1300));

        // When the thread lowers its floor, follow() receives
        // RequestsChanged and retries the pending client bound.
        thread.set_voltage(mv(1050)..=mv(1300)).await.unwrap();
        let_the_follower_run().await;

        assert_eq!(thread.available(), mv(1000)..=mv(1150));
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_bound_write_is_retried_when_regulator_becomes_ready() {
        use crate::regulator::fake::Health;

        let configuration = Configuration::load(Location::Defaults).unwrap();
        let tree = Tree::new(configuration.clone());
        let (regulator, chip) = rail();
        let (_attrs, request) = attach(&tree, &regulator);
        let _follower = follow(request);
        let_the_follower_run().await;

        chip.turn(Health::Failing);
        write(&configuration, &tree, bound("min"), json!(1.2)).unwrap();
        let_the_follower_run().await;
        assert_eq!(chip.set_point(), None);

        // When the chip recovers and sync() emits Event::Ready,
        // follow() retries the pending client minimum.
        chip.turn(Health::Ready);
        regulator.sync().await.unwrap();
        let_the_follower_run().await;

        assert_eq!(chip.set_point(), Some(mv(1200)));
    }
}
