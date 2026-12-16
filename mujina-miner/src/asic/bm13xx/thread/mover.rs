//! Operating-point mover for a BM13xx chip chain.
//!
//! Coordinates voltage and frequency transitions along the chip's
//! voltage curve so the chips never run a clock the rail does not yet
//! support, and keeps each core's sweep deadline (`HashCountingNumber`)
//! sized for the active clock.

use std::cmp::Ordering;

use anyhow::{Context as _, Result};
use futures::SinkExt;
use tokio::time::{self, Duration};

use super::Actor;
use crate::{
    asic::bm13xx::{
        command::{ChipCommandSink, Destination, RegisterCommand, SinkError, WriteRegister},
        register::{PllDivider, Register},
    },
    regulator,
    tracing::prelude::*,
    types::{Frequency, Voltage},
};

/// Settle time between raising the rail and writing the clock
/// that needs it.
pub(super) const VOLTAGE_LEAD: Duration = Duration::from_millis(50);

/// Time between one ramp step and the next.
pub(super) const RAMP_STEP_INTERVAL: Duration = Duration::from_millis(100);

/// Operating-point mover state owned by [`Actor`].
pub(super) struct Mover {
    /// The frequency the chips run at, or `None` while they sit in
    /// reset.
    pub(super) current_freq: Option<Frequency>,

    /// Whether the chip PLL has been written since the last reset.
    ///
    /// The first step after reset writes the reset frequency itself.
    /// Later moves step straight toward the new target without a
    /// redundant PLL write of the current clock.
    pub(super) pll_written: bool,

    /// The frequency for which `HashCountingNumber` is currently
    /// programmed in the chips, or `None` before the first write
    /// after reset.
    pub(super) programmed_deadline: Option<Frequency>,

    /// Current ramp state for operating-point transitions.
    ///
    /// The actor loop steps transitions on its ramp ticker so chip
    /// responses keep draining during a ramp.
    pub(super) motion: Motion,

    /// Core rail set point last reported by the regulator.
    ///
    /// At least the voltage this thread requested, or higher when
    /// another consumer requests more.
    pub(super) rail_voltage: Voltage,

    /// Minimum rail voltage in this thread's active regulator request,
    /// or `None` before the first request.
    pub(super) rail_asked: Option<Voltage>,
}

impl Mover {
    pub(super) fn new(rail_voltage: Voltage) -> Self {
        Self {
            current_freq: None,
            pll_written: false,
            programmed_deadline: None,
            motion: Motion::AtRest,
            rail_voltage,
            rail_asked: None,
        }
    }

    /// Starts or retargets a ramp of the chain to the operating point
    /// of `wanted`.
    ///
    /// A move already in progress updates `wanted` in place without
    /// repeating the current clock's PLL write.
    pub(super) fn seek(&mut self, wanted: Frequency) {
        match &mut self.motion {
            Motion::Moving(moving) if moving.progress == Progress::UnderWay => {
                if moving.wanted != wanted {
                    debug!(
                        from_mhz = self.current_freq.map(|f| f.mhz()),
                        wanted_mhz = wanted.mhz(),
                        "Retargeting move in progress"
                    );
                    moving.wanted = wanted;
                }
            }
            _ => {
                debug!(
                    from_mhz = self.current_freq.map(|f| f.mhz()),
                    wanted_mhz = wanted.mhz(),
                    "Moving the clock"
                );
                self.motion = Motion::Moving(Move {
                    wanted,
                    progress: Progress::UnderWay,
                });
            }
        }
    }

    /// Returns whether the programmed sweep deadline is missing or
    /// sized for a slower clock than `freq` (meaning it would be too
    /// long at `freq`).
    pub(super) fn deadline_too_long_for(&self, freq: Frequency) -> bool {
        self.programmed_deadline.is_none_or(|d| d < freq)
    }

    /// Clears the active clock, PLL/deadline tracking, and ramp state
    /// when disabling the chain.
    pub(super) fn reset_on_disable(&mut self) {
        self.current_freq = None;
        self.pll_written = false;
        self.programmed_deadline = None;
        self.motion = Motion::AtRest;
    }

    /// Clears the thread's recorded rail request after withdrawing it.
    pub(super) fn clear_rail_request(&mut self, rail_voltage: Voltage) {
        self.rail_asked = None;
        self.rail_voltage = rail_voltage;
    }

    /// Returns the per-chip voltage floor set by another regulator
    /// consumer, or `None` when the rail matches this thread's request.
    ///
    /// The rail sits above a floor when the regulator provides more
    /// than this thread requested. Before this thread makes a request,
    /// it takes the rail voltage as found.
    ///
    /// A floor below the chain's current request leaves the rail
    /// unchanged and becomes visible only when the chain requests less.
    /// A move down across such a floor is therefore planned without it,
    /// and `step` follows with a second move once the floor appears.
    pub(super) fn voltage_floor(&self, domain_count: usize) -> Option<Voltage> {
        let kept_up = self
            .rail_asked
            .is_none_or(|asked| self.rail_voltage > asked);
        let domains = domain_count.max(1) as i64;
        kept_up.then(|| Voltage::from_uv(self.rail_voltage.uv() / domains))
    }
}

/// Current state of an operating-point ramp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Motion {
    /// Chain is at the target clock or turned off.
    AtRest,

    /// A move toward a wanted clock is in progress.
    Moving(Move),

    /// Chain stopped short of the target clock or voltage.
    ///
    /// Entered when the regulator refuses a voltage request, reports
    /// not ready, or a ramp step fails. If this happens at the reset
    /// clock or while enabling the rail, the chain stays off. If it
    /// happens while adjusting voltage alone, the chain stays at its
    /// current clock short of the offset voltage.
    ///
    /// The thread does not retry by itself. A new power fraction,
    /// power ceiling, or regulator event triggers another attempt.
    StoppedShort,
}

impl Motion {
    pub(super) fn is_moving(&self) -> bool {
        matches!(self, Self::Moving(_))
    }

    /// Returns whether the ramp is about to make again a request
    /// that the regulator refused or could not serve.
    pub(super) fn is_asking_again(&self) -> bool {
        matches!(
            self,
            Self::Moving(Move {
                progress: Progress::AskingAgain,
                ..
            })
        )
    }

    /// Returns whether a refused request, unready regulator, or
    /// failed step keeps the chain short of the clock or voltage
    /// wanted.
    ///
    /// That stays so while the ramp asks again, until the
    /// regulator gives the voltage.
    pub(super) fn is_short(&self) -> bool {
        matches!(self, Self::StoppedShort) || self.is_asking_again()
    }
}

/// A move of the chain toward a wanted clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Move {
    /// The clock wanted.
    pub(super) wanted: Frequency,
    /// How far the move has come.
    pub(super) progress: Progress,
}

/// How far a move has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Progress {
    /// The move steps from the current clock toward `wanted` (or
    /// writes the initial post-reset clock when `pll_written` is
    /// false).
    UnderWay,

    /// Retrying the voltage request after a refusal, unready
    /// regulator, or failed step.
    ///
    /// The step writes nothing to the chips unless the regulator grants
    /// the voltage.
    AskingAgain,
}

/// The regulator's answer to a request for voltage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Answer {
    Granted,
    Refused,
    NotReady,
}

/// Classifies a regulator `set_voltage` result into a granted voltage,
/// a non-faulting wait outcome (`Refused` or `NotReady`), or a hard
/// driver error.
pub(super) fn classify_voltage_result(
    result: std::result::Result<Voltage, regulator::Error>,
    need: Voltage,
    freq: Frequency,
) -> Result<std::result::Result<Voltage, Answer>> {
    match result {
        Ok(rail) => Ok(Ok(rail)),
        Err(refusal @ regulator::Error::Refused { .. }) => {
            trace!(%freq, %refusal, "Core rail refused for the frequency");
            Ok(Err(Answer::Refused))
        }
        Err(regulator::Error::Driver(regulator::DriverError::NotReady)) => {
            trace!(%freq, "Core rail regulator is not ready");
            Ok(Err(Answer::NotReady))
        }
        Err(e) => {
            Err(e).with_context(|| format!("failed to set the core rail to {need} for {freq}"))
        }
    }
}

/// Which way a step of the voltage may go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Direction {
    /// Toward the need, whichever side of it the voltage is on.
    Either,
    /// Down toward the need, and not up.
    Down,
}

impl<W> Actor<W>
where
    W: ChipCommandSink + Unpin,
    SinkError<W>: std::error::Error + Send + Sync + 'static,
{
    /// Returns the largest rail voltage change over one clock ramp step
    /// across the chip's frequency range.
    ///
    /// Computed as the voltage curve delta over one ramp step across
    /// all series domains. Because the curve is linear, steps differ
    /// only by rounding, and using the widest step avoids splitting
    /// the voltage change of a single clock step.
    pub(super) fn widest_curve_step(&self) -> Voltage {
        let (start, end) = self.config.freq_range.clone().into_inner();
        let ramp_step = self.config.ramp_step.hz();
        let need = |hz: u64| self.wanted_voltage(Frequency::from_hz(hz));

        (start.hz()..end.hz())
            .step_by(ramp_step as usize)
            .filter_map(|hz| Some(need(hz + ramp_step)?.uv().abs_diff(need(hz)?.uv())))
            .max()
            .map_or(Voltage::default(), |uv| Voltage::from_uv(uv as i64))
    }

    /// Advances the active operating-point move by one step and ends
    /// the move once the chain reaches the target clock and voltage.
    ///
    /// This is the only path that writes the chip clock or adjusts the
    /// core rail after reset release. On a rise, voltage moves before
    /// the clock. On a fall, the clock moves before voltage, so the
    /// chips never run a clock the rail does not support. This order
    /// follows the Linux kernel's OPP library (`dev_pm_opp_set_rate`).
    ///
    /// Each step changes the requested rail voltage by at most one
    /// curve step. When a voltage offset change moves the target
    /// voltage further away:
    ///
    /// - A rising step moves the voltage alone until it covers the next
    ///   clock, then writes that clock.
    /// - A falling step writes the lower clock and lowers the voltage
    ///   after it. A voltage raised by a positive offset waits until
    ///   the clock reaches the target.
    /// - At the target clock, steps move only the voltage and leave the
    ///   clock unchanged.
    ///
    /// A voltage refusal or unready regulator is not an error. The move
    /// stops at the current clock and voltage and waits for a new
    /// trigger. A step error stops the move in the same way, restores
    /// the sweep deadline for the active clock if needed, and returns
    /// the error.
    ///
    /// Throughout a move, the programmed sweep deadline never exceeds
    /// the shorter deadline for the active and target clocks. A
    /// deadline sized for a slower clock is too long for a faster one,
    /// letting sweeps wrap and repeat work. Before stepping up, the
    /// mover shortens the deadline when missing or too long for
    /// `wanted`. On arrival, `StoppedShort`, or error recovery, it
    /// restores the deadline whenever `programmed_deadline` does not
    /// match the actual clock.
    pub(super) async fn step(&mut self) -> Result<()> {
        let Motion::Moving(Move { wanted, progress }) = self.mover.motion else {
            return Ok(());
        };
        // Default to StoppedShort so any early error exit leaves the
        // move stopped rather than spinning on the same failing step.
        self.mover.motion = Motion::StoppedShort;
        let from = self
            .mover
            .current_freq
            .context("cannot move a chain that is in reset")?;

        if let Err(err) = self.step_inner(from, wanted, progress).await {
            if let Some(actual) = self.mover.current_freq
                && self.mover.programmed_deadline != Some(actual)
                && let Err(restore_err) = self.write_hash_counting_number(actual).await
            {
                warn!(
                    error = %restore_err,
                    freq_mhz = actual.mhz(),
                    "Failed to restore sweep deadline after step error"
                );
            }
            return Err(err);
        }
        Ok(())
    }

    async fn step_inner(
        &mut self,
        from: Frequency,
        wanted: Frequency,
        progress: Progress,
    ) -> Result<()> {
        let initial_pll = !self.mover.pll_written;
        let rising = wanted >= from;
        let next = if initial_pll {
            from
        } else {
            step_toward(from, wanted, self.config.ramp_step)
        };
        let pll = self
            .config
            .calculate_pll(next)
            .with_context(|| format!("no PLL solution for {next}"))?;
        // At the wanted clock (once the initial PLL has been written),
        // only the voltage or sweep deadline may still need updating.
        let clock_moves = initial_pll || next != from;
        let underway = Motion::Moving(Move {
            wanted,
            progress: Progress::UnderWay,
        });

        // Shorten the sweep deadline before raising the clock if the
        // currently programmed deadline is missing or too long for
        // `wanted`. When `AskingAgain`, defer the write until the
        // regulator grants the voltage so a standing cap writes
        // nothing to the chain.
        if progress != Progress::AskingAgain
            && (initial_pll || wanted > from)
            && self.mover.deadline_too_long_for(wanted)
        {
            self.write_hash_counting_number(wanted).await?;
        }

        let rail = if rising {
            let Some(rail) = self.step_core_voltage(next, Direction::Either).await? else {
                return self.stop_short(from, wanted, progress).await;
            };
            if progress == Progress::AskingAgain
                && (initial_pll || wanted > from)
                && self.mover.deadline_too_long_for(wanted)
            {
                self.write_hash_counting_number(wanted).await?;
            }
            if rail == Ordering::Less {
                trace!(next_mhz = next.mhz(), "Rail short of the next clock");
                self.mover.motion = underway;
                return Ok(());
            }
            if clock_moves {
                time::sleep(VOLTAGE_LEAD).await;
                self.write_clock(pll).await?;
                self.mover.pll_written = true;
            }
            self.mover.current_freq = Some(next);
            rail
        } else {
            self.write_clock(pll).await?;
            self.mover.pll_written = true;
            self.mover.current_freq = Some(next);
            time::sleep(VOLTAGE_LEAD).await;
            // A refusal or unready regulator on a lowering step leaves
            // the rail above the target voltage.
            self.step_core_voltage(next, Direction::Down)
                .await?
                .unwrap_or(Ordering::Greater)
        };
        trace!(freq_mhz = next.mhz(), "Clock stepped");

        if next != wanted {
            self.mover.motion = underway;
            return Ok(());
        }
        if self.mover.programmed_deadline != Some(next) {
            self.write_hash_counting_number(next).await?;
        }
        if rail == Ordering::Equal {
            debug!(freq_mhz = next.mhz(), "Chain reached the wanted frequency");
            self.mover.motion = Motion::AtRest;
            self.follow_the_plan(next);
        } else {
            self.mover.motion = underway;
        }
        Ok(())
    }

    /// Writes the clock to all chips.
    async fn write_clock(&mut self, pll: PllDivider) -> Result<()> {
        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::PllDivider(pll),
            }))
            .await
            .context("failed to write the clock")
    }

    /// Starts another move when the target frequency no longer matches
    /// the clock reached.
    ///
    /// The target accounts for the actual rail voltage. If regulator
    /// answers during the move revealed a voltage floor that the move
    /// was planned without, the chain draws more power than requested
    /// at `arrived`, so a second move lowers the clock to match the
    /// floor.
    fn follow_the_plan(&mut self, arrived: Frequency) {
        match self.target_frequency() {
            Some(target) if target != arrived => {
                info!(
                    arrived_mhz = arrived.mhz(),
                    target_mhz = target.mhz(),
                    rail = %self.mover.rail_voltage,
                    "The rail is not where the move was planned for; moving again"
                );
                self.mover.seek(target);
            }
            _ => {}
        }
    }

    /// Ends a move where the chain is, after the regulator refused
    /// or could not serve the next step of its voltage.
    ///
    /// Restores the sweep deadline to `reached` whenever the
    /// programmed deadline does not already match it.
    async fn stop_short(
        &mut self,
        reached: Frequency,
        wanted: Frequency,
        progress: Progress,
    ) -> Result<()> {
        self.mover.motion = Motion::StoppedShort;
        if progress == Progress::AskingAgain {
            debug!(
                reached_mhz = reached.mhz(),
                wanted_mhz = wanted.mhz(),
                "Core rail still unavailable; the clock stays"
            );
        } else {
            info!(
                reached_mhz = reached.mhz(),
                wanted_mhz = wanted.mhz(),
                rail = %self.mover.rail_voltage,
                "The regulator did not provide more voltage; resting where the chain is"
            );
        }
        if self.mover.programmed_deadline != Some(reached) {
            self.write_hash_counting_number(reached).await?;
        }
        Ok(())
    }

    /// Writes each core's sweep deadline for the clock at `freq`.
    async fn write_hash_counting_number(&mut self, freq: Frequency) -> Result<()> {
        let pll = self
            .config
            .calculate_pll(freq)
            .context("no PLL solution for the frequency")?;
        let deadline = self
            .config
            .hash_counting_number(pll, self.chain.chip_count());
        trace!(
            freq_mhz = freq.mhz(),
            ?deadline,
            "Writing the sweep deadline"
        );
        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::HashCountingNumber(deadline),
            }))
            .await
            .context("failed to write the sweep deadline")?;
        self.mover.programmed_deadline = Some(freq);
        Ok(())
    }

    /// Moves the voltage the thread asks for one step toward what
    /// the chain wants at `freq`.
    ///
    /// The step is at most one curve step, so the rail never moves
    /// faster than it does in an ordinary ramp. A chip model whose
    /// curve is flat has no such step, and its voltage goes in one
    /// request. A chip model without a measured curve asks for
    /// nothing and is always at its need.
    ///
    /// Returns how the voltage asked for then compares with the
    /// need, or `None` when the regulator refused or was not ready
    /// for the step.
    pub(super) async fn step_core_voltage(
        &mut self,
        freq: Frequency,
        direction: Direction,
    ) -> Result<Option<Ordering>> {
        let Some(need) = self.wanted_voltage(freq) else {
            return Ok(Some(Ordering::Equal));
        };
        let asked = self.mover.rail_asked.unwrap_or(need);
        let step = self.widest_curve_step().uv();
        let to = if step == 0 {
            // A flat curve has a zero step size, which would never
            // converge. Apply the change in one request while honoring
            // Down so a falling step never raises the rail.
            match direction {
                Direction::Either => need,
                Direction::Down => need.min(asked),
            }
        } else {
            let lowest = Voltage::from_uv(asked.uv() - step);
            let highest = match direction {
                Direction::Either => Voltage::from_uv(asked.uv() + step),
                Direction::Down => asked,
            };
            need.clamp(lowest, highest)
        };

        Ok(match self.ask_for_voltage(to, freq).await? {
            Answer::Granted => Some(to.cmp(&need)),
            Answer::Refused | Answer::NotReady => None,
        })
    }

    /// Asks the regulator for at least `need`, and records the
    /// voltage the regulator gives.
    ///
    /// The most the request allows is the chip model's limit, so
    /// another consumer of the regulator may keep the rail above
    /// what the chain wants, and no higher than its chips can take.
    ///
    /// # Errors
    ///
    /// Fails when the regulator could not write its chip. A refusal
    /// or an unready regulator is returned as [`Answer::Refused`] or
    /// [`Answer::NotReady`] and not an error. The thread's earlier
    /// request stays in force after either.
    pub(super) async fn ask_for_voltage(
        &mut self,
        need: Voltage,
        freq: Frequency,
    ) -> Result<Answer> {
        let asked = need..=self.rail_limit();
        match classify_voltage_result(
            self.peripherals.regulator.set_voltage(asked).await,
            need,
            freq,
        )? {
            Ok(rail) => {
                self.mover.rail_voltage = rail;
                self.mover.rail_asked = Some(need);
                trace!(%freq, %need, %rail, "Core rail set for the frequency");
                Ok(Answer::Granted)
            }
            Err(answer) => Ok(answer),
        }
    }

    /// Returns the rail voltage the chain wants at `freq`, or `None`
    /// for a chip model without a measured curve.
    ///
    /// It is the curve with the client's offset, and the rail
    /// stacks one chip voltage per domain in series.
    pub(super) fn wanted_voltage(&self, freq: Frequency) -> Option<Voltage> {
        let per_chip = self.curve()?.voltage_at(freq);
        Some(self.across_the_domains(per_chip))
    }

    /// Returns whether the active rail request matches the voltage
    /// wanted at `freq`.
    pub(super) fn rail_is_at_the_need_of(&self, freq: Frequency) -> bool {
        self.wanted_voltage(freq)
            .is_none_or(|need| self.mover.rail_asked == Some(need))
    }

    /// Returns the most the thread lets the rail have.
    ///
    /// It is the chip model's limit across the domains in series.
    /// For a model whose limit is not known, the board's own limit
    /// on its regulator is the cap.
    fn rail_limit(&self) -> Voltage {
        match self.config.core_voltage_limit {
            Some(per_chip) => self.across_the_domains(per_chip),
            None => *self.peripherals.regulator.constraints().voltage.end(),
        }
    }

    /// Returns the rail voltage that gives each chip `per_chip`.
    fn across_the_domains(&self, per_chip: Voltage) -> Voltage {
        Voltage::from_uv(
            per_chip
                .uv()
                .saturating_mul(self.chain.domain_count() as i64),
        )
    }
}

/// Returns the clock one ramp step from `from` toward `wanted`, or
/// `wanted` itself when it is nearer than that.
pub(super) fn step_toward(from: Frequency, wanted: Frequency, step: Frequency) -> Frequency {
    if wanted >= from {
        Frequency::from_hz(from.hz() + step.hz()).min(wanted)
    } else {
        Frequency::from_hz(from.hz().saturating_sub(step.hz())).max(wanted)
    }
}
