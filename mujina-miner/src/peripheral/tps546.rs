//! TPS546 Power Management Controller Driver
//!
//! This module provides a driver for the Texas Instruments TPS546
//! family of synchronous buck converters with PMBus interface.
//!
//! Datasheet: <https://www.ti.com/lit/ds/symlink/tps546d24a.pdf>

use std::sync::Arc;
use std::time::Duration;

use crate::tracing::prelude::*;
use anyhow::{Result, bail};
use async_trait::async_trait;
use thiserror::Error;
use tokio::sync::Mutex;

use super::pmbus::{self, PmbusCommand, StatusDecoder, VoutMode, linear11};
use crate::hw_trait::{HwError, I2c};
use crate::regulator::{Constraints, Driver, DriverError, RampRate, RegulatorReadings};
use crate::types::{Current, Power, Ratio, Temperature, Voltage};

/// Constants for TPS546 device identification
pub mod constants {
    /// Default I2C address for TPS546
    pub const DEFAULT_ADDRESS: u8 = 0x24;

    /// Known device IDs for TPS546 variants
    pub const DEVICE_ID1: [u8; 6] = [0x54, 0x49, 0x54, 0x6B, 0x24, 0x41]; // TPS546D24A
    pub const DEVICE_ID2: [u8; 6] = [0x54, 0x49, 0x54, 0x6D, 0x24, 0x41]; // TPS546D24A
    pub const DEVICE_ID3: [u8; 6] = [0x54, 0x49, 0x54, 0x6D, 0x24, 0x62]; // TPS546D24S
}

// Use constants for driver
use constants::{DEFAULT_ADDRESS, DEVICE_ID1, DEVICE_ID2, DEVICE_ID3};

/// TPS546 configuration parameters
#[derive(Debug, Clone)]
pub struct Tps546Config {
    // Phase and frequency
    /// Phase configuration (0x00 for single phase, 0xFF for all phases)
    pub phase: u8,
    /// Switching frequency (kHz)
    pub frequency_switch_khz: i32,

    // Input voltage thresholds
    /// Input voltage turn-on threshold.
    pub vin_on: Voltage,
    /// Input voltage turn-off threshold.
    pub vin_off: Voltage,
    /// Input undervoltage warning limit, or `None` to leave the chip's
    /// stored value alone.
    pub vin_uv_warn_limit: Option<Voltage>,
    /// Input overvoltage fault limit.
    pub vin_ov_fault_limit: Voltage,
    /// Input overvoltage fault response byte
    pub vin_ov_fault_response: u8,

    // Output voltage configuration
    /// Output voltage scale factor
    pub vout_scale_loop: f32,
    /// Minimum output voltage.
    pub vout_min: Voltage,
    /// Maximum output voltage.
    pub vout_max: Voltage,
    /// Initial output voltage command.
    pub vout_command: Voltage,
    /// Output voltage slew rate in mV/us.
    ///
    /// The chip supports 0.063--15.933 mV/us.
    pub vout_transition_rate: f32,

    // Output voltage protection and margining. Each value is a
    // ratio of VOUT_COMMAND. The REL bit in VOUT_MODE is set on
    // this part, so the chip scales these thresholds with the set
    // point.
    /// Output overvoltage fault limit.
    pub vout_ov_fault_limit: Ratio,
    /// Output overvoltage warning limit.
    pub vout_ov_warn_limit: Ratio,
    /// Margin high level.
    pub vout_margin_high: Ratio,
    /// Margin low level.
    pub vout_margin_low: Ratio,
    /// Output undervoltage warning limit.
    pub vout_uv_warn_limit: Ratio,
    /// Output undervoltage fault limit.
    pub vout_uv_fault_limit: Ratio,
    /// Output overvoltage fault response byte, or `None` to leave the
    /// chip's stored value alone.
    pub vout_ov_fault_response: Option<u8>,
    /// Output undervoltage fault response byte, or `None` to leave
    /// the chip's stored value alone.
    pub vout_uv_fault_response: Option<u8>,

    // Output current protection
    /// Output current overcurrent warning limit (A)
    pub iout_oc_warn_limit: f32,
    /// Output current overcurrent fault limit (A)
    pub iout_oc_fault_limit: f32,
    /// Output overcurrent fault response byte
    pub iout_oc_fault_response: u8,

    // Temperature protection
    /// Overtemperature warning limit (degC)
    pub ot_warn_limit: i32,
    /// Overtemperature fault limit (degC)
    pub ot_fault_limit: i32,
    /// Overtemperature fault response byte
    pub ot_fault_response: u8,

    // Timing configuration
    /// Turn-on delay (ms)
    pub ton_delay: i32,
    /// Turn-on rise time (ms)
    pub ton_rise: i32,
    /// Maximum turn-on fault limit (ms)
    pub ton_max_fault_limit: i32,
    /// Turn-on maximum fault response byte
    pub ton_max_fault_response: u8,
    /// Turn-off delay (ms)
    pub toff_delay: i32,
    /// Turn-off fall time (ms)
    pub toff_fall: i32,

    // Pin configuration
    /// Pin detect override value
    pub pin_detect_override: u16,
    /// Whether the output requires the control pin (EN/UVLO) asserted.
    ///
    /// When true, the chip requires both the OPERATION command and the
    /// control pin. A board that drives the pin sets this so the output
    /// turns off when the driver loses power. A board that does not
    /// drive the pin must leave this false, or the pin level decides
    /// whether the output can turn on.
    pub obey_control_pin: bool,

    /// Tuning computed for the board's power stage, or `None` to run
    /// on what the chip loads from its pin straps and NVM.
    pub power_stage: Option<PowerStageTuning>,
}

impl Tps546Config {
    /// Returns the regulator constraints for this configuration.
    ///
    /// The voltage range is `VOUT_MIN`--`VOUT_MAX`, the ramp rate is
    /// `VOUT_TRANSITION_RATE`, and the turn-on time is `TON_DELAY`
    /// plus `TON_RISE`, so the regulator waits as long as the chip
    /// takes. A board that allows less than the chip narrows the
    /// range.
    pub fn constraints(&self) -> Constraints {
        let turn_on_ms = (self.ton_delay.max(0) as u64) + (self.ton_rise.max(0) as u64);
        // Round down to uV/us from the quantized sixteenths written
        // to the chip so software never waits less than hardware.
        let uv_per_us =
            u32::from(transition_rate_sixteenths(self.vout_transition_rate)) * 1000 / 16;
        Constraints {
            voltage: self.vout_min..=self.vout_max,
            ramp_rate: RampRate::from_uv_per_us(uv_per_us),
            turn_on_time: Duration::from_millis(turn_on_ms),
        }
    }
}

/// Loop compensation and current-sense tuning for a power stage.
///
/// The chip loads these registers from its pin-strap resistors and
/// NVM at power-up. A board whose designer computed values for its
/// own inductor and output capacitors writes them at each
/// bring-up instead.
#[derive(Debug, Clone)]
pub struct PowerStageTuning {
    /// COMPENSATION_CONFIG, the five bytes TI's compensation
    /// calculator produces.
    pub compensation: [u8; 5],
    /// POWER_STAGE_CONFIG.
    pub power_stage: u8,
    /// TELEMETRY_CONFIG, six bytes.
    pub telemetry: [u8; 6],
    /// IOUT_CAL_GAIN, raw Linear11.
    pub iout_cal_gain: u16,
    /// IOUT_CAL_OFFSET, raw Linear11.
    pub iout_cal_offset: u16,
}

/// Outcome of one telemetry pass against a TPS546.
#[derive(Debug, Clone, PartialEq)]
pub struct Tps546Telemetry {
    /// Measurements read during this pass (`None` for any read that
    /// failed).
    pub readings: RegulatorReadings,
    /// Health and reachability observed on the chip during this pass.
    pub status: TelemetryStatus,
}

/// Health and reachability of a TPS546 from a telemetry pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TelemetryStatus {
    /// The chip answered and reported no critical faults.
    Ok,
    /// The chip answered and reported a critical PMBus fault, which
    /// was logged and cleared.
    Fault(String),
    /// An I2C transport error prevented talking to the chip (for
    /// example, input power was lost).
    Unreachable,
}

/// TPS546 error types
#[derive(Error, Debug)]
pub enum Tps546Error {
    #[error("Device ID mismatch")]
    DeviceIdMismatch,
    #[error("VOUT_MODE 0x{0:02x} does not have the REL bit set")]
    UnsupportedVoutMode(u8),
    #[error("Voltage out of range: {0:.2}V (min: {1:.2}V, max: {2:.2}V)")]
    VoltageOutOfRange(f32, f32, f32),
    #[error("PMBus fault detected: {0}")]
    FaultDetected(String),
    #[error("OPERATION reads back 0x{readback:02x} after commanding 0x{commanded:02x}")]
    OperationNotAccepted { commanded: u8, readback: u8 },
}

/// TPS546 driver
pub struct Tps546<I2C> {
    i2c: I2C,
    address: u8,
    config: Tps546Config,
    /// Cached VOUT_MODE value to avoid redundant reads
    cached_vout_mode: Option<u8>,
    /// Whether the configuration has been written to the chip.
    configured: bool,
}

impl<I2C: I2c> Tps546<I2C> {
    /// Creates a TPS546 driver at the default I2C address (`0x24`).
    pub fn new(i2c: I2C, config: Tps546Config) -> Self {
        Self::with_address(i2c, DEFAULT_ADDRESS, config)
    }

    /// Creates a TPS546 driver at the given 7-bit I2C address.
    pub fn with_address(i2c: I2C, address: u8, config: Tps546Config) -> Self {
        Self {
            i2c,
            address,
            config,
            cached_vout_mode: None,
            configured: false,
        }
    }

    /// Returns whether the configuration has reached the chip.
    ///
    /// False until `init` succeeds. While the chip's input supply is
    /// off, the chip does not answer and `init` fails.
    pub fn is_configured(&self) -> bool {
        self.configured
    }

    /// Marks the chip unconfigured and clears the cached `VOUT_MODE`.
    ///
    /// A board monitor calls this when the chip's input supply is lost
    /// so the driver reports `NotReady` until `init` succeeds again.
    pub fn mark_unconfigured(&mut self) {
        self.configured = false;
        self.cached_vout_mode = None;
    }

    /// Initialize the TPS546
    pub async fn init(&mut self) -> Result<()> {
        debug!("Initializing TPS546 power regulator");
        self.configured = false;
        self.cached_vout_mode = None;

        // First verify device ID to ensure I2C communication is working
        self.verify_device_id().await?;

        // Turn off output during configuration
        self.write_byte(
            PmbusCommand::Operation,
            pmbus::Operation::OffImmediate.as_u8(),
        )
        .await?;
        debug!("Power output turned off");

        // Configure ON_OFF_CONFIG immediately after turning off.
        // The OPERATION command always counts. The control pin
        // counts too when the board asks for it.
        let mut on_off_config = pmbus::OnOffConfig::DELAY
            | pmbus::OnOffConfig::POLARITY
            | pmbus::OnOffConfig::CMD
            | pmbus::OnOffConfig::PU;
        if self.config.obey_control_pin {
            on_off_config |= pmbus::OnOffConfig::CP;
        }
        self.write_byte(PmbusCommand::OnOffConfig, on_off_config.bits())
            .await?;
        let mut config_desc = Vec::new();
        if on_off_config.contains(pmbus::OnOffConfig::PU) {
            config_desc.push("PowerUp from CONTROL");
        }
        if on_off_config.contains(pmbus::OnOffConfig::CMD) {
            config_desc.push("OPERATION cmd enabled");
        }
        if on_off_config.contains(pmbus::OnOffConfig::CP) {
            config_desc.push("CONTROL pin present");
        }
        if on_off_config.contains(pmbus::OnOffConfig::POLARITY) {
            config_desc.push("Active high");
        }
        if on_off_config.contains(pmbus::OnOffConfig::DELAY) {
            config_desc.push("Turn-off delay enabled");
        }
        debug!(
            "ON_OFF_CONFIG set to 0x{:02X} ({})",
            on_off_config.bits(),
            config_desc.join(", ")
        );

        // Read VOUT_MODE and verify the REL bit is set before writing
        // relative OV/UV and margin ratios.
        let vout_mode = self.read_byte(PmbusCommand::VoutMode).await?;
        debug!("VOUT_MODE: 0x{:02X}", vout_mode);
        if !VoutMode::new(vout_mode).is_relative() {
            bail!(Tps546Error::UnsupportedVoutMode(vout_mode));
        }
        self.cached_vout_mode = Some(vout_mode);

        // Write entire configuration like esp-miner does
        self.write_config().await?;

        // Read back STATUS_WORD for verification
        let status = self.read_word(PmbusCommand::StatusWord).await?;
        let status_desc = self.decode_status_word(status);
        if status_desc.is_empty() {
            debug!("STATUS_WORD after config: 0x{:04X}", status);
        } else {
            debug!(
                "STATUS_WORD after config: 0x{:04X} ({})",
                status,
                status_desc.join(", ")
            );
        }

        self.configured = true;
        Ok(())
    }

    /// Write all configuration parameters from the config struct
    async fn write_config(&mut self) -> Result<()> {
        trace!("---Writing new config values to TPS546---");

        // Phase configuration
        trace!("Setting PHASE: {:02X}", self.config.phase);
        self.write_byte(PmbusCommand::Phase, self.config.phase)
            .await?;

        // Switching frequency
        trace!("Setting FREQUENCY: {}kHz", self.config.frequency_switch_khz);
        self.write_word(
            PmbusCommand::FrequencySwitch,
            self.int_to_slinear11(self.config.frequency_switch_khz)?,
        )
        .await?;

        // Input voltage thresholds
        if let Some(limit) = self.config.vin_uv_warn_limit {
            trace!("Setting VIN_UV_WARN_LIMIT: {:.2}V", limit.volts());
            self.write_word(
                PmbusCommand::VinUvWarnLimit,
                self.float_to_slinear11(limit.volts())?,
            )
            .await?;
        }

        trace!("Setting VIN_ON: {:.2}V", self.config.vin_on.volts());
        self.write_word(
            PmbusCommand::VinOn,
            self.float_to_slinear11(self.config.vin_on.volts())?,
        )
        .await?;

        trace!("Setting VIN_OFF: {:.2}V", self.config.vin_off.volts());
        self.write_word(
            PmbusCommand::VinOff,
            self.float_to_slinear11(self.config.vin_off.volts())?,
        )
        .await?;

        trace!(
            "Setting VIN_OV_FAULT_LIMIT: {:.2}V",
            self.config.vin_ov_fault_limit.volts()
        );
        self.write_word(
            PmbusCommand::VinOvFaultLimit,
            self.float_to_slinear11(self.config.vin_ov_fault_limit.volts())?,
        )
        .await?;

        trace!(
            "Setting VIN_OV_FAULT_RESPONSE: 0x{:02X}",
            self.config.vin_ov_fault_response
        );
        self.write_byte(
            PmbusCommand::VinOvFaultResponse,
            self.config.vin_ov_fault_response,
        )
        .await?;

        // Output voltage configuration
        trace!("Setting VOUT SCALE: {:.2}", self.config.vout_scale_loop);
        self.write_word(
            PmbusCommand::VoutScaleLoop,
            self.float_to_slinear11(self.config.vout_scale_loop)?,
        )
        .await?;

        // Write VOUT_MAX and VOUT_MIN before VOUT_COMMAND so a prior
        // NVM bound does not clamp VOUT_COMMAND and latch a warning.
        trace!("Setting VOUT_MAX: {:.2}V", self.config.vout_max.volts());
        let vout_max = self.encode_voltage(self.config.vout_max.volts()).await?;
        self.write_word(PmbusCommand::VoutMax, vout_max).await?;

        trace!("Setting VOUT_MIN: {:.2}V", self.config.vout_min.volts());
        let vout_min = self.encode_voltage(self.config.vout_min.volts()).await?;
        self.write_word(PmbusCommand::VoutMin, vout_min).await?;

        trace!(
            "Setting VOUT_COMMAND: {:.2}V",
            self.config.vout_command.volts()
        );
        let vout_command = self
            .encode_voltage(self.config.vout_command.volts())
            .await?;
        self.write_word(PmbusCommand::VoutCommand, vout_command)
            .await?;

        trace!(
            "Setting VOUT_TRANSITION_RATE: {:.3}mV/us",
            self.config.vout_transition_rate
        );
        self.write_word(
            PmbusCommand::VoutTransitionRate,
            transition_rate_word(self.config.vout_transition_rate),
        )
        .await?;

        // Output voltage protection (ratios of VOUT_COMMAND)
        trace!(
            "Setting VOUT_OV_FAULT_LIMIT: {:.2}",
            self.config.vout_ov_fault_limit.factor()
        );
        let vout_ov_fault = self
            .encode_voltage(self.config.vout_ov_fault_limit.factor())
            .await?;
        self.write_word(PmbusCommand::VoutOvFaultLimit, vout_ov_fault)
            .await?;

        trace!(
            "Setting VOUT_OV_WARN_LIMIT: {:.2}",
            self.config.vout_ov_warn_limit.factor()
        );
        let vout_ov_warn = self
            .encode_voltage(self.config.vout_ov_warn_limit.factor())
            .await?;
        self.write_word(PmbusCommand::VoutOvWarnLimit, vout_ov_warn)
            .await?;

        trace!(
            "Setting VOUT_MARGIN_HIGH: {:.2}",
            self.config.vout_margin_high.factor()
        );
        let vout_margin_high = self
            .encode_voltage(self.config.vout_margin_high.factor())
            .await?;
        self.write_word(PmbusCommand::VoutMarginHigh, vout_margin_high)
            .await?;

        trace!(
            "Setting VOUT_MARGIN_LOW: {:.2}",
            self.config.vout_margin_low.factor()
        );
        let vout_margin_low = self
            .encode_voltage(self.config.vout_margin_low.factor())
            .await?;
        self.write_word(PmbusCommand::VoutMarginLow, vout_margin_low)
            .await?;

        trace!(
            "Setting VOUT_UV_WARN_LIMIT: {:.2}",
            self.config.vout_uv_warn_limit.factor()
        );
        let vout_uv_warn = self
            .encode_voltage(self.config.vout_uv_warn_limit.factor())
            .await?;
        self.write_word(PmbusCommand::VoutUvWarnLimit, vout_uv_warn)
            .await?;

        trace!(
            "Setting VOUT_UV_FAULT_LIMIT: {:.2}",
            self.config.vout_uv_fault_limit.factor()
        );
        let vout_uv_fault = self
            .encode_voltage(self.config.vout_uv_fault_limit.factor())
            .await?;
        self.write_word(PmbusCommand::VoutUvFaultLimit, vout_uv_fault)
            .await?;

        if let Some(response) = self.config.vout_ov_fault_response {
            trace!("Setting VOUT_OV_FAULT_RESPONSE: 0x{:02X}", response);
            self.write_byte(PmbusCommand::VoutOvFaultResponse, response)
                .await?;
        }

        if let Some(response) = self.config.vout_uv_fault_response {
            trace!("Setting VOUT_UV_FAULT_RESPONSE: 0x{:02X}", response);
            self.write_byte(PmbusCommand::VoutUvFaultResponse, response)
                .await?;
        }

        // Output current protection
        trace!("----- IOUT");
        trace!(
            "Setting IOUT_OC_WARN_LIMIT: {:.2}A",
            self.config.iout_oc_warn_limit
        );
        self.write_word(
            PmbusCommand::IoutOcWarnLimit,
            self.float_to_slinear11(self.config.iout_oc_warn_limit)?,
        )
        .await?;

        trace!(
            "Setting IOUT_OC_FAULT_LIMIT: {:.2}A",
            self.config.iout_oc_fault_limit
        );
        self.write_word(
            PmbusCommand::IoutOcFaultLimit,
            self.float_to_slinear11(self.config.iout_oc_fault_limit)?,
        )
        .await?;

        trace!(
            "Setting IOUT_OC_FAULT_RESPONSE: 0x{:02X}",
            self.config.iout_oc_fault_response
        );
        self.write_byte(
            PmbusCommand::IoutOcFaultResponse,
            self.config.iout_oc_fault_response,
        )
        .await?;

        // Temperature protection
        trace!("----- TEMPERATURE");
        trace!("Setting OT_WARN_LIMIT: {} degC", self.config.ot_warn_limit);
        self.write_word(
            PmbusCommand::OtWarnLimit,
            self.int_to_slinear11(self.config.ot_warn_limit)?,
        )
        .await?;

        trace!(
            "Setting OT_FAULT_LIMIT: {} degC",
            self.config.ot_fault_limit
        );
        self.write_word(
            PmbusCommand::OtFaultLimit,
            self.int_to_slinear11(self.config.ot_fault_limit)?,
        )
        .await?;

        trace!(
            "Setting OT_FAULT_RESPONSE: 0x{:02X}",
            self.config.ot_fault_response
        );
        self.write_byte(PmbusCommand::OtFaultResponse, self.config.ot_fault_response)
            .await?;

        // Timing configuration
        trace!("----- TIMING");
        trace!("Setting TON_DELAY: {}ms", self.config.ton_delay);
        self.write_word(
            PmbusCommand::TonDelay,
            self.int_to_slinear11(self.config.ton_delay)?,
        )
        .await?;

        trace!("Setting TON_RISE: {}ms", self.config.ton_rise);
        self.write_word(
            PmbusCommand::TonRise,
            self.int_to_slinear11(self.config.ton_rise)?,
        )
        .await?;

        trace!(
            "Setting TON_MAX_FAULT_LIMIT: {}ms",
            self.config.ton_max_fault_limit
        );
        self.write_word(
            PmbusCommand::TonMaxFaultLimit,
            self.int_to_slinear11(self.config.ton_max_fault_limit)?,
        )
        .await?;

        trace!(
            "Setting TON_MAX_FAULT_RESPONSE: 0x{:02X}",
            self.config.ton_max_fault_response
        );
        self.write_byte(
            PmbusCommand::TonMaxFaultResponse,
            self.config.ton_max_fault_response,
        )
        .await?;

        trace!("Setting TOFF_DELAY: {}ms", self.config.toff_delay);
        self.write_word(
            PmbusCommand::ToffDelay,
            self.int_to_slinear11(self.config.toff_delay)?,
        )
        .await?;

        trace!("Setting TOFF_FALL: {}ms", self.config.toff_fall);
        self.write_word(
            PmbusCommand::ToffFall,
            self.int_to_slinear11(self.config.toff_fall)?,
        )
        .await?;

        // Pin detect override
        trace!(
            "Setting PIN_DETECT_OVERRIDE: 0x{:04X}",
            self.config.pin_detect_override
        );
        self.write_word(
            PmbusCommand::PinDetectOverride,
            self.config.pin_detect_override,
        )
        .await?;

        if let Some(tuning) = self.config.power_stage.clone() {
            trace!("----- POWER STAGE");
            trace!("Setting COMPENSATION_CONFIG: {:02X?}", tuning.compensation);
            self.write_block(PmbusCommand::CompensationConfig, &tuning.compensation)
                .await?;
            // The chip takes time to load new loop coefficients.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;

            trace!("Setting POWER_STAGE_CONFIG: 0x{:02X}", tuning.power_stage);
            self.write_block(PmbusCommand::PowerStageConfig, &[tuning.power_stage])
                .await?;

            trace!("Setting TELEMETRY_CONFIG: {:02X?}", tuning.telemetry);
            self.write_block(PmbusCommand::TelemetryConfig, &tuning.telemetry)
                .await?;

            trace!("Setting IOUT_CAL_GAIN: 0x{:04X}", tuning.iout_cal_gain);
            self.write_word(PmbusCommand::IoutCalGain, tuning.iout_cal_gain)
                .await?;

            trace!("Setting IOUT_CAL_OFFSET: 0x{:04X}", tuning.iout_cal_offset);
            self.write_word(PmbusCommand::IoutCalOffset, tuning.iout_cal_offset)
                .await?;
        }

        debug!("TPS546 configuration written successfully");
        Ok(())
    }

    /// Verify the device ID
    async fn verify_device_id(&mut self) -> Result<()> {
        let mut id_data = vec![0u8; 7]; // Length byte + 6 ID bytes
        self.i2c
            .write_read(
                self.address,
                &[PmbusCommand::IcDeviceId.as_u8()],
                &mut id_data,
            )
            .await?;

        // First byte is length, actual ID starts at byte 1
        let device_id = &id_data[1..7];
        debug!(
            "Device ID: {:02X} {:02X} {:02X} {:02X} {:02X} {:02X}",
            device_id[0], device_id[1], device_id[2], device_id[3], device_id[4], device_id[5]
        );

        if device_id != DEVICE_ID1 && device_id != DEVICE_ID2 && device_id != DEVICE_ID3 {
            error!("Device ID mismatch");
            bail!(Tps546Error::DeviceIdMismatch);
        }

        Ok(())
    }

    /// Clear all faults
    pub async fn clear_faults(&mut self) -> Result<()> {
        self.i2c
            .write(self.address, &[PmbusCommand::ClearFaults.as_u8()])
            .await?;
        Ok(())
    }

    /// Sets the target voltage without changing the output state.
    pub async fn set_vout_target(&mut self, voltage: Voltage) -> Result<()> {
        if voltage < self.config.vout_min || voltage > self.config.vout_max {
            bail!(Tps546Error::VoltageOutOfRange(
                voltage.volts(),
                self.config.vout_min.volts(),
                self.config.vout_max.volts()
            ));
        }

        let value = self.encode_voltage(voltage.volts()).await?;
        self.write_word(PmbusCommand::VoutCommand, value).await?;
        debug!("VOUT_COMMAND set to {:.2}V", voltage.volts());
        Ok(())
    }

    /// Reads the target voltage (VOUT_COMMAND), independent of the
    /// output state.
    pub async fn get_vout_target(&mut self) -> Result<Voltage> {
        let value = self.read_word(PmbusCommand::VoutCommand).await?;
        let volts = self.decode_voltage(value).await?;
        Ok(Voltage::from_volts(volts))
    }

    /// Enables the output (OPERATION = ON).
    ///
    /// Fails unless the command reads back from the device.
    pub async fn enable_output(&mut self) -> Result<()> {
        self.write_operation(pmbus::Operation::On).await?;
        debug!("Output enabled");
        Ok(())
    }

    /// Disables the output immediately (OPERATION = OFF).
    ///
    /// Fails unless the command reads back from the device.
    pub async fn disable_output(&mut self) -> Result<()> {
        self.write_operation(pmbus::Operation::OffImmediate).await?;
        debug!("Output disabled");
        Ok(())
    }

    /// Whether the output is commanded on (OPERATION bit 7).
    pub async fn output_enabled(&mut self) -> Result<bool> {
        let op = self.read_byte(PmbusCommand::Operation).await?;
        Ok(op & pmbus::Operation::On.as_u8() != 0)
    }

    /// Writes OPERATION and confirms the device accepted it.
    ///
    /// A PMBus write can be acknowledged on the bus yet ignored by
    /// the device, so read the register back and fail on mismatch.
    async fn write_operation(&mut self, op: pmbus::Operation) -> Result<()> {
        self.write_byte(PmbusCommand::Operation, op.as_u8()).await?;
        let readback = self.read_byte(PmbusCommand::Operation).await?;
        if readback != op.as_u8() {
            bail!(Tps546Error::OperationNotAccepted {
                commanded: op.as_u8(),
                readback,
            });
        }
        Ok(())
    }

    /// Reads the measured input voltage.
    pub async fn get_vin(&mut self) -> Result<Voltage> {
        let value = self.read_word(PmbusCommand::ReadVin).await?;
        let volts = self.slinear11_to_float(value);
        Ok(Voltage::from_volts(volts))
    }

    /// Reads the measured output voltage.
    pub async fn get_vout(&mut self) -> Result<Voltage> {
        let value = self.read_word(PmbusCommand::ReadVout).await?;
        let volts = self.decode_voltage(value).await?;
        Ok(Voltage::from_volts(volts))
    }

    /// Read output current in milliamps
    pub async fn get_iout(&mut self) -> Result<u32> {
        // Set phase to 0xFF to read all phases, then restore the
        // configured phase so later reads see the expected setting.
        self.write_byte(PmbusCommand::Phase, 0xFF).await?;

        let read_result = self.read_word(PmbusCommand::ReadIout).await;
        let restore_result = if self.config.phase != 0xFF {
            self.write_byte(PmbusCommand::Phase, self.config.phase)
                .await
        } else {
            Ok(())
        };

        let value = read_result?;
        restore_result?;
        let amps = self.slinear11_to_float(value);
        Ok((amps * 1000.0) as u32)
    }

    /// Read temperature in degrees Celsius
    pub async fn get_temperature(&mut self) -> Result<i32> {
        let value = self.read_word(PmbusCommand::ReadTemperature1).await?;
        Ok(self.slinear11_to_int(value))
    }

    /// Calculate power in milliwatts
    pub async fn get_power(&mut self) -> Result<u32> {
        let vout = self.get_vout().await?;
        let iout_ma = self.get_iout().await?;
        let power_mw = (vout.mv() as u64 * iout_ma as u64) / 1000;
        Ok(power_mw as u32)
    }

    /// Reads the chip's status and telemetry for one monitor pass.
    ///
    /// A PMBus fault in the status is logged, cleared, and reported in
    /// [`Tps546Telemetry::status`], and the telemetry reads still run.
    /// An I2C transport error aborts the pass immediately with
    /// [`TelemetryStatus::Unreachable`] so an unpowered chip does not
    /// trigger fault-clear writes or repeated failing reads.
    pub async fn read_telemetry(&mut self) -> Tps546Telemetry {
        let status = match self.check_status().await {
            Ok(()) => TelemetryStatus::Ok,
            Err(e) => match e.downcast_ref::<Tps546Error>() {
                Some(Tps546Error::FaultDetected(desc)) => {
                    let desc = desc.clone();
                    error!("Power controller fault: {}", desc);
                    if let Err(clear_err) = self.clear_faults().await {
                        error!("Failed to clear faults: {}", clear_err);
                        if clear_err.downcast_ref::<HwError>().is_some() {
                            return Tps546Telemetry {
                                readings: RegulatorReadings::default(),
                                status: TelemetryStatus::Unreachable,
                            };
                        }
                    }
                    TelemetryStatus::Fault(desc)
                }
                _ => {
                    debug!(error = %e, "Power controller unreachable during telemetry pass");
                    return Tps546Telemetry {
                        readings: RegulatorReadings::default(),
                        status: TelemetryStatus::Unreachable,
                    };
                }
            },
        };

        let input_voltage = self.get_vin().await.ok();
        let voltage = self.get_vout().await.ok();
        let current_ma = self.get_iout().await.ok();
        let current = current_ma.map(|ma| Current::from_ma(i64::from(ma)));
        let power = match (voltage, current_ma) {
            (Some(vout), Some(ma)) => {
                let power_mw = (i64::from(vout.mv()) * i64::from(ma)) / 1000;
                Some(Power::from_mw(power_mw))
            }
            _ => None,
        };
        let temperature = self
            .get_temperature()
            .await
            .ok()
            .map(|c| Temperature::from_celsius(c as f32));

        Tps546Telemetry {
            readings: RegulatorReadings {
                input_voltage,
                voltage,
                current,
                power,
                temperature,
            },
            status,
        }
    }

    /// Check and report status
    pub async fn check_status(&mut self) -> Result<()> {
        let status = self.read_word(PmbusCommand::StatusWord).await?;

        if status == 0 {
            return Ok(());
        }

        // Track critical faults that should fail the check
        let mut critical_faults = Vec::new();
        let mut warnings = Vec::new();

        // Check for output voltage faults (critical)
        let status_flags = pmbus::StatusWord::from_bits_truncate(status);
        if status_flags.contains(pmbus::StatusWord::VOUT) {
            let vout_status = self.read_byte(PmbusCommand::StatusVout).await?;
            let desc = self.decode_status_vout(vout_status);

            // OV, UV, and TON_MAX faults are critical because the
            // output is outside its safe operating range.
            let vout_flags = pmbus::StatusVout::from_bits_truncate(vout_status);
            if vout_flags.intersects(
                pmbus::StatusVout::VOUT_OV_FAULT
                    | pmbus::StatusVout::VOUT_UV_FAULT
                    | pmbus::StatusVout::TON_MAX_FAULT,
            ) {
                error!(
                    "CRITICAL: VOUT fault detected: 0x{:02X} ({})",
                    vout_status,
                    desc.join(", ")
                );
                critical_faults.push(format!("VOUT fault: {}", desc.join(", ")));
            } else {
                warn!("VOUT warning: 0x{:02X} ({})", vout_status, desc.join(", "));
                warnings.push(format!("VOUT warning: {}", desc.join(", ")));
            }
        }

        // Check for output current faults (critical)
        if status_flags.contains(pmbus::StatusWord::IOUT) {
            let iout_status = self.read_byte(PmbusCommand::StatusIout).await?;
            let desc = self.decode_status_iout(iout_status);

            // Overcurrent fault is critical - can damage hardware
            let iout_flags = pmbus::StatusIout::from_bits_truncate(iout_status);
            if iout_flags.contains(pmbus::StatusIout::IOUT_OC_FAULT) {
                error!(
                    "CRITICAL: IOUT overcurrent fault detected: 0x{:02X} ({})",
                    iout_status,
                    desc.join(", ")
                );
                critical_faults.push(format!("IOUT overcurrent: {}", desc.join(", ")));
            } else {
                warn!("IOUT warning: 0x{:02X} ({})", iout_status, desc.join(", "));
                warnings.push(format!("IOUT warning: {}", desc.join(", ")));
            }
        }

        // Check for input voltage faults (critical if unit is off)
        if status_flags.contains(pmbus::StatusWord::INPUT) {
            let input_status = self.read_byte(PmbusCommand::StatusInput).await?;
            let desc = self.decode_status_input(input_status);

            // Unit off due to low input or UV/OV faults are critical
            let input_flags = pmbus::StatusInput::from_bits_truncate(input_status);
            if input_flags.intersects(
                pmbus::StatusInput::UNIT_OFF_VIN_LOW
                    | pmbus::StatusInput::VIN_UV_FAULT
                    | pmbus::StatusInput::VIN_OV_FAULT,
            ) {
                error!(
                    "CRITICAL: INPUT fault detected: 0x{:02X} ({})",
                    input_status,
                    desc.join(", ")
                );
                critical_faults.push(format!("INPUT fault: {}", desc.join(", ")));
            } else {
                warn!(
                    "INPUT warning: 0x{:02X} ({})",
                    input_status,
                    desc.join(", ")
                );
                warnings.push(format!("INPUT warning: {}", desc.join(", ")));
            }
        }

        // Check for temperature faults (critical)
        if status_flags.contains(pmbus::StatusWord::TEMP) {
            let temp_status = self.read_byte(PmbusCommand::StatusTemperature).await?;
            let desc = self.decode_status_temp(temp_status);

            // Overtemperature fault is critical
            let temp_flags = pmbus::StatusTemperature::from_bits_truncate(temp_status);
            if temp_flags.contains(pmbus::StatusTemperature::OT_FAULT) {
                error!(
                    "CRITICAL: Overtemperature fault detected: 0x{:02X} ({})",
                    temp_status,
                    desc.join(", ")
                );
                critical_faults.push(format!("Overtemperature: {}", desc.join(", ")));
            } else {
                warn!(
                    "TEMPERATURE warning: 0x{:02X} ({})",
                    temp_status,
                    desc.join(", ")
                );
                warnings.push(format!("TEMP warning: {}", desc.join(", ")));
            }
        }

        // Check for communication/memory/logic faults (treat as critical)
        if status_flags.contains(pmbus::StatusWord::CML) {
            let cml_status = self.read_byte(PmbusCommand::StatusCml).await?;
            let desc = self.decode_status_cml(cml_status);
            error!(
                "CRITICAL: CML fault detected: 0x{:02X} ({})",
                cml_status,
                desc.join(", ")
            );
            critical_faults.push(format!("CML fault: {}", desc.join(", ")));
        }

        // The chip sets OFF whenever the output is off, commanded off
        // included, so OFF is a fault only while OPERATION is on.
        if status_flags.contains(pmbus::StatusWord::OFF) && self.output_enabled().await? {
            error!(
                "CRITICAL: Power controller is OFF - Reading all status registers for diagnostics"
            );

            // Read ALL status registers to understand why it shut off
            error!("STATUS_WORD: 0x{:04X}", status);

            // Always read these status bytes when OFF to understand the fault
            if let Ok(vout_status) = self.read_byte(PmbusCommand::StatusVout).await {
                let desc = self.decode_status_vout(vout_status);
                error!("  STATUS_VOUT: 0x{:02X} ({})", vout_status, desc.join(", "));
            }

            if let Ok(iout_status) = self.read_byte(PmbusCommand::StatusIout).await {
                let desc = self.decode_status_iout(iout_status);
                error!("  STATUS_IOUT: 0x{:02X} ({})", iout_status, desc.join(", "));
            }

            if let Ok(input_status) = self.read_byte(PmbusCommand::StatusInput).await {
                let desc = self.decode_status_input(input_status);
                error!(
                    "  STATUS_INPUT: 0x{:02X} ({})",
                    input_status,
                    desc.join(", ")
                );
            }

            if let Ok(temp_status) = self.read_byte(PmbusCommand::StatusTemperature).await {
                let desc = self.decode_status_temp(temp_status);
                error!(
                    "  STATUS_TEMPERATURE: 0x{:02X} ({})",
                    temp_status,
                    desc.join(", ")
                );
            }

            if let Ok(cml_status) = self.read_byte(PmbusCommand::StatusCml).await {
                let desc = self.decode_status_cml(cml_status);
                error!("  STATUS_CML: 0x{:02X} ({})", cml_status, desc.join(", "));
            }

            // Also read current telemetry
            if let Ok(vout) = self.get_vout().await {
                error!("  Current VOUT: {:.3}V", vout.volts());
            }
            if let Ok(iout_ma) = self.get_iout().await {
                error!("  Current IOUT: {:.2}A", iout_ma as f32 / 1000.0);
            }
            if let Ok(vin) = self.get_vin().await {
                error!("  Current VIN: {:.2}V", vin.volts());
            }
            if let Ok(temp) = self.get_temperature().await {
                error!("  Current Temperature: {} degC", temp);
            }

            critical_faults.push("Power controller is OFF".to_string());
        }

        // Return error if any critical faults detected
        if !critical_faults.is_empty() {
            bail!(Tps546Error::FaultDetected(critical_faults.join("; ")));
        }

        Ok(())
    }

    /// Dump the complete TPS546 configuration for debugging
    pub async fn dump_configuration(&mut self) -> Result<()> {
        debug!("=== TPS546 Configuration Dump ===");

        // Voltage Configuration
        debug!("--- Voltage Configuration ---");

        // VIN settings
        let vin_on = self.read_word(PmbusCommand::VinOn).await?;
        debug!(
            "VIN_ON: {:.2}V (raw: 0x{:04X})",
            self.slinear11_to_float(vin_on),
            vin_on
        );

        let vin_off = self.read_word(PmbusCommand::VinOff).await?;
        debug!(
            "VIN_OFF: {:.2}V (raw: 0x{:04X})",
            self.slinear11_to_float(vin_off),
            vin_off
        );

        let vin_ov_fault = self.read_word(PmbusCommand::VinOvFaultLimit).await?;
        debug!(
            "VIN_OV_FAULT_LIMIT: {:.2}V (raw: 0x{:04X})",
            self.slinear11_to_float(vin_ov_fault),
            vin_ov_fault
        );

        let vin_uv_warn = self.read_word(PmbusCommand::VinUvWarnLimit).await?;
        debug!(
            "VIN_UV_WARN_LIMIT: {:.2}V (raw: 0x{:04X})",
            self.slinear11_to_float(vin_uv_warn),
            vin_uv_warn
        );

        let vin_ov_response = self.read_byte(PmbusCommand::VinOvFaultResponse).await?;
        let vin_ov_desc = self.decode_fault_response(vin_ov_response);
        debug!(
            "VIN_OV_FAULT_RESPONSE: 0x{:02X} ({})",
            vin_ov_response, vin_ov_desc
        );

        // VOUT settings
        let vout_max = self.read_word(PmbusCommand::VoutMax).await?;
        debug!(
            "VOUT_MAX: {:.2}V (raw: 0x{:04X})",
            self.decode_voltage(vout_max).await?,
            vout_max
        );

        let vout_command = self.read_word(PmbusCommand::VoutCommand).await?;
        let vout_command_v = self.decode_voltage(vout_command).await?;

        let vout_ov_fault = self.read_word(PmbusCommand::VoutOvFaultLimit).await?;
        let vout_ov_fault_v = self.decode_voltage(vout_ov_fault).await?;
        debug!(
            "VOUT_OV_FAULT_LIMIT: {:.2}V (raw: 0x{:04X})",
            vout_ov_fault_v * vout_command_v,
            vout_ov_fault
        );

        let vout_ov_warn = self.read_word(PmbusCommand::VoutOvWarnLimit).await?;
        let vout_ov_warn_v = self.decode_voltage(vout_ov_warn).await?;
        debug!(
            "VOUT_OV_WARN_LIMIT: {:.2}V (raw: 0x{:04X})",
            vout_ov_warn_v * vout_command_v,
            vout_ov_warn
        );

        let vout_margin_high = self.read_word(PmbusCommand::VoutMarginHigh).await?;
        let vout_margin_high_v = self.decode_voltage(vout_margin_high).await?;
        debug!(
            "VOUT_MARGIN_HIGH: {:.2}V (raw: 0x{:04X})",
            vout_margin_high_v * vout_command_v,
            vout_margin_high
        );

        debug!(
            "VOUT_COMMAND: {:.2}V (raw: 0x{:04X})",
            vout_command_v, vout_command
        );

        let vout_margin_low = self.read_word(PmbusCommand::VoutMarginLow).await?;
        let vout_margin_low_v = self.decode_voltage(vout_margin_low).await?;
        debug!(
            "VOUT_MARGIN_LOW: {:.2}V (raw: 0x{:04X})",
            vout_margin_low_v * vout_command_v,
            vout_margin_low
        );

        let vout_uv_warn = self.read_word(PmbusCommand::VoutUvWarnLimit).await?;
        let vout_uv_warn_v = self.decode_voltage(vout_uv_warn).await?;
        debug!(
            "VOUT_UV_WARN_LIMIT: {:.2}V (raw: 0x{:04X})",
            vout_uv_warn_v * vout_command_v,
            vout_uv_warn
        );

        let vout_uv_fault = self.read_word(PmbusCommand::VoutUvFaultLimit).await?;
        let vout_uv_fault_v = self.decode_voltage(vout_uv_fault).await?;
        debug!(
            "VOUT_UV_FAULT_LIMIT: {:.2}V (raw: 0x{:04X})",
            vout_uv_fault_v * vout_command_v,
            vout_uv_fault
        );

        let vout_min = self.read_word(PmbusCommand::VoutMin).await?;
        debug!(
            "VOUT_MIN: {:.2}V (raw: 0x{:04X})",
            self.decode_voltage(vout_min).await?,
            vout_min
        );

        let transition_rate = self.read_word(PmbusCommand::VoutTransitionRate).await?;
        debug!(
            "VOUT_TRANSITION_RATE: {:.3}mV/us",
            self.slinear11_to_float(transition_rate)
        );

        // Current Configuration and Limits
        debug!("--- Current Configuration ---");

        let iout_oc_warn = self.read_word(PmbusCommand::IoutOcWarnLimit).await?;
        debug!(
            "IOUT_OC_WARN_LIMIT: {:.2}A (raw: 0x{:04X})",
            self.slinear11_to_float(iout_oc_warn),
            iout_oc_warn
        );

        let iout_oc_fault = self.read_word(PmbusCommand::IoutOcFaultLimit).await?;
        debug!(
            "IOUT_OC_FAULT_LIMIT: {:.2}A (raw: 0x{:04X})",
            self.slinear11_to_float(iout_oc_fault),
            iout_oc_fault
        );

        let iout_oc_response = self.read_byte(PmbusCommand::IoutOcFaultResponse).await?;
        let iout_oc_desc = self.decode_fault_response(iout_oc_response);
        debug!(
            "IOUT_OC_FAULT_RESPONSE: 0x{:02X} ({})",
            iout_oc_response, iout_oc_desc
        );

        // Temperature Configuration
        debug!("--- Temperature Configuration ---");

        let ot_warn = self.read_word(PmbusCommand::OtWarnLimit).await?;
        debug!(
            "OT_WARN_LIMIT: {} degC (raw: 0x{:04X})",
            self.slinear11_to_int(ot_warn),
            ot_warn
        );

        let ot_fault = self.read_word(PmbusCommand::OtFaultLimit).await?;
        debug!(
            "OT_FAULT_LIMIT: {} degC (raw: 0x{:04X})",
            self.slinear11_to_int(ot_fault),
            ot_fault
        );

        let ot_response = self.read_byte(PmbusCommand::OtFaultResponse).await?;
        let ot_desc = self.decode_fault_response(ot_response);
        debug!("OT_FAULT_RESPONSE: 0x{:02X} ({})", ot_response, ot_desc);

        // Current Readings
        debug!("--- Current Readings ---");

        let read_vin = self.read_word(PmbusCommand::ReadVin).await?;
        debug!("READ_VIN: {:.2}V", self.slinear11_to_float(read_vin));

        let read_vout = self.read_word(PmbusCommand::ReadVout).await?;
        debug!("READ_VOUT: {:.2}V", self.decode_voltage(read_vout).await?);

        let read_iout = self.read_word(PmbusCommand::ReadIout).await?;
        debug!("READ_IOUT: {:.2}A", self.slinear11_to_float(read_iout));

        let read_temp = self.read_word(PmbusCommand::ReadTemperature1).await?;
        debug!(
            "READ_TEMPERATURE_1: {} degC",
            self.slinear11_to_int(read_temp)
        );

        // Timing Configuration
        debug!("--- Timing Configuration ---");

        let ton_delay = self.read_word(PmbusCommand::TonDelay).await?;
        debug!("TON_DELAY: {}ms", self.slinear11_to_int(ton_delay));

        let ton_rise = self.read_word(PmbusCommand::TonRise).await?;
        debug!("TON_RISE: {}ms", self.slinear11_to_int(ton_rise));

        let ton_max_fault = self.read_word(PmbusCommand::TonMaxFaultLimit).await?;
        debug!(
            "TON_MAX_FAULT_LIMIT: {}ms",
            self.slinear11_to_int(ton_max_fault)
        );

        let ton_max_response = self.read_byte(PmbusCommand::TonMaxFaultResponse).await?;
        let ton_max_desc = self.decode_fault_response(ton_max_response);
        debug!(
            "TON_MAX_FAULT_RESPONSE: 0x{:02X} ({})",
            ton_max_response, ton_max_desc
        );

        let toff_delay = self.read_word(PmbusCommand::ToffDelay).await?;
        debug!("TOFF_DELAY: {}ms", self.slinear11_to_int(toff_delay));

        let toff_fall = self.read_word(PmbusCommand::ToffFall).await?;
        debug!("TOFF_FALL: {}ms", self.slinear11_to_int(toff_fall));

        // Operational Configuration
        debug!("--- Operational Configuration ---");

        let phase = self.read_byte(PmbusCommand::Phase).await?;
        let phase_desc = if phase == 0xFF {
            "all phases".to_string()
        } else {
            format!("phase {}", phase)
        };
        debug!("PHASE: 0x{:02X} ({})", phase, phase_desc);

        let stack_config = self.read_word(PmbusCommand::StackConfig).await?;
        debug!("STACK_CONFIG: 0x{:04X}", stack_config);

        let sync_config = self.read_byte(PmbusCommand::SyncConfig).await?;
        debug!("SYNC_CONFIG: 0x{:02X}", sync_config);

        let interleave = self.read_word(PmbusCommand::Interleave).await?;
        debug!("INTERLEAVE: 0x{:04X}", interleave);

        let capability = self.read_byte(PmbusCommand::Capability).await?;
        let mut cap_desc = Vec::new();
        if capability & 0x80 != 0 {
            cap_desc.push("PEC supported");
        }
        if capability & 0x40 != 0 {
            cap_desc.push("400kHz max");
        }
        if capability & 0x20 != 0 {
            cap_desc.push("Alert supported");
        }
        debug!(
            "CAPABILITY: 0x{:02X} ({})",
            capability,
            if cap_desc.is_empty() {
                "none".to_string()
            } else {
                cap_desc.join(", ")
            }
        );

        let op_val = self.read_byte(PmbusCommand::Operation).await?;
        let op_desc = match pmbus::Operation::try_from(op_val) {
            Ok(pmbus::Operation::OffImmediate) => "OFF (immediate)",
            Ok(pmbus::Operation::SoftOff) => "SOFT OFF",
            Ok(pmbus::Operation::On) => "ON",
            Ok(pmbus::Operation::OnMarginLow) => "ON (margin low)",
            Ok(pmbus::Operation::OnMarginHigh) => "ON (margin high)",
            Ok(pmbus::Operation::MarginLow) => "margin low",
            Ok(pmbus::Operation::MarginHigh) => "margin high",
            Err(_) => "unknown",
        };
        debug!("OPERATION: 0x{:02X} ({})", op_val, op_desc);

        let on_off_val = self.read_byte(PmbusCommand::OnOffConfig).await?;
        let on_off_flags = pmbus::OnOffConfig::from_bits_truncate(on_off_val);
        let mut on_off_desc = Vec::new();
        if on_off_flags.contains(pmbus::OnOffConfig::PU) {
            on_off_desc.push("PowerUp from CONTROL");
        }
        if on_off_flags.contains(pmbus::OnOffConfig::CMD) {
            on_off_desc.push("CMD enabled");
        }
        if on_off_flags.contains(pmbus::OnOffConfig::CP) {
            on_off_desc.push("CONTROL present");
        }
        if on_off_flags.contains(pmbus::OnOffConfig::POLARITY) {
            on_off_desc.push("Active high");
        }
        if on_off_flags.contains(pmbus::OnOffConfig::DELAY) {
            on_off_desc.push("Turn-off delay");
        }
        debug!(
            "ON_OFF_CONFIG: 0x{:02X} ({})",
            on_off_val,
            on_off_desc.join(", ")
        );

        // Compensation Configuration
        match self.read_block(PmbusCommand::CompensationConfig, 5).await {
            Ok(comp_config) => {
                debug!("COMPENSATION_CONFIG: {:02X?}", comp_config);
            }
            Err(e) => {
                debug!("Failed to read COMPENSATION_CONFIG: {}", e);
            }
        }

        // Status Information
        debug!("--- Status Information ---");

        let status_word = self.read_word(PmbusCommand::StatusWord).await?;
        let status_desc = self.decode_status_word(status_word);

        if status_desc.is_empty() {
            debug!("STATUS_WORD: 0x{:04X} (no flags set)", status_word);
        } else {
            debug!(
                "STATUS_WORD: 0x{:04X} ({})",
                status_word,
                status_desc.join(", ")
            );
        }

        // Read detailed status registers if main status indicates issues
        let status_flags = pmbus::StatusWord::from_bits_truncate(status_word);
        if status_flags.contains(pmbus::StatusWord::VOUT) {
            let vout_status = self.read_byte(PmbusCommand::StatusVout).await?;
            let desc = self.decode_status_vout(vout_status);
            debug!("STATUS_VOUT: 0x{:02X} ({})", vout_status, desc.join(", "));
        }

        if status_flags.contains(pmbus::StatusWord::IOUT) {
            let iout_status = self.read_byte(PmbusCommand::StatusIout).await?;
            let desc = self.decode_status_iout(iout_status);
            debug!("STATUS_IOUT: 0x{:02X} ({})", iout_status, desc.join(", "));
        }

        if status_flags.contains(pmbus::StatusWord::INPUT) {
            let input_status = self.read_byte(PmbusCommand::StatusInput).await?;
            let desc = self.decode_status_input(input_status);
            debug!("STATUS_INPUT: 0x{:02X} ({})", input_status, desc.join(", "));
        }

        if status_flags.contains(pmbus::StatusWord::TEMP) {
            let temp_status = self.read_byte(PmbusCommand::StatusTemperature).await?;
            let desc = self.decode_status_temp(temp_status);
            debug!(
                "STATUS_TEMPERATURE: 0x{:02X} ({})",
                temp_status,
                desc.join(", ")
            );
        }

        if status_flags.contains(pmbus::StatusWord::CML) {
            let cml_status = self.read_byte(PmbusCommand::StatusCml).await?;
            let desc = self.decode_status_cml(cml_status);
            debug!("STATUS_CML: 0x{:02X} ({})", cml_status, desc.join(", "));
        }

        debug!("=== End Configuration Dump ===");
        Ok(())
    }

    // Helper methods for decoding status registers

    fn decode_status_word(&self, status: u16) -> Vec<&'static str> {
        StatusDecoder::decode_status_word(status)
    }

    fn decode_status_vout(&self, status: u8) -> Vec<&'static str> {
        StatusDecoder::decode_status_vout(status)
    }

    fn decode_status_iout(&self, status: u8) -> Vec<&'static str> {
        StatusDecoder::decode_status_iout(status)
    }

    fn decode_status_input(&self, status: u8) -> Vec<&'static str> {
        StatusDecoder::decode_status_input(status)
    }

    fn decode_status_temp(&self, status: u8) -> Vec<&'static str> {
        StatusDecoder::decode_status_temp(status)
    }

    fn decode_status_cml(&self, status: u8) -> Vec<&'static str> {
        StatusDecoder::decode_status_cml(status)
    }

    fn decode_fault_response(&self, response: u8) -> String {
        StatusDecoder::decode_fault_response(response)
    }

    // Helper methods for I2C operations

    async fn read_byte(&mut self, command: PmbusCommand) -> Result<u8> {
        let mut data = [0u8; 1];
        self.i2c
            .write_read(self.address, &[command.as_u8()], &mut data)
            .await?;
        Ok(data[0])
    }

    async fn write_byte(&mut self, command: PmbusCommand, data: u8) -> Result<()> {
        self.i2c
            .write(self.address, &[command.as_u8(), data])
            .await?;
        Ok(())
    }

    async fn read_word(&mut self, command: PmbusCommand) -> Result<u16> {
        let mut data = [0u8; 2];
        self.i2c
            .write_read(self.address, &[command.as_u8()], &mut data)
            .await?;
        Ok(u16::from_le_bytes(data))
    }

    async fn write_word(&mut self, command: PmbusCommand, data: u16) -> Result<()> {
        let bytes = data.to_le_bytes();
        self.i2c
            .write(self.address, &[command.as_u8(), bytes[0], bytes[1]])
            .await?;
        Ok(())
    }

    async fn write_block(&mut self, command: PmbusCommand, data: &[u8]) -> Result<()> {
        // PMBus block write: command, byte count, then the bytes
        let mut buffer = Vec::with_capacity(2 + data.len());
        buffer.push(command.as_u8());
        buffer.push(data.len() as u8);
        buffer.extend_from_slice(data);
        self.i2c.write(self.address, &buffer).await?;
        Ok(())
    }

    async fn read_block(&mut self, command: PmbusCommand, length: usize) -> Result<Vec<u8>> {
        // PMBus block read: first byte is length, then data
        let mut buffer = vec![0u8; length + 1];
        self.i2c
            .write_read(self.address, &[command.as_u8()], &mut buffer)
            .await?;

        // First byte is the length; verify it matches expected value
        let reported_length = buffer[0] as usize;
        if reported_length != length {
            warn!(
                "Block read length mismatch: expected {}, got {}",
                length, reported_length
            );
        }

        // Return just the data portion (skip length byte)
        Ok(buffer[1..=length].to_vec())
    }

    // Helper functions to use PMBus format converters

    fn slinear11_to_float(&self, value: u16) -> f32 {
        linear11::to_float(value)
    }

    fn slinear11_to_int(&self, value: u16) -> i32 {
        linear11::to_float(value) as i32
    }

    fn float_to_slinear11(&self, value: f32) -> Result<u16> {
        Ok(linear11::from_float(value)?)
    }

    fn int_to_slinear11(&self, value: i32) -> Result<u16> {
        Ok(linear11::from_float(value as f32)?)
    }

    /// Get VOUT_MODE with caching to avoid redundant I2C reads
    async fn get_vout_mode(&mut self) -> Result<u8> {
        if let Some(cached) = self.cached_vout_mode {
            Ok(cached)
        } else {
            let vout_mode = self.read_byte(PmbusCommand::VoutMode).await?;
            self.cached_vout_mode = Some(vout_mode);
            debug!("Cached VOUT_MODE: 0x{:02x}", vout_mode);
            Ok(vout_mode)
        }
    }

    /// Convert f32 to Linear16 format using cached VOUT_MODE
    async fn encode_voltage(&mut self, volts: f32) -> Result<u16> {
        let vout_mode = VoutMode::new(self.get_vout_mode().await?);
        vout_mode
            .encode_linear16(volts)
            .map_err(|e| anyhow::anyhow!("Voltage encoding error: {}", e))
    }

    /// Convert Linear16 format to f32 using cached VOUT_MODE
    async fn decode_voltage(&mut self, value: u16) -> Result<f32> {
        let vout_mode = VoutMode::new(self.get_vout_mode().await?);
        Ok(vout_mode.decode_linear16(value))
    }
}

/// Quantizes a slew rate to sixteenths of a mV/us (1--255).
///
/// The chip gives `VOUT_TRANSITION_RATE` an exponent of -4 and
/// accepts mantissas 1--255. NaN falls back to the slowest rate
/// (1/16 mV/us).
fn transition_rate_sixteenths(mv_per_us: f32) -> u16 {
    const MANTISSA_MAX: f32 = 255.0;
    if mv_per_us.is_nan() {
        return 1;
    }
    (mv_per_us * 16.0).round().clamp(1.0, MANTISSA_MAX) as u16
}

/// Encodes a transition rate in mV/us for VOUT_TRANSITION_RATE.
///
/// The chip gives this register an exponent of -4, so the rate is
/// written in sixteenths under that exponent and not under whichever
/// exponent fits the value best. The chip accepts 1--255 sixteenths
/// and flags a value outside that range as invalid data.
fn transition_rate_word(mv_per_us: f32) -> u16 {
    const EXPONENT_MINUS_4: u16 = 0b11100 << 11;
    EXPONENT_MINUS_4 | transition_rate_sixteenths(mv_per_us)
}

/// Regulator driver over a shared TPS546.
///
/// The board's monitor shares the chip. It reads the telemetry, and
/// on a board whose input supply may be off at start it configures
/// the chip late. The driver is not ready until the chip is
/// configured.
pub struct Tps546Regulator<I2C: I2c> {
    tps546: Arc<Mutex<Tps546<I2C>>>,
}

impl<I2C: I2c> Tps546Regulator<I2C> {
    pub fn new(tps546: Arc<Mutex<Tps546<I2C>>>) -> Self {
        Self { tps546 }
    }
}

#[async_trait]
impl<I2C: I2c + Send> Driver for Tps546Regulator<I2C> {
    async fn set_voltage(&mut self, voltage: Voltage) -> Result<(), DriverError> {
        let mut tps546 = self.tps546.lock().await;
        if !tps546.is_configured() {
            return Err(DriverError::NotReady);
        }
        Ok(tps546.set_vout_target(voltage).await?)
    }

    async fn enable(&mut self) -> Result<(), DriverError> {
        let mut tps546 = self.tps546.lock().await;
        if !tps546.is_configured() {
            return Err(DriverError::NotReady);
        }
        Ok(tps546.enable_output().await?)
    }

    async fn disable(&mut self) -> Result<(), DriverError> {
        let mut tps546 = self.tps546.lock().await;
        // The turn-off goes out even before the chip is configured.
        // A chip whose configuration failed part-way may still have
        // its output on, and an emergency stop must reach it.
        // Only I2C transport failures map to NotReady when
        // unconfigured. Chip-level rejections such as
        // OperationNotAccepted remain Failed so the regulator does
        // not trust stale state.
        match tps546.disable_output().await {
            Err(err) if !tps546.is_configured() && err.downcast_ref::<HwError>().is_some() => {
                Err(DriverError::NotReady)
            }
            result => result.map_err(DriverError::Failed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hw_trait::{HwError, Result as HwResult};
    use crate::regulator::{self, Regulator};
    use std::collections::HashMap;
    use std::time::Duration;

    /// Mock I2C bus backed by a table of PMBus registers.
    ///
    /// Reads of registers not in the table fail. Each register
    /// read, each write transaction, and each addressed device is
    /// recorded.
    struct RegisterTable {
        registers: HashMap<u8, Vec<u8>>,
        reads: Vec<u8>,
        writes: Vec<Vec<u8>>,
        addresses: Vec<u8>,
    }

    impl RegisterTable {
        fn new(registers: &[(PmbusCommand, &[u8])]) -> Self {
            Self {
                registers: registers
                    .iter()
                    .map(|(cmd, bytes)| (cmd.as_u8(), bytes.to_vec()))
                    .collect(),
                reads: Vec::new(),
                writes: Vec::new(),
                addresses: Vec::new(),
            }
        }

        /// Returns the write transactions that began with `command`.
        fn writes_of(&self, command: PmbusCommand) -> Vec<&[u8]> {
            self.writes
                .iter()
                .filter(|bytes| bytes[0] == command.as_u8())
                .map(Vec::as_slice)
                .collect()
        }
    }

    #[async_trait]
    impl I2c for RegisterTable {
        async fn write(&mut self, addr: u8, data: &[u8]) -> HwResult<()> {
            self.addresses.push(addr);
            self.writes.push(data.to_vec());
            Ok(())
        }

        async fn read(&mut self, _addr: u8, _buffer: &mut [u8]) -> HwResult<()> {
            Err(HwError::NotSupported("plain read".into()))
        }

        async fn write_read(&mut self, addr: u8, write: &[u8], read: &mut [u8]) -> HwResult<()> {
            self.addresses.push(addr);
            let command = write[0];
            self.reads.push(command);
            let bytes = self
                .registers
                .get(&command)
                .ok_or_else(|| HwError::Other(format!("no register 0x{command:02x}")))?;
            read.copy_from_slice(&bytes[..read.len()]);
            Ok(())
        }

        async fn set_frequency(&mut self, _hz: u32) -> HwResult<()> {
            Ok(())
        }
    }

    fn config() -> Tps546Config {
        Tps546Config {
            phase: 0x00,
            frequency_switch_khz: 650,
            vin_on: Voltage::from_volts(4.8),
            vin_off: Voltage::from_volts(4.5),
            vin_uv_warn_limit: None,
            vin_ov_fault_limit: Voltage::from_volts(6.5),
            vin_ov_fault_response: 0xB7,
            vout_scale_loop: 0.25,
            vout_min: Voltage::from_volts(1.0),
            vout_max: Voltage::from_volts(2.0),
            vout_command: Voltage::from_volts(1.15),
            vout_transition_rate: 1.0,
            vout_ov_fault_limit: Ratio::from_factor(1.25),
            vout_ov_warn_limit: Ratio::from_factor(1.16),
            vout_margin_high: Ratio::from_factor(1.10),
            vout_margin_low: Ratio::from_factor(0.90),
            vout_uv_warn_limit: Ratio::from_factor(0.90),
            vout_uv_fault_limit: Ratio::from_factor(0.75),
            vout_ov_fault_response: None,
            vout_uv_fault_response: None,
            iout_oc_warn_limit: 25.0,
            iout_oc_fault_limit: 30.0,
            iout_oc_fault_response: 0xC0,
            ot_warn_limit: 105,
            ot_fault_limit: 145,
            ot_fault_response: 0xB7,
            ton_delay: 0,
            ton_rise: 3,
            ton_max_fault_limit: 0,
            ton_max_fault_response: 0x3B,
            toff_delay: 0,
            toff_fall: 0,
            pin_detect_override: 0xFFFF,
            obey_control_pin: false,
            power_stage: None,
        }
    }

    /// Returns the registers `init` reads.
    ///
    /// Includes a TPS546D24S device ID, a relative VOUT_MODE with
    /// exponent -9 (`0x97`), and a clean STATUS_WORD.
    fn init_table() -> RegisterTable {
        RegisterTable::new(&[
            (
                PmbusCommand::IcDeviceId,
                &[6, 0x54, 0x49, 0x54, 0x6D, 0x24, 0x62],
            ),
            (PmbusCommand::VoutMode, &[0x97]),
            (PmbusCommand::StatusWord, &[0x00, 0x00]),
        ])
    }

    #[tokio::test]
    async fn init_writes_the_power_stage_tuning_as_blocks() {
        let config = Tps546Config {
            power_stage: Some(PowerStageTuning {
                compensation: [0x13, 0x20, 0xC6, 0x19, 0xC6],
                power_stage: 0x70,
                telemetry: [0x03, 0x03, 0x03, 0x03, 0x03, 0x00],
                iout_cal_gain: 0xC880,
                iout_cal_offset: 0xE000,
            }),
            ..config()
        };
        let mut tps = Tps546::new(init_table(), config);

        tps.init().await.expect("init against the mock");

        let i2c = &tps.i2c;
        assert_eq!(
            i2c.writes_of(PmbusCommand::CompensationConfig),
            vec![&[0xB1, 5, 0x13, 0x20, 0xC6, 0x19, 0xC6][..]]
        );
        assert_eq!(
            i2c.writes_of(PmbusCommand::PowerStageConfig),
            vec![&[0xB5, 1, 0x70][..]]
        );
        assert_eq!(
            i2c.writes_of(PmbusCommand::TelemetryConfig),
            vec![&[0xD0, 6, 0x03, 0x03, 0x03, 0x03, 0x03, 0x00][..]]
        );
        assert_eq!(
            i2c.writes_of(PmbusCommand::IoutCalGain),
            vec![&[0x38, 0x80, 0xC8][..]]
        );
        assert_eq!(
            i2c.writes_of(PmbusCommand::IoutCalOffset),
            vec![&[0x39, 0x00, 0xE0][..]]
        );
    }

    /// Returns telemetry registers with the given status registers.
    ///
    /// Simulates a 12 V input and a 1.25 V output at 10 A.
    fn telemetry_table(status: &[(PmbusCommand, &[u8])]) -> RegisterTable {
        let mut registers: Vec<(PmbusCommand, &[u8])> = vec![
            (PmbusCommand::VoutMode, &[0x97]),
            // SLINEAR11 96 * 2^-3
            (PmbusCommand::ReadVin, &[0x60, 0xE8]),
            // ULINEAR16 640 * 2^-9
            (PmbusCommand::ReadVout, &[0x80, 0x02]),
            // SLINEAR11 40 * 2^-2
            (PmbusCommand::ReadIout, &[0x28, 0xF0]),
        ];
        registers.extend_from_slice(status);
        RegisterTable::new(&registers)
    }

    #[tokio::test]
    async fn telemetry_gives_each_reading_and_none_for_a_read_that_fails() {
        let clean = [(PmbusCommand::StatusWord, &[0x00, 0x00][..])];
        let mut tps = Tps546::new(telemetry_table(&clean), config());

        let telemetry = tps.read_telemetry().await;

        assert_eq!(telemetry.status, TelemetryStatus::Ok);
        assert_eq!(
            telemetry.readings,
            RegulatorReadings {
                input_voltage: Some(Voltage::from_volts(12.0)),
                voltage: Some(Voltage::from_volts(1.25)),
                current: Some(Current::from_ma(10_000)),
                power: Some(Power::from_mw(12_500)),
                temperature: None,
            }
        );
        assert!(tps.i2c.writes_of(PmbusCommand::ClearFaults).is_empty());
    }

    #[tokio::test]
    async fn telemetry_clears_a_fault_it_finds() {
        let faulted = [
            (PmbusCommand::StatusWord, &[0x00, 0x80][..]),
            (PmbusCommand::StatusVout, &[0x80][..]),
        ];
        let mut tps = Tps546::new(telemetry_table(&faulted), config());

        let telemetry = tps.read_telemetry().await;

        assert!(
            matches!(telemetry.status, TelemetryStatus::Fault(_)),
            "{:?}",
            telemetry.status
        );
        assert_eq!(tps.i2c.writes_of(PmbusCommand::ClearFaults).len(), 1);
        assert_eq!(telemetry.readings.voltage, Some(Voltage::from_volts(1.25)));
    }

    #[tokio::test]
    async fn init_marks_the_regulator_configured() {
        let mut tps = Tps546::new(init_table(), config());
        tps.init().await.expect("init against the mock");
        assert!(tps.is_configured());
    }

    #[tokio::test]
    async fn init_leaves_the_power_stage_alone_without_tuning() {
        let mut tps = Tps546::new(init_table(), config());

        tps.init().await.expect("init against the mock");

        for command in [
            PmbusCommand::CompensationConfig,
            PmbusCommand::PowerStageConfig,
            PmbusCommand::TelemetryConfig,
            PmbusCommand::IoutCalGain,
            PmbusCommand::IoutCalOffset,
            PmbusCommand::VoutOvFaultResponse,
            PmbusCommand::VoutUvFaultResponse,
        ] {
            assert!(
                tps.i2c.writes_of(command).is_empty(),
                "{command:?} written without tuning"
            );
        }
    }

    #[tokio::test]
    async fn init_writes_the_ramp_rate() {
        let config = Tps546Config {
            vout_transition_rate: 0.5,
            ..config()
        };
        let mut tps = Tps546::new(init_table(), config);

        tps.init().await.expect("init against the mock");

        // 0.5 mV/us in sixteenths, under the exponent of -4.
        assert_eq!(
            tps.i2c.writes_of(PmbusCommand::VoutTransitionRate),
            vec![&[0x27, 0x08, 0xE0][..]]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_regulator_waits_for_the_ramp_and_the_turn_on_the_chip_is_given() {
        let config = Tps546Config {
            vout_transition_rate: 0.5,
            ton_delay: 2,
            ton_rise: 3,
            ..config()
        };
        let table = init_table_with_operation(pmbus::Operation::On);
        let tps = Arc::new(Mutex::new(Tps546::new(table, config.clone())));
        configure(&tps).await;
        let driver = Tps546Regulator::new(tps);
        let regulator = Regulator::new(Box::new(driver), config.constraints());
        let mut consumer = regulator.consumer("test");

        let start = tokio::time::Instant::now();
        consumer.enable().await.unwrap();
        let turned_on = start.elapsed();
        let start = tokio::time::Instant::now();
        consumer
            .set_voltage(Voltage::from_volts(2.0)..=Voltage::from_volts(2.0))
            .await
            .unwrap();
        let moved = start.elapsed();

        assert_eq!(turned_on, Duration::from_millis(5));
        // 1 V at 0.5 mV/us
        assert_eq!(moved, Duration::from_millis(2));
        assert_eq!(
            regulator.constraints().voltage,
            config.vout_min..=config.vout_max
        );
    }

    #[test]
    fn a_transition_rate_is_written_in_sixteenths_within_the_chips_range() {
        // Exponent -4 in the top five bits, the mantissa below.
        assert_eq!(transition_rate_word(1.0), 0xE010);
        assert_eq!(transition_rate_word(0.0625), 0xE001);
        assert_eq!(transition_rate_word(15.9375), 0xE0FF);

        // Rates the chip does not offer go to the nearest end.
        assert_eq!(transition_rate_word(0.0), 0xE001);
        assert_eq!(transition_rate_word(64.0), 0xE0FF);
    }

    #[tokio::test]
    async fn the_control_pin_is_ignored_unless_the_board_asks() {
        let mut tps = Tps546::new(init_table(), config());
        tps.init().await.expect("init against the mock");

        let written = tps.i2c.writes_of(PmbusCommand::OnOffConfig);
        let flags = pmbus::OnOffConfig::from_bits_truncate(written[0][1]);
        assert!(!flags.contains(pmbus::OnOffConfig::CP));
        assert!(flags.contains(pmbus::OnOffConfig::CMD));
    }

    #[tokio::test]
    async fn a_board_can_make_the_output_obey_the_control_pin() {
        let config = Tps546Config {
            obey_control_pin: true,
            ..config()
        };
        let mut tps = Tps546::new(init_table(), config);
        tps.init().await.expect("init against the mock");

        let written = tps.i2c.writes_of(PmbusCommand::OnOffConfig);
        let flags = pmbus::OnOffConfig::from_bits_truncate(written[0][1]);
        assert!(flags.contains(pmbus::OnOffConfig::CP | pmbus::OnOffConfig::CMD));
    }

    /// STATUS_WORD with only POWER_GOOD# and OFF set, as the chip
    /// reports it while the output is commanded off and no fault is
    /// latched.
    const OFF_STATUS: [u8; 2] = [0x40, 0x08];

    #[tokio::test]
    async fn output_off_as_commanded_is_not_a_fault() {
        let table = RegisterTable::new(&[
            (PmbusCommand::StatusWord, &OFF_STATUS),
            (
                PmbusCommand::Operation,
                &[pmbus::Operation::OffImmediate.as_u8()],
            ),
        ]);
        let mut tps = Tps546::new(table, config());

        tps.check_status()
            .await
            .expect("commanded-off output is not a fault");

        // Reading only STATUS_WORD and OPERATION proves check_status
        // never reached the per-register diagnostic reads.
        assert_eq!(
            tps.i2c.reads,
            vec![
                PmbusCommand::StatusWord.as_u8(),
                PmbusCommand::Operation.as_u8()
            ]
        );
    }

    #[tokio::test]
    async fn output_off_while_commanded_on_is_a_fault() {
        let table = RegisterTable::new(&[
            (PmbusCommand::StatusWord, &OFF_STATUS),
            (PmbusCommand::Operation, &[pmbus::Operation::On.as_u8()]),
        ]);
        let mut tps = Tps546::new(table, config());

        let err = tps
            .check_status()
            .await
            .expect_err("commanded-on output that is off");

        assert!(err.to_string().contains("Power controller is OFF"), "{err}");
    }

    type SharedTps546 = Arc<Mutex<Tps546<RegisterTable>>>;

    /// Returns an unconfigured driver and its shared chip.
    fn driver_over(table: RegisterTable) -> (Tps546Regulator<RegisterTable>, SharedTps546) {
        let tps = Arc::new(Mutex::new(Tps546::new(table, config())));
        (Tps546Regulator::new(tps.clone()), tps)
    }

    /// Configures the chip under a driver, as a board does.
    async fn configure(tps: &SharedTps546) {
        let mut chip = tps.lock().await;
        chip.init().await.expect("init against the mock");
    }

    /// Returns `init_table` with `OPERATION` set to `operation`.
    fn init_table_with_operation(operation: pmbus::Operation) -> RegisterTable {
        let mut table = init_table();
        table
            .registers
            .insert(PmbusCommand::Operation.as_u8(), vec![operation.as_u8()]);
        table
    }

    #[tokio::test]
    async fn the_driver_is_not_ready_before_configuration() {
        let (mut driver, tps) = driver_over(init_table());

        let set = driver.set_voltage(Voltage::from_volts(1.1)).await;
        let enabled = driver.enable().await;

        assert!(matches!(set, Err(DriverError::NotReady)), "{set:?}");
        assert!(matches!(enabled, Err(DriverError::NotReady)), "{enabled:?}");
        assert!(tps.lock().await.i2c.writes.is_empty());
    }

    #[tokio::test]
    async fn the_driver_reports_a_write_the_chip_did_not_take_as_failed() {
        let (mut driver, tps) = driver_over(init_table());
        configure(&tps).await;

        // 2.5 V is above the chip's VOUT_MAX, and the mock has no
        // OPERATION to read back.
        let set = driver.set_voltage(Voltage::from_volts(2.5)).await;
        let enabled = driver.enable().await;

        assert!(matches!(set, Err(DriverError::Failed(_))), "{set:?}");
        assert!(
            matches!(enabled, Err(DriverError::Failed(_))),
            "{enabled:?}"
        );
    }

    #[tokio::test]
    async fn the_driver_turns_off_a_chip_that_is_not_configured() {
        let off = pmbus::Operation::OffImmediate;
        let (mut driver, tps) = driver_over(init_table_with_operation(off));

        driver.disable().await.expect("the chip took the write");

        let chip = tps.lock().await;
        assert!(!chip.is_configured());
        assert_eq!(
            chip.i2c.writes_of(PmbusCommand::Operation),
            vec![&[PmbusCommand::Operation.as_u8(), off.as_u8()][..]]
        );
    }

    #[tokio::test]
    async fn a_failed_turn_off_is_not_ready_only_before_configuration() {
        // The mock has no OPERATION to read back, so the turn-off
        // fails, as it does on a chip without its input supply.
        let (mut driver, tps) = driver_over(init_table());

        let before = driver.disable().await;
        configure(&tps).await;
        let after = driver.disable().await;

        assert!(matches!(before, Err(DriverError::NotReady)), "{before:?}");
        assert!(matches!(after, Err(DriverError::Failed(_))), "{after:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_made_before_configuration_reaches_the_chip_after_it() {
        let on = pmbus::Operation::On;
        let (driver, tps) = driver_over(init_table_with_operation(on));
        let constraints = Constraints {
            voltage: Voltage::from_volts(1.0)..=Voltage::from_volts(1.3),
            ramp_rate: RampRate::INSTANT,
            turn_on_time: Duration::ZERO,
        };
        let regulator = Regulator::new(Box::new(driver), constraints);
        let mut consumer = regulator.consumer("test");

        // The regulator records the request and leaves the output
        // off, as on a board whose input supply is still off.
        let wanted = Voltage::from_volts(1.2);
        consumer
            .set_voltage(wanted..=Voltage::from_volts(1.3))
            .await
            .expect("the request is recorded");
        let early = consumer.enable().await;
        assert!(
            matches!(early, Err(regulator::Error::Driver(DriverError::NotReady))),
            "{early:?}"
        );
        assert!(tps.lock().await.i2c.writes.is_empty());

        configure(&tps).await;
        let configured = tps.lock().await.i2c.writes.len();
        consumer.enable().await.expect("the chip is configured");

        let mut chip = tps.lock().await;
        let set_point = chip.encode_voltage(wanted.volts()).await.unwrap();
        let [low, high] = set_point.to_le_bytes();
        assert_eq!(
            chip.i2c.writes[configured..],
            [
                vec![PmbusCommand::VoutCommand.as_u8(), low, high],
                vec![PmbusCommand::Operation.as_u8(), on.as_u8()],
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_sync_after_configuration_writes_the_set_point_recorded_before_it() {
        let (driver, tps) = driver_over(init_table());
        let constraints = Constraints {
            voltage: Voltage::from_volts(1.0)..=Voltage::from_volts(1.3),
            ramp_rate: RampRate::INSTANT,
            turn_on_time: Duration::ZERO,
        };
        let regulator = Regulator::new(Box::new(driver), constraints);
        let mut client = regulator.consumer("client");

        // A client's bounds, set while the input supply is off
        let floor = Voltage::from_volts(1.2);
        client
            .set_voltage(floor..=Voltage::from_volts(1.3))
            .await
            .expect("the request is recorded");
        let early = regulator.sync().await;
        assert!(
            matches!(early, Err(regulator::Error::Driver(DriverError::NotReady))),
            "{early:?}"
        );

        configure(&tps).await;
        let configured = tps.lock().await.i2c.writes.len();
        regulator.sync().await.expect("the chip is configured");

        // The set point alone. The output stays as it is.
        let mut chip = tps.lock().await;
        let set_point = chip.encode_voltage(floor.volts()).await.unwrap();
        let [low, high] = set_point.to_le_bytes();
        assert_eq!(
            chip.i2c.writes[configured..],
            [vec![PmbusCommand::VoutCommand.as_u8(), low, high]]
        );
    }

    #[tokio::test]
    async fn failed_reinit_clears_configured_and_caches_vout_mode_on_success() {
        let mut tps = Tps546::new(init_table(), config());
        tps.init().await.expect("initial init");
        assert!(tps.is_configured());
        assert_eq!(tps.cached_vout_mode, Some(0x97));
        // init() reads VOUT_MODE once and caches it before
        // write_config().
        let vout_mode_reads = tps
            .i2c
            .reads
            .iter()
            .filter(|&&cmd| cmd == PmbusCommand::VoutMode.as_u8())
            .count();
        assert_eq!(vout_mode_reads, 1);

        // Simulate a failing re-init (missing STATUS_WORD readback).
        tps.i2c.registers.remove(&PmbusCommand::StatusWord.as_u8());
        assert!(tps.init().await.is_err());
        assert!(!tps.is_configured());
    }

    #[tokio::test]
    async fn mark_unconfigured_clears_state_and_returns_not_ready() {
        let (mut driver, tps) = driver_over(init_table());
        configure(&tps).await;
        assert!(tps.lock().await.is_configured());

        tps.lock().await.mark_unconfigured();
        {
            let chip = tps.lock().await;
            assert!(!chip.is_configured());
            assert_eq!(chip.cached_vout_mode, None);
        }

        assert!(matches!(
            driver.set_voltage(Voltage::from_volts(1.2)).await,
            Err(DriverError::NotReady)
        ));
    }

    #[tokio::test]
    async fn init_rejects_absolute_vout_mode() {
        let mut table = init_table();
        table
            .registers
            .insert(PmbusCommand::VoutMode.as_u8(), vec![0x17]);
        let mut tps = Tps546::new(table, config());

        let err = tps.init().await.expect_err("absolute mode must fail");
        assert!(
            matches!(
                err.downcast_ref::<Tps546Error>(),
                Some(Tps546Error::UnsupportedVoutMode(0x17))
            ),
            "{err:?}"
        );
        assert!(!tps.is_configured());
    }

    #[tokio::test]
    async fn write_config_writes_vout_max_and_min_before_vout_command() {
        let mut tps = Tps546::new(init_table(), config());
        tps.init().await.expect("init");

        let pos = |cmd: PmbusCommand| {
            tps.i2c
                .writes
                .iter()
                .position(|w| w[0] == cmd.as_u8())
                .expect("command written")
        };

        let max_pos = pos(PmbusCommand::VoutMax);
        let min_pos = pos(PmbusCommand::VoutMin);
        let cmd_pos = pos(PmbusCommand::VoutCommand);
        assert!(max_pos < cmd_pos, "VOUT_MAX must precede VOUT_COMMAND");
        assert!(min_pos < cmd_pos, "VOUT_MIN must precede VOUT_COMMAND");
    }

    #[test]
    fn constraints_quantizes_ramp_rate_and_clamps_turn_on_parts_independently() {
        let zero_rate = Tps546Config {
            vout_transition_rate: 0.0,
            ton_delay: -5,
            ton_rise: 4,
            ..config()
        };
        let c = zero_rate.constraints();
        // 0.0 clamps to 1/16 mV/us (62.5 uV/us) and rounds down to
        // 62 uV/us rather than becoming INSTANT.
        assert_eq!(c.ramp_rate, RampRate::from_uv_per_us(62));
        // Negative ton_delay does not shrink ton_rise.
        assert_eq!(c.turn_on_time, Duration::from_millis(4));

        let high_rate = Tps546Config {
            vout_transition_rate: 100.0,
            ton_delay: 2,
            ton_rise: -10,
            ..config()
        };
        let c_high = high_rate.constraints();
        // 100.0 clamps to 255/16 mV/us (15937.5 uV/us) and rounds
        // down to 15937 uV/us.
        assert_eq!(c_high.ramp_rate, RampRate::from_uv_per_us(15_937));
        assert_eq!(c_high.turn_on_time, Duration::from_millis(2));
    }

    #[test]
    fn ramp_rate_from_mv_per_us_keeps_positive_sub_uv_at_one_uv_per_us() {
        assert_eq!(
            RampRate::from_mv_per_us(0.0001),
            RampRate::from_uv_per_us(1)
        );
        assert_eq!(RampRate::from_mv_per_us(0.0), RampRate::INSTANT);
        assert_eq!(RampRate::from_mv_per_us(-1.0), RampRate::INSTANT);
    }

    #[tokio::test]
    async fn disable_preserves_operation_not_accepted_when_unconfigured() {
        // The chip answers on I2C, but OPERATION reads back ON after
        // commanding OFF.
        let (mut driver, _tps) = driver_over(init_table_with_operation(pmbus::Operation::On));

        let err = driver.disable().await;

        assert!(
            matches!(
                err,
                Err(DriverError::Failed(ref e))
                    if matches!(
                        e.downcast_ref::<Tps546Error>(),
                        Some(Tps546Error::OperationNotAccepted { .. })
                    )
            ),
            "expected Failed(OperationNotAccepted), got {err:?}"
        );
    }

    #[tokio::test]
    async fn telemetry_single_pass_restores_phase_and_aborts_on_transport_error() {
        let clean = [(PmbusCommand::StatusWord, &[0x00, 0x00][..])];
        let mut tps = Tps546::new(telemetry_table(&clean), config());

        let telemetry = tps.read_telemetry().await;
        assert_eq!(telemetry.status, TelemetryStatus::Ok);
        assert_eq!(telemetry.readings.power, Some(Power::from_mw(12_500)));

        // VOUT and IOUT are each read once, and power is computed
        // from them.
        let vout_reads = tps
            .i2c
            .reads
            .iter()
            .filter(|&&c| c == PmbusCommand::ReadVout.as_u8())
            .count();
        let iout_reads = tps
            .i2c
            .reads
            .iter()
            .filter(|&&c| c == PmbusCommand::ReadIout.as_u8())
            .count();
        assert_eq!(vout_reads, 1);
        assert_eq!(iout_reads, 1);

        // PHASE is set to 0xFF for ReadIout and restored to
        // config.phase (0x00).
        assert_eq!(
            tps.i2c.writes_of(PmbusCommand::Phase),
            vec![
                &[PmbusCommand::Phase.as_u8(), 0xFF][..],
                &[PmbusCommand::Phase.as_u8(), 0x00][..],
            ]
        );

        // An empty RegisterTable causes a transport error on
        // STATUS_WORD. The pass aborts immediately without
        // ClearFaults or further reads.
        let mut unreachable = Tps546::new(RegisterTable::new(&[]), config());
        let lost = unreachable.read_telemetry().await;
        assert_eq!(lost.status, TelemetryStatus::Unreachable);
        assert_eq!(lost.readings, RegulatorReadings::default());
        assert_eq!(
            unreachable.i2c.reads,
            vec![PmbusCommand::StatusWord.as_u8()]
        );
        assert!(unreachable.i2c.writes.is_empty());
    }

    #[tokio::test]
    async fn check_status_treats_ton_max_fault_as_critical() {
        let table = RegisterTable::new(&[
            (PmbusCommand::StatusWord, &[0x00, 0x80]),
            (
                PmbusCommand::StatusVout,
                &[pmbus::StatusVout::TON_MAX_FAULT.bits()],
            ),
        ]);
        let mut tps = Tps546::new(table, config());

        let err = tps
            .check_status()
            .await
            .expect_err("TON_MAX_FAULT must be critical");
        assert!(
            matches!(
                err.downcast_ref::<Tps546Error>(),
                Some(Tps546Error::FaultDetected(msg)) if msg.contains("failed to start")
            ),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn vin_uv_warn_limit_is_written_only_when_some() {
        let mut tps_none = Tps546::new(init_table(), config());
        tps_none.init().await.expect("init");
        assert!(
            tps_none
                .i2c
                .writes_of(PmbusCommand::VinUvWarnLimit)
                .is_empty()
        );

        let cfg_some = Tps546Config {
            vin_uv_warn_limit: Some(Voltage::from_volts(11.0)),
            ..config()
        };
        let mut tps_some = Tps546::new(init_table(), cfg_some);
        tps_some.init().await.expect("init");
        assert_eq!(
            tps_some.i2c.writes_of(PmbusCommand::VinUvWarnLimit).len(),
            1
        );
    }

    #[tokio::test]
    async fn with_address_targets_custom_i2c_address() {
        let mut tps = Tps546::with_address(init_table(), 0x25, config());
        tps.init().await.expect("init at custom address");
        assert!(!tps.i2c.addresses.is_empty());
        assert!(tps.i2c.addresses.iter().all(|&addr| addr == 0x25));
    }

    #[tokio::test]
    async fn dump_configuration_reads_live_vout_command_before_relative_limits() {
        let table = RegisterTable::new(&[
            (PmbusCommand::VoutMode, &[0x97]),
            (PmbusCommand::VinOn, &[0x00, 0x00]),
            (PmbusCommand::VinOff, &[0x00, 0x00]),
            (PmbusCommand::VinOvFaultLimit, &[0x00, 0x00]),
            (PmbusCommand::VinUvWarnLimit, &[0x00, 0x00]),
            (PmbusCommand::VinOvFaultResponse, &[0x00]),
            (PmbusCommand::VoutMax, &[0x00, 0x04]),
            (PmbusCommand::VoutCommand, &[0x80, 0x02]),
            (PmbusCommand::VoutOvFaultLimit, &[0x80, 0x02]),
            (PmbusCommand::VoutOvWarnLimit, &[0x52, 0x02]),
            (PmbusCommand::VoutMarginHigh, &[0x33, 0x02]),
            (PmbusCommand::VoutMarginLow, &[0xCD, 0x01]),
            (PmbusCommand::VoutUvWarnLimit, &[0xCD, 0x01]),
            (PmbusCommand::VoutUvFaultLimit, &[0x80, 0x01]),
            (PmbusCommand::VoutMin, &[0x00, 0x02]),
            (PmbusCommand::VoutTransitionRate, &[0x10, 0xE0]),
            (PmbusCommand::IoutOcWarnLimit, &[0x00, 0x00]),
            (PmbusCommand::IoutOcFaultLimit, &[0x00, 0x00]),
            (PmbusCommand::IoutOcFaultResponse, &[0x00]),
            (PmbusCommand::OtWarnLimit, &[0x00, 0x00]),
            (PmbusCommand::OtFaultLimit, &[0x00, 0x00]),
            (PmbusCommand::OtFaultResponse, &[0x00]),
            (PmbusCommand::ReadVin, &[0x00, 0x00]),
            (PmbusCommand::ReadVout, &[0x80, 0x02]),
            (PmbusCommand::ReadIout, &[0x00, 0x00]),
            (PmbusCommand::ReadTemperature1, &[0x00, 0x00]),
            (PmbusCommand::TonDelay, &[0x00, 0x00]),
            (PmbusCommand::TonRise, &[0x00, 0x00]),
            (PmbusCommand::TonMaxFaultLimit, &[0x00, 0x00]),
            (PmbusCommand::TonMaxFaultResponse, &[0x00]),
            (PmbusCommand::ToffDelay, &[0x00, 0x00]),
            (PmbusCommand::ToffFall, &[0x00, 0x00]),
            (PmbusCommand::Phase, &[0x00]),
            (PmbusCommand::StackConfig, &[0x00, 0x00]),
            (PmbusCommand::SyncConfig, &[0x00]),
            (PmbusCommand::Interleave, &[0x00, 0x00]),
            (PmbusCommand::Capability, &[0x00]),
            (PmbusCommand::Operation, &[0x00]),
            (PmbusCommand::OnOffConfig, &[0x00]),
            (PmbusCommand::StatusWord, &[0x00, 0x00]),
        ]);
        let mut tps = Tps546::new(table, config());

        tps.dump_configuration().await.expect("dump configuration");

        let vout_cmd_pos = tps
            .i2c
            .reads
            .iter()
            .position(|&c| c == PmbusCommand::VoutCommand.as_u8())
            .expect("VOUT_COMMAND read");
        let ov_fault_pos = tps
            .i2c
            .reads
            .iter()
            .position(|&c| c == PmbusCommand::VoutOvFaultLimit.as_u8())
            .expect("VOUT_OV_FAULT_LIMIT read");
        assert!(vout_cmd_pos < ov_fault_pos);
    }
}
