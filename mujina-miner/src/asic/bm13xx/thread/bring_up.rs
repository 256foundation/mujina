//! Chain bring-up state machine for a BM13xx hash thread.
//!
//! Bring-up runs in three stages, with the actor loop's normal
//! operating-point ramp in the middle:
//!
//! 1. [`Actor::start_bring_up`] powers the core rail, releases chip
//!    reset, enumerates chips against the declared topology, assigns
//!    chip addresses, and writes initial registers. It then sets the
//!    lifecycle to [`Lifecycle::RampingForVerify`] and starts the
//!    mover toward the target frequency.
//! 2. While in [`Lifecycle::RampingForVerify`], the actor loop steps
//!    the mover on its ramp ticker. Commands, power ceiling changes,
//!    client settings, stop and shutdown signals, regulator events,
//!    and chip responses continue to run normally.
//! 3. Once the ramp settles, [`Actor::finish_bring_up`] writes the
//!    final configuration and verifies each chip by register
//!    readback. It then sets the lifecycle to [`Lifecycle::Running`]
//!    and sends any waiting task.

use anyhow::{Context as _, Result, bail};
use futures::SinkExt;
use tokio::sync::mpsc;
use tokio::time::{self, Duration};

use super::mover::{Answer, Motion};
use super::{Actor, ThreadFault};
use crate::{
    asic::bm13xx::{
        command::{
            ChainInactive, ChipCommandSink, Destination, RegisterCommand, SetChipAddress,
            SinkError, WriteRegister,
        },
        peripherals::RunSignal,
        register::{
            AdcCtrl1, CoreCommand, CoreRegister, IoDriverStrength, MidstateConfig, PllDivider,
            Register, RegisterAddress, TicketMask,
        },
        register_client::RegisterClient,
        response::RegisterResponse,
    },
    job_source::GeneralPurposeBits,
    regulator,
    tracing::prelude::*,
    types::Frequency,
};

/// Lifecycle state of the chip chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Lifecycle {
    /// Chips stay in reset and the core rail is disabled for this
    /// thread.
    Off,

    /// Pre-ramp initialization finished and the mover is ramping the
    /// clock before configuration readback and first job dispatch.
    RampingForVerify,

    /// Bring-up passed verification and the chain is hashing work.
    Running,
}

impl<W> Actor<W>
where
    W: ChipCommandSink + Unpin,
    SinkError<W>: std::error::Error + Send + Sync + 'static,
{
    /// Starts bring-up when the chain is off and has a target
    /// frequency.
    ///
    /// A failed bring-up raises the thread's fault.
    pub(super) async fn start_bring_up_if_wanted(
        &mut self,
        register_responses: &mut mpsc::Receiver<RegisterResponse>,
    ) {
        if self.lifecycle != Lifecycle::Off {
            return;
        }
        let Some(target) = self.target_frequency() else {
            let cause = if self.run_signal == RunSignal::Stop {
                "the board has the thread stopped"
            } else if self.fault.get().is_some() {
                "the thread's fault is set"
            } else {
                "the power fraction is zero"
            };
            debug!(cause, "Leaving the chain off");
            return;
        };
        trace!("Starting chain bring-up");
        if let Err(e) = self.start_bring_up(target, register_responses).await {
            self.handle_failed_start(e).await;
        }
    }

    /// Turns the chain off and raises the thread's fault after a
    /// failed bring-up.
    ///
    /// A failed bring-up may leave the core rail enabled and the chips
    /// out of reset, so this turns the chain off unconditionally. The
    /// fault stays set until a client clears it, which keeps the
    /// target frequency unset so the thread does not retry by itself.
    pub(super) async fn handle_failed_start(&mut self, error: anyhow::Error) {
        error!(
            error = %format!("{error:#}"),
            "Chain initialization failed; raising the fault and turning the chain off"
        );
        self.turn_chain_off().await;
        self.sys
            .write()
            .raise(&self.fault, ThreadFault::StartFailed);
    }

    /// Runs the pre-ramp phase of chain bring-up and hands off the
    /// frequency ramp to the actor loop.
    ///
    /// Powers the core rail, releases the chips from reset, enumerates
    /// them against the declared topology, assigns addresses, and
    /// writes initial registers. Sets the lifecycle to
    /// [`Lifecycle::RampingForVerify`] and starts the mover toward
    /// `target`.
    ///
    /// A regulator that is not ready or refuses the voltage needed at
    /// the reset frequency is not an error. In either case, this
    /// returns `Ok` with the chain still [`Lifecycle::Off`] and the
    /// mover [`Motion::StoppedShort`].
    pub(super) async fn start_bring_up(
        &mut self,
        target: Frequency,
        register_responses: &mut mpsc::Receiver<RegisterResponse>,
    ) -> Result<()> {
        // Power the core rail at the reset-frequency voltage before
        // releasing reset.
        let reset = *self.config.freq_range.start();
        let refused_before = self.mover.motion.is_short();
        self.mover.motion = Motion::AtRest;
        let answer = match self.wanted_voltage(reset) {
            // The rail is off, so the request does not step.
            Some(need) => self.ask_for_voltage(need, reset).await?,
            None => Answer::Granted,
        };
        match answer {
            Answer::Granted => {}
            Answer::Refused => {
                self.mover.motion = Motion::StoppedShort;
                if refused_before {
                    debug!("Core rail still refused; the chain stays off");
                } else {
                    info!(
                        rail = %self.mover.rail_voltage,
                        "The regulator refused the voltage for the reset clock; \
                         leaving the chain off"
                    );
                }
                return Ok(());
            }
            Answer::NotReady => {
                self.mover.motion = Motion::StoppedShort;
                if refused_before {
                    debug!("Regulator still not ready; the chain stays off");
                } else {
                    info!("The regulator is not ready; leaving the chain off");
                }
                return Ok(());
            }
        }
        debug!("Enabling core voltage");
        match self.peripherals.regulator.enable().await {
            Err(regulator::Error::Driver(regulator::DriverError::NotReady)) => {
                self.mover.motion = Motion::StoppedShort;
                if refused_before {
                    debug!("Regulator still not ready; the chain stays off");
                } else {
                    info!("The regulator is not ready; leaving the chain off");
                }
                return Ok(());
            }
            enabled => enabled.context("failed to enable core voltage")?,
        }
        self.turn_off_failed = false;
        time::sleep(Duration::from_millis(500)).await;

        debug!("Releasing chip reset");
        self.peripherals
            .reset_line
            .release()
            .await
            .context("failed to release chip reset")?;
        self.mover.current_freq = Some(reset);
        self.mover.pll_written = false;
        self.mover.programmed_deadline = None;

        time::sleep(Duration::from_millis(200)).await;

        debug!("Configuring version mask");
        for _ in 1..=3 {
            self.chip_commands
                .send(RegisterCommand::WriteRegister(WriteRegister {
                    destination: Destination::Broadcast,
                    register: Register::MidstateConfig(MidstateConfig::full_rolling()),
                }))
                .await
                .context("failed to send version mask")?;
            time::sleep(Duration::from_millis(5)).await;
        }

        time::sleep(Duration::from_millis(10)).await;

        // Enumerate the chips and check them against the declared
        // topology. The version mask above switched the chips to the
        // 11-byte response format the codec parses.
        debug!("Enumerating chips");
        let replies = RegisterClient::new(&mut self.chip_commands, register_responses)
            .broadcast_read(RegisterAddress::ChipId)
            .await
            .context("chip enumeration failed")?;
        if replies.len() != self.chain.chip_count() {
            bail!(
                "found {} chips, declared topology has {}",
                replies.len(),
                self.chain.chip_count()
            );
        }
        for (index, reply) in replies.iter().enumerate() {
            let Register::ChipId(chip_id) = reply.register else {
                bail!(
                    "chip {index} enumeration returned unexpected register {:?}",
                    reply.register
                );
            };
            if !self.config.verify_model(chip_id.model) {
                bail!(
                    "chip {index} reported model {:?}, expected {:?}",
                    chip_id.model,
                    self.config.model
                );
            }
        }
        debug!(chips = replies.len(), "Chip enumeration complete");

        debug!("Sending pre-configuration registers");

        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::SoftResetControl(self.config.soft_reset_defaults),
            }))
            .await?;
        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::MiscControl(self.config.misc_control),
            }))
            .await?;

        self.chip_commands
            .send(RegisterCommand::ChainInactive(ChainInactive))
            .await
            .context("failed to send ChainInactive")?;

        // Address the chips in chain order. After ChainInactive, the
        // first unaddressed chip adopts each SetChipAddress and
        // forwards later ones downstream, so one command per chip
        // addresses the whole chain.
        self.chain
            .assign_addresses()
            .context("chip address assignment failed")?;
        {
            let mut published = self.sys.write();
            for (id, chip) in self.chain.chips() {
                published.set(&self.work.chips[id.index()].attrs.address, chip.address);
            }
        }
        for (_, chip) in self.chain.chips() {
            self.chip_commands
                .send(RegisterCommand::SetChipAddress(SetChipAddress {
                    chip_address: chip.address,
                }))
                .await
                .context("failed to send SetChipAddress")?;
        }

        debug!("Sending broadcast core configuration");

        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::CoreMailbox(self.config.clock_select),
            }))
            .await?;
        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::CoreMailbox(CoreCommand::write_all(
                    CoreRegister::ClockDelay,
                    0x0C,
                )),
            }))
            .await?;

        // Reset the ticket mask to the chip model's base difficulty.
        // send_job lowers it when a task's share target is easier.
        self.work.asic_difficulty = self.work.base_asic_difficulty;
        let ticket_mask = TicketMask::new(self.work.asic_difficulty);

        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::TicketMask(ticket_mask),
            }))
            .await?;
        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::IoDriverStrength(IoDriverStrength::normal()),
            }))
            .await?;

        debug!("Sending chip-specific configuration");

        for (_, chip) in self.chain.chips() {
            let destination = Destination::Chip(chip.address);
            self.chip_commands
                .send(RegisterCommand::WriteRegister(WriteRegister {
                    destination,
                    register: Register::SoftResetControl(self.config.core_reset),
                }))
                .await?;
            self.chip_commands
                .send(RegisterCommand::WriteRegister(WriteRegister {
                    destination,
                    register: Register::MiscControl(self.config.misc_control),
                }))
                .await?;
            self.chip_commands
                .send(RegisterCommand::WriteRegister(WriteRegister {
                    destination,
                    register: Register::CoreMailbox(self.config.clock_select),
                }))
                .await?;
            self.chip_commands
                .send(RegisterCommand::WriteRegister(WriteRegister {
                    destination,
                    register: Register::CoreMailbox(CoreCommand::write_all(
                        CoreRegister::ClockDelay,
                        0x0C,
                    )),
                }))
                .await?;
            self.chip_commands
                .send(RegisterCommand::WriteRegister(WriteRegister {
                    destination,
                    register: Register::CoreMailbox(CoreCommand::write_all(
                        CoreRegister::CoreEnable,
                        0xAA,
                    )),
                }))
                .await?;
        }

        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::AdcCtrl1(AdcCtrl1::bring_up()),
            }))
            .await?;
        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::AnalogMux(self.config.analog_mux),
            }))
            .await?;
        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::AdcCtrl1(AdcCtrl1::bring_up()),
            }))
            .await?;
        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::CoreMailbox(CoreCommand::nonce_bin_overflow(true)),
            }))
            .await?;

        // Hand off the frequency ramp to the actor loop so commands,
        // ceiling changes, settings, and chip responses keep flowing.
        self.lifecycle = Lifecycle::RampingForVerify;
        self.mover.seek(target);
        Ok(())
    }

    /// Completes chain bring-up after the frequency ramp settles.
    ///
    /// Writes the final configuration, verifies each chip by register
    /// readback, transitions to [`Lifecycle::Running`], and sends any
    /// waiting task.
    pub(super) async fn finish_bring_up(
        &mut self,
        register_responses: &mut mpsc::Receiver<RegisterResponse>,
    ) -> Result<()> {
        // A refused voltage request may have stopped the ramp short of
        // the target, so verify against the clock the chips reached.
        let reached = self
            .mover
            .current_freq
            .context("the chain has no clock after its ramp")?;

        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::MidstateConfig(MidstateConfig::full_rolling()),
            }))
            .await?;
        self.work.version_mask = GeneralPurposeBits::full();

        time::sleep(Duration::from_millis(150)).await;

        // Count any unsolicited core register reports queued during
        // the final ramp step before RegisterClient drains stale
        // traffic.
        while let Ok(response) = register_responses.try_recv() {
            self.take_register_response(response);
        }

        // Verify bring-up by reading configuration back from each chip
        // at its assigned address. A directed read answered at that
        // address also proves the chip adopted it.
        debug!("Verifying chain configuration");
        let ticket_mask = TicketMask::new(self.work.asic_difficulty);
        let reached_pll = self
            .config
            .calculate_pll(reached)
            .context("no PLL solution for the frequency reached")?;
        // Each register reads back as written, except PLL_DIVIDER
        // bit 31 (LOCKED), which a healthy chip sets after the ramp.
        let expected = [
            Register::MiscControl(self.config.misc_control),
            Register::TicketMask(ticket_mask),
            Register::PllDivider(PllDivider {
                locked: true,
                ..reached_pll
            }),
        ];
        let addresses: Vec<u8> = self.chain.chips().map(|(_, chip)| chip.address).collect();
        let mut client = RegisterClient::new(&mut self.chip_commands, register_responses);
        for address in addresses {
            for register in &expected {
                let actual = client
                    .read(address, register.address())
                    .await
                    .context("bring-up verification read failed")?;
                if actual != *register {
                    bail!(
                        "chip 0x{address:02x} readback mismatch: \
                         expected {register:?}, read {actual:?}"
                    );
                }
            }
        }
        debug!("Chain configuration verified");

        self.lifecycle = Lifecycle::Running;

        if let Some(task) = self.work.current_task.clone() {
            match self.send_job(&task).await {
                Ok(()) => self.set_active(true),
                Err(e) => {
                    error!(error = %e, "Failed to send the waiting job");
                    self.work.current_task = None;
                    self.set_active(false);
                }
            }
        }
        Ok(())
    }
}
