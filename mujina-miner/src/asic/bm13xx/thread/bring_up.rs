//! Chain bring-up for a BM13xx hash thread.

use anyhow::{Context as _, Result, bail};
use futures::SinkExt;
use tokio::sync::mpsc;
use tokio::time::{self, Duration};

use super::{Actor, generate_frequency_ramp_steps};
use crate::{
    asic::bm13xx::{
        command::{
            ChainInactive, ChipCommandSink, Destination, RegisterCommand, SetChipAddress,
            SinkError, WriteRegister,
        },
        register::{
            AdcCtrl1, CoreCommand, CoreRegister, IoDriverStrength, MidstateConfig, PllDivider,
            Register, RegisterAddress, TicketMask,
        },
        register_client::RegisterClient,
        response::RegisterResponse,
    },
    tracing::prelude::*,
};

impl<W> Actor<W>
where
    W: ChipCommandSink + Unpin,
    SinkError<W>: std::error::Error + Send + Sync + 'static,
{
    pub(super) async fn ensure_chain_initialized(
        &mut self,
        register_responses: &mut mpsc::Receiver<RegisterResponse>,
    ) -> Result<()> {
        if self.chain_initialized {
            return Ok(());
        }

        trace!("Initializing chain on first assignment.");
        self.initialize_chain(register_responses).await?;
        self.chain_initialized = true;
        Ok(())
    }

    /// Initializes the chip chain for mining.
    ///
    /// Powers the core rail, releases the chips from reset,
    /// enumerates them against the declared topology, assigns
    /// addresses, configures all registers, and ramps the frequency
    /// to target.
    async fn initialize_chain(
        &mut self,
        register_responses: &mut mpsc::Receiver<RegisterResponse>,
    ) -> Result<()> {
        // Power the core rail before releasing reset
        debug!("Enabling core voltage");
        self.peripherals
            .regulator
            .enable()
            .await
            .context("failed to enable core voltage")?;
        time::sleep(Duration::from_millis(500)).await;

        debug!("Releasing chip reset");
        self.peripherals
            .reset_line
            .release()
            .await
            .context("failed to release chip reset")?;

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

        // Ticket mask
        let ticket_mask = TicketMask::new(self.work.base_asic_difficulty);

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

        // Frequency ramping from the reset frequency to the
        // configured target
        let ramp = *self.config.freq_range.start()..=self.config.default_freq;
        debug!(
            "Ramping frequency from {} MHz to {} MHz",
            ramp.start().mhz(),
            ramp.end().mhz()
        );
        let frequency_steps =
            generate_frequency_ramp_steps(&self.config, ramp, self.config.ramp_step);

        for (i, pll_config) in frequency_steps.iter().enumerate() {
            self.chip_commands
                .send(RegisterCommand::WriteRegister(WriteRegister {
                    destination: Destination::Broadcast,
                    register: Register::PllDivider(*pll_config),
                }))
                .await
                .context("PLL ramp failed")?;

            time::sleep(Duration::from_millis(100)).await;

            if i % 10 == 0 || i == frequency_steps.len() - 1 {
                trace!("Frequency ramp step {}/{}", i + 1, frequency_steps.len());
            }
        }

        debug!("Frequency ramping complete");

        let target_pll = self
            .config
            .calculate_pll(self.config.default_freq)
            .context("no PLL solution for the target frequency")?;
        let deadline = self
            .config
            .hash_counting_number(target_pll, self.chain.chip_count());

        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::HashCountingNumber(deadline),
            }))
            .await?;
        self.chip_commands
            .send(RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::MidstateConfig(MidstateConfig::full_rolling()),
            }))
            .await?;

        time::sleep(Duration::from_millis(150)).await;

        // Verify bring-up by reading configuration back from every
        // chip at its assigned address; a directed read answered at
        // that address also proves the chip took it.
        debug!("Verifying chain configuration");
        // Each register reads back as written, except PLL_DIVIDER
        // bit 31 (LOCKED), which a healthy chip sets after the ramp.
        let expected = [
            Register::MiscControl(self.config.misc_control),
            Register::TicketMask(ticket_mask),
            Register::PllDivider(PllDivider {
                locked: true,
                ..target_pll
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

        Ok(())
    }
}
