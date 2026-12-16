//! Per-chip-model configuration for the BM13xx family.
//!
//! `ChipConfig` carries the defaults that vary by chip model: identity,
//! frequency range, IO driver strength, and the PLL search parameters.
//! Factory functions [`bm1362`] and [`bm1370`] return the values for
//! each supported model, validated against serial captures of an
//! S19 J Pro (BM1362) and an S21 Pro and Bitaxe Gamma (BM1370).

use std::ops::RangeInclusive;

use super::register::{
    AnalogMux, ChipModel, CoreCommand, CoreRegister, HashCountingNumber, MiscControl, PllDivider,
    SoftResetControl,
};
use crate::types::{Frequency, HashRate, Voltage};

/// Per-chip-model configuration.
///
/// Build via [`bm1362`] or [`bm1370`] and adjust fields as needed for
/// a specific board:
///
/// ```
/// use mujina_miner::asic::bm13xx::chip_config::{self, ChipConfig};
/// use mujina_miner::types::Frequency;
///
/// // A board whose cooling limits the chip below its silicon maximum
/// let config = ChipConfig {
///     freq_range: Frequency::from_mhz(56.25)..=Frequency::from_mhz(490.0),
///     ..chip_config::bm1370()
/// };
/// ```
#[derive(Debug, Clone)]
pub struct ChipConfig {
    /// Chip model identity. Verified during enumeration.
    pub model: ChipModel,

    /// Frequencies supported on this chip. The lower bound is the
    /// chip's frequency out of reset, where the bring-up ramp
    /// starts.
    pub freq_range: RangeInclusive<Frequency>,

    /// Default hash frequency.
    pub default_freq: Frequency,

    /// Frequency increase per ramp write.
    pub ramp_step: Frequency,

    /// Hashing cores on the die.
    pub cores: u32,

    /// Width of each core's per-batch nonce counter, in bits.
    pub sweep_counter_bits: u32,

    /// Nameplate hashrate of one chip: a production machine's
    /// specified hashrate over its chip count, rounded.
    pub nameplate: HashRate,

    /// Core voltage one chip needs at each frequency, or `None` when
    /// unmeasured.
    ///
    /// A board's rail voltage is this voltage multiplied by the number
    /// of series domains.
    pub core_voltage: Option<VoltageCurve>,

    /// Maximum core voltage allowed per chip, or `None` when unknown.
    ///
    /// A board's rail voltage may not exceed this voltage multiplied by
    /// the number of series domains.
    pub core_voltage_limit: Option<Voltage>,

    /// Soft reset value written broadcast before configuration.
    pub soft_reset_defaults: SoftResetControl,

    /// Soft reset value that resets each chip's cores.
    pub core_reset: SoftResetControl,

    /// Misc control value with nonce reporting enabled.
    pub misc_control: MiscControl,

    /// Analog mux routing written during bring-up.
    pub analog_mux: AnalogMux,

    /// Clock-select core command; register and value vary by model.
    pub clock_select: CoreCommand,

    /// PLL search bounds for this chip model.
    pub pll_params: PllParams,
}

impl ChipConfig {
    /// Returns true if `model` matches this chip's model.
    pub fn verify_model(&self, model: ChipModel) -> bool {
        self.model == model
    }

    /// Returns the sweep deadline for `pll` on a chain of `chip_count` chips.
    ///
    /// A core's slice is the nonce space divided among the cores
    /// and the chips, each rounded up to a power of two, and no
    /// wider than the counter the core sweeps. A core advances one
    /// candidate per hash clock, the register counts two crystal
    /// periods at a time, and the hash clock is the crystal times
    /// `fb_div` over the other three dividers, so the slice in
    /// register units reduces to integer arithmetic. The sweep
    /// overruns its deadline by about 130 units, so a 200-unit guard
    /// comes off, keeping the sweep inside the slice.
    pub fn hash_counting_number(&self, pll: PllDivider, chip_count: usize) -> HashCountingNumber {
        const GUARD_UNITS: u64 = 200;
        let cores_up = u64::from(self.cores.next_power_of_two());
        let chips_up = (chip_count.max(1) as u64).next_power_of_two();
        let slice = (1u64 << 32) / cores_up / chips_up;
        let slice = slice.min(1u64 << self.sweep_counter_bits);
        let post_div1 = u64::from((pll.post_div >> 4) + 1);
        let post_div2 = u64::from((pll.post_div & 0x0f) + 1);
        let units =
            slice * u64::from(pll.ref_div) * post_div1 * post_div2 / (2 * u64::from(pll.fb_div));
        let units = units.saturating_sub(GUARD_UNITS).max(1);
        HashCountingNumber::from(units as u32)
    }

    /// Returns the share of full power the chip draws at `freq`.
    ///
    /// Dynamic power goes as the core voltage squared times the
    /// clock, and the voltage follows the curve, so power rises
    /// faster than the clock. Full power is the default frequency
    /// on the curve. A model without a curve runs at one voltage,
    /// where power is linear in the clock. Static power is ignored.
    ///
    /// `floor` is a core voltage the chip's supply will not go
    /// below, because something other than this chip's need keeps
    /// it up. The chip then runs at the floor wherever its curve
    /// asks for less, and draws more than on the curve alone. Under
    /// a floor above the curve at the default frequency, the chip
    /// passes full power below that frequency. A model without a
    /// curve has no voltage to compare, so its floor does not count.
    pub fn power_fraction_at(&self, freq: Frequency, floor: Option<Voltage>) -> f32 {
        let on_curve = |f: Frequency| match &self.core_voltage {
            Some(curve) => curve.voltage_at(f).volts(),
            None => 1.0,
        };
        let supplied = |f: Frequency| match (floor, &self.core_voltage) {
            (Some(floor), Some(_)) => on_curve(f).max(floor.volts()),
            _ => on_curve(f),
        };
        let power = |volts: f32, f: Frequency| volts * volts * f.mhz();
        power(supplied(freq), freq) / power(on_curve(self.default_freq), self.default_freq)
    }

    /// Returns the ramp-grid frequency whose modeled power is
    /// nearest `fraction` of full, or `None` for a fraction of zero
    /// or less, which means off.
    ///
    /// The grid runs from the reset frequency to the default
    /// frequency in ramp steps, so a small fraction floors at the
    /// reset frequency and 1.0 is the default frequency.
    ///
    /// `floor` is the voltage floor of
    /// [`power_fraction_at`](Self::power_fraction_at). The chip
    /// draws more under a floor, so the frequency for a fraction is
    /// then no higher than without one, and 1.0 may be below the
    /// default frequency.
    pub fn frequency_for_power_fraction(
        &self,
        fraction: f32,
        floor: Option<Voltage>,
    ) -> Option<Frequency> {
        if !fraction.is_finite() || fraction <= 0.0 {
            return None;
        }
        let fraction = fraction.min(1.0);
        let start = *self.freq_range.start();
        let full = self.default_freq;
        let mut best = start;
        let mut best_error = f32::MAX;
        let mut current = start;
        loop {
            let error = (self.power_fraction_at(current, floor) - fraction).abs();
            if error < best_error {
                best_error = error;
                best = current;
            }
            if current >= full {
                break;
            }
            let next = Frequency::from_hz(current.hz() + self.ramp_step.hz());
            current = if next > full { full } else { next };
        }
        Some(best)
    }

    /// Calculates the optimal PLL configuration for `freq`.
    ///
    /// Searches the space defined by `pll_params` for dividers that
    /// produce the target frequency with minimum error. Among
    /// equal-error configurations, prefers the one with the lowest VCO
    /// frequency to keep VCO within its optimal operating range.
    /// Returns `None` when `freq` lies outside the chip's frequency
    /// range or no divider configuration reaches it.
    pub fn calculate_pll(&self, freq: Frequency) -> Option<PllDivider> {
        if !self.freq_range.contains(&freq) {
            return None;
        }

        let target_mhz = freq.mhz();
        let params = &self.pll_params;

        let mut best_config = None;
        let mut min_error = f32::MAX;
        let mut best_vco = f32::MAX;

        for ref_div in [2u8, 1u8] {
            for post_div1 in (1..=7).rev() {
                for post_div2 in (1..=post_div1).rev() {
                    let fb_div_f =
                        (post_div1 * post_div2) as f32 * target_mhz * ref_div as f32 / CRYSTAL_MHZ;
                    if !fb_div_f.is_finite() || fb_div_f < 0.0 || fb_div_f > f32::from(u16::MAX) {
                        continue;
                    }
                    let fb_div = fb_div_f.round() as u16;

                    if fb_div < params.fb_div_min || fb_div > params.fb_div_max {
                        continue;
                    }

                    let actual_mhz = CRYSTAL_MHZ * fb_div as f32
                        / (ref_div as f32 * post_div1 as f32 * post_div2 as f32);
                    let error = (target_mhz - actual_mhz).abs();
                    let vco = CRYSTAL_MHZ * fb_div as f32 / ref_div as f32;

                    if vco < params.vco_min_mhz || vco > params.vco_max_mhz {
                        continue;
                    }

                    if error < 1.0 && (error < min_error || (error == min_error && vco < best_vco))
                    {
                        min_error = error;
                        best_vco = vco;
                        let post_div = ((post_div1 - 1) << 4) | (post_div2 - 1);
                        best_config = Some(PllDivider::new(fb_div, ref_div, post_div));
                    }
                }
            }
        }

        best_config
    }
}

/// BM1362 defaults (EmberOne00, S19 J Pro). The frequency range and
/// ramp step follow the S19 J Pro capture's ramp; the PLL bounds
/// follow the model's row in REFERENCE.md.
///
/// The limit on the chip's core voltage is not known yet, so a
/// board's own limit on its rail is the cap.
pub fn bm1362() -> ChipConfig {
    ChipConfig {
        model: ChipModel::BM1362,
        freq_range: Frequency::from_mhz(56.25)..=Frequency::from_mhz(525.0),
        default_freq: Frequency::from_mhz(525.0),
        ramp_step: Frequency::from_mhz(6.25),
        // S19j Pro: 104 TH/s over 378 chips
        nameplate: HashRate::from_gigahashes(275.0),
        // Measured on an EmberOne00, whose twelve chips in series
        // run on 3.075 V at the reset frequency and 3.84 V at 525 MHz
        core_voltage: Some(VoltageCurve {
            low: OperatingPoint {
                frequency: Frequency::from_mhz(56.25),
                voltage: Voltage::from_volts(0.25625),
            },
            high: OperatingPoint {
                frequency: Frequency::from_mhz(525.0),
                voltage: Voltage::from_volts(0.32),
            },
        }),
        core_voltage_limit: None,
        soft_reset_defaults: SoftResetControl::defaults(ChipModel::BM1362),
        core_reset: SoftResetControl::core_reset(ChipModel::BM1362),
        misc_control: MiscControl::reporting_enabled(ChipModel::BM1362),
        analog_mux: AnalogMux::bring_up(ChipModel::BM1362),
        cores: 65,
        // 18-bit counter below the chip address
        sweep_counter_bits: 18,
        // Register offset and value from the S19j Pro capture
        clock_select: CoreCommand::write_all(CoreRegister::ClockSelectBM1362, 0x40),
        pll_params: PllParams {
            fb_div_min: 0x10,
            fb_div_max: 0xfa,
            vco_min_mhz: 2000.0,
            vco_max_mhz: 3200.0,
        },
    }
}

/// BM1370 defaults (Bitaxe Gamma, S21 Pro). The frequency range and
/// ramp step follow the S21 Pro capture's ramp; the PLL bounds
/// follow the model's row in REFERENCE.md.
///
/// The 1.3 V core voltage limit comes from the Bitaxe board code,
/// which allows clients to request 1.0--1.3 V. esp-miner offers
/// 1.0--1.25 V for the chip. The chip's true hardware limit is unknown.
pub fn bm1370() -> ChipConfig {
    ChipConfig {
        model: ChipModel::BM1370,
        freq_range: Frequency::from_mhz(56.25)..=Frequency::from_mhz(600.0),
        default_freq: Frequency::from_mhz(525.0),
        ramp_step: Frequency::from_mhz(6.25),
        // S21 Pro: 234 TH/s over 195 chips
        nameplate: HashRate::from_terahashes(1.2),
        // esp-miner runs a Bitaxe Gamma at 1.15 V and 525 MHz and
        // offers 1.0 V as its lowest core voltage. The lower point
        // is that option at the reset frequency.
        core_voltage: Some(VoltageCurve {
            low: OperatingPoint {
                frequency: Frequency::from_mhz(56.25),
                voltage: Voltage::from_volts(1.0),
            },
            high: OperatingPoint {
                frequency: Frequency::from_mhz(525.0),
                voltage: Voltage::from_volts(1.15),
            },
        }),
        core_voltage_limit: Some(Voltage::from_volts(1.3)),
        soft_reset_defaults: SoftResetControl::defaults(ChipModel::BM1370),
        core_reset: SoftResetControl::core_reset(ChipModel::BM1370),
        misc_control: MiscControl::reporting_enabled(ChipModel::BM1370),
        analog_mux: AnalogMux::bring_up(ChipModel::BM1370),
        cores: 128,
        // 25-bit counter below the core id
        sweep_counter_bits: 25,
        // Register offset and value from the Bitaxe capture
        clock_select: CoreCommand::write_all(CoreRegister::ClockSelectBM1368, 0x00),
        pll_params: PllParams {
            fb_div_min: 0xa0,
            fb_div_max: 0xef,
            vco_min_mhz: 1600.0,
            vco_max_mhz: 3200.0,
        },
    }
}

/// The core voltage one chip needs at a frequency, as the line
/// through two measured operating points.
///
/// The chip needs more voltage as its clock rises, and the
/// relation is close to linear over the mining range. The line
/// extends past either point.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VoltageCurve {
    /// The lower point, at the reset frequency.
    pub low: OperatingPoint,
    /// The upper point, near the top of the mining range.
    pub high: OperatingPoint,
}

/// A frequency and the core voltage one chip runs on at it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OperatingPoint {
    pub frequency: Frequency,
    pub voltage: Voltage,
}

impl VoltageCurve {
    /// Returns the curve moved up by `offset` at all frequencies.
    ///
    /// A negative offset moves it down. A thread whose client
    /// offsets the voltage works from the shifted curve, for the
    /// voltage it asks for and for its power model alike. Full
    /// power is then the default frequency on the shifted curve.
    pub fn shifted(self, offset: Voltage) -> Self {
        let moved = |point: OperatingPoint| OperatingPoint {
            voltage: Voltage::from_uv(point.voltage.uv() + offset.uv()),
            ..point
        };
        Self {
            low: moved(self.low),
            high: moved(self.high),
        }
    }

    /// Returns the voltage one chip needs at `freq`.
    pub fn voltage_at(&self, freq: Frequency) -> Voltage {
        let volts_per_mhz = (self.high.voltage.volts() - self.low.voltage.volts())
            / (self.high.frequency.mhz() - self.low.frequency.mhz());
        let volts =
            self.low.voltage.volts() + volts_per_mhz * (freq.mhz() - self.low.frequency.mhz());
        Voltage::from_volts(volts)
    }
}

/// PLL search bounds for a BM13xx chip model.
///
/// fb_div and VCO bounds vary by model; the per-model table under
/// PLL_DIVIDER in REFERENCE.md gives each model's values and their
/// provenance. Other search parameters (ref_div range, postdiv
/// ordering) are shared across the family and hardcoded in the
/// search loop.
#[derive(Debug, Clone, Copy)]
pub struct PllParams {
    /// Minimum feedback divider considered during search.
    pub fb_div_min: u16,
    /// Maximum feedback divider considered during search.
    pub fb_div_max: u16,
    /// Minimum valid VCO frequency (MHz).
    pub vco_min_mhz: f32,
    /// Maximum valid VCO frequency (MHz).
    pub vco_max_mhz: f32,
}

/// Crystal oscillator frequency for BM13xx chips (25 MHz).
pub(super) const CRYSTAL_MHZ: f32 = 25.0;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asic::bm13xx::register::VcoSel;

    /// A captured ramp write: PLL enabled, VCO in the low range.
    const fn low(fb_div: u16, ref_div: u8, post_div: u8) -> PllDivider {
        PllDivider {
            locked: false,
            pll_en: true,
            bypass: false,
            vco_sel: VcoSel::Low,
            fb_div,
            ref_div,
            post_div,
        }
    }

    /// A captured ramp write: PLL enabled, VCO at or above 2400 MHz.
    const fn high(fb_div: u16, ref_div: u8, post_div: u8) -> PllDivider {
        PllDivider {
            vco_sel: VcoSel::High,
            ..low(fb_div, ref_div, post_div)
        }
    }

    #[test]
    fn voltage_curve_interpolates_between_its_points() {
        let curve = VoltageCurve {
            low: OperatingPoint {
                frequency: Frequency::from_mhz(100.0),
                voltage: Voltage::from_volts(0.2),
            },
            high: OperatingPoint {
                frequency: Frequency::from_mhz(500.0),
                voltage: Voltage::from_volts(0.3),
            },
        };

        assert_eq!(
            curve.voltage_at(Frequency::from_mhz(100.0)),
            Voltage::from_volts(0.2)
        );
        assert_eq!(
            curve.voltage_at(Frequency::from_mhz(500.0)),
            Voltage::from_volts(0.3)
        );
        assert_eq!(
            curve.voltage_at(Frequency::from_mhz(300.0)),
            Voltage::from_volts(0.25)
        );
        // The line extends past its upper point
        assert_eq!(
            curve.voltage_at(Frequency::from_mhz(700.0)),
            Voltage::from_volts(0.35)
        );
    }

    #[test]
    fn power_fraction_is_one_at_full_and_rises_with_the_clock() {
        let config = bm1362();
        assert_eq!(config.power_fraction_at(config.default_freq, None), 1.0);

        let mut last = 0.0;
        for mhz in [56.25, 100.0, 200.0, 350.0, 500.0, 525.0] {
            let fraction = config.power_fraction_at(Frequency::from_mhz(mhz), None);
            assert!(fraction > last, "{mhz} MHz");
            last = fraction;
        }
        // Voltage rises with the clock, so power rises faster than
        // the clock. At 350 of 525 MHz, two thirds of the clock draws
        // about half the power.
        let at_350 = config.power_fraction_at(Frequency::from_mhz(350.0), None);
        assert!(at_350 > 0.45 && at_350 < 0.60, "{at_350}");
    }

    #[test]
    fn power_fraction_is_linear_in_the_clock_without_a_curve() {
        let config = ChipConfig {
            core_voltage: None,
            ..bm1370()
        };
        let (start, full) = (*config.freq_range.start(), config.default_freq);

        for hz in (start.hz()..=full.hz()).step_by(config.ramp_step.hz() as usize) {
            let freq = Frequency::from_hz(hz);
            let fraction = config.power_fraction_at(freq, None);
            let share = hz as f32 / full.hz() as f32;
            assert!((fraction - share).abs() < 1e-6, "{freq}: {fraction}");
        }
    }

    #[test]
    fn frequency_for_power_fraction_walks_the_ramp_grid() {
        let config = bm1362();

        assert_eq!(config.frequency_for_power_fraction(0.0, None), None);
        assert_eq!(config.frequency_for_power_fraction(-0.5, None), None);
        assert_eq!(config.frequency_for_power_fraction(f32::NAN, None), None);
        assert_eq!(
            config.frequency_for_power_fraction(f32::NEG_INFINITY, None),
            None
        );
        assert_eq!(
            config.frequency_for_power_fraction(f32::INFINITY, None),
            None
        );
        assert_eq!(
            config.frequency_for_power_fraction(1.5, None),
            Some(config.default_freq)
        );
        assert_eq!(
            config.frequency_for_power_fraction(1.0, None),
            Some(config.default_freq)
        );
        assert_eq!(
            config.frequency_for_power_fraction(0.001, None),
            Some(*config.freq_range.start())
        );

        // Each answer lies on the grid and models nearest the ask
        let half = config.frequency_for_power_fraction(0.5, None).unwrap();
        assert_eq!(
            (half.hz() - config.freq_range.start().hz()) % config.ramp_step.hz(),
            0
        );
        let modeled = config.power_fraction_at(half, None);
        assert!((modeled - 0.5).abs() < 0.02, "{modeled}");
    }

    /// Returns the frequencies of a chip's ramp grid, from its reset
    /// frequency to its default frequency.
    fn ramp_grid(config: &ChipConfig) -> Vec<Frequency> {
        let (start, full) = (config.freq_range.start().hz(), config.default_freq.hz());
        (start..=full)
            .step_by(config.ramp_step.hz() as usize)
            .map(Frequency::from_hz)
            .collect()
    }

    #[test]
    fn a_floor_under_the_curve_changes_nothing() {
        let config = bm1370();
        let curve = config.core_voltage.unwrap();
        let under = Some(Voltage::from_uv(curve.low.voltage.uv() - 50_000));

        for freq in ramp_grid(&config) {
            assert_eq!(
                config.power_fraction_at(freq, under),
                config.power_fraction_at(freq, None),
                "{freq}"
            );
        }
        for percent in 1..=100 {
            let fraction = percent as f32 / 100.0;
            assert_eq!(
                config.frequency_for_power_fraction(fraction, under),
                config.frequency_for_power_fraction(fraction, None),
                "{fraction}"
            );
        }
    }

    #[test]
    fn a_floor_over_the_curve_gives_the_power_of_the_floor_voltage() {
        let config = bm1370();
        let curve = config.core_voltage.unwrap();
        let full = curve.voltage_at(config.default_freq);
        let half_clock = Frequency::from_mhz(262.5);
        assert!(curve.voltage_at(half_clock) < full);

        // Kept at the voltage of full power, the chip draws power in
        // proportion to its clock, which is more than on its curve
        let kept = config.power_fraction_at(half_clock, Some(full));
        assert!((kept - 0.5).abs() < 1e-6, "{kept}");
        assert!(kept > config.power_fraction_at(half_clock, None));

        // Where the curve asks for more than the floor, the floor
        // does not count
        assert_eq!(
            config.power_fraction_at(config.default_freq, Some(full)),
            1.0
        );
    }

    #[test]
    fn a_floor_over_the_curve_at_the_default_frequency_passes_full_power_below_it() {
        let config = bm1370();
        let curve = config.core_voltage.unwrap();
        let over = Voltage::from_uv(curve.voltage_at(config.default_freq).uv() + 100_000);

        assert!(config.power_fraction_at(config.default_freq, Some(over)) > 1.0);
        let full = config
            .frequency_for_power_fraction(1.0, Some(over))
            .unwrap();
        assert!(full < config.default_freq, "{full}");
    }

    #[test]
    fn the_frequency_under_a_floor_models_nearest_the_fraction_asked() {
        let config = bm1370();
        let floor = Some(Voltage::from_volts(1.12));
        let grid = ramp_grid(&config);

        for fraction in [0.1, 0.25, 0.5, 0.75, 0.9, 1.0] {
            let picked = config
                .frequency_for_power_fraction(fraction, floor)
                .unwrap();
            let error = |freq: Frequency| (config.power_fraction_at(freq, floor) - fraction).abs();
            assert!(grid.contains(&picked), "{fraction}");
            assert!(
                grid.iter().all(|&freq| error(picked) <= error(freq)),
                "{fraction}"
            );
            // The chip draws more under the floor, so the clock for
            // the same power is no faster than on the curve alone
            let alone = config.frequency_for_power_fraction(fraction, None).unwrap();
            assert!(picked <= alone, "{fraction}");
        }
    }

    #[test]
    fn a_floor_does_not_count_without_a_curve() {
        let config = ChipConfig {
            core_voltage: None,
            ..bm1370()
        };
        let floor = Some(Voltage::from_volts(1.2));

        let half_clock = Frequency::from_hz(config.default_freq.hz() / 2);
        let half = config.power_fraction_at(half_clock, floor);
        assert!((half - 0.5).abs() < 1e-6, "{half}");
    }

    #[test]
    fn a_shifted_curve_asks_for_the_offset_more_at_each_frequency() {
        let curve = bm1370().core_voltage.unwrap();
        let offset = Voltage::from_mv(-20);

        let shifted = curve.shifted(offset);

        for mhz in [56.25, 300.0, 525.0, 600.0] {
            let freq = Frequency::from_mhz(mhz);
            let moved = shifted.voltage_at(freq).uv() - curve.voltage_at(freq).uv();
            assert!((moved - offset.uv()).abs() <= 1, "{mhz} MHz: {moved}");
        }
        assert_eq!(curve.shifted(Voltage::default()), curve);
    }

    #[test]
    fn full_power_stays_at_the_default_frequency_on_a_shifted_curve() {
        for offset in [Voltage::from_mv(-50), Voltage::from_mv(50)] {
            let chip = bm1370();
            let config = ChipConfig {
                core_voltage: chip.core_voltage.map(|curve| curve.shifted(offset)),
                ..chip
            };

            assert_eq!(config.power_fraction_at(config.default_freq, None), 1.0);
            assert_eq!(
                config.frequency_for_power_fraction(1.0, None),
                Some(config.default_freq)
            );
        }
    }

    #[test]
    fn sweep_deadline_matches_the_factory_value_at_eighty_percent() {
        // The S19j Pro writes 0x1381 at 525 MHz on a 126-chip chain,
        // which REFERENCE.md puts at 80% of full coverage
        let config = bm1362();
        let pll = config.calculate_pll(Frequency::from_mhz(525.0)).unwrap();
        let ours = config.hash_counting_number(pll, 126);
        let full = f64::from(u32::from(ours)) + 200.0;
        let factory = f64::from(0x1381_u32);
        let ratio = factory / full;
        assert!((0.78..=0.82).contains(&ratio), "{ratio}");
    }

    #[test]
    fn sweep_deadline_is_bounded_by_the_counter_width() {
        // A short BM1362 chain gets the same per-core slice as a
        // long one, because the nonce's 18-bit counter is the slice
        let config = bm1362();
        let pll = config.calculate_pll(Frequency::from_mhz(525.0)).unwrap();
        assert_eq!(
            config.hash_counting_number(pll, 12),
            config.hash_counting_number(pll, 126)
        );
    }

    #[test]
    fn sweep_deadline_doubles_when_the_clock_halves() {
        let config = bm1370();
        let fast = config.calculate_pll(Frequency::from_mhz(525.0)).unwrap();
        let slow = config.calculate_pll(Frequency::from_mhz(262.5)).unwrap();
        let fast = u64::from(u32::from(config.hash_counting_number(fast, 1))) + 200;
        let slow = u64::from(u32::from(config.hash_counting_number(slow, 1))) + 200;
        assert!(slow.abs_diff(2 * fast) <= 2, "{slow} vs 2 x {fast}");
    }

    #[test]
    fn verify_model_matches() {
        let config = bm1362();
        assert!(config.verify_model(ChipModel::BM1362));
        assert!(!config.verify_model(ChipModel::BM1370));
    }

    #[test]
    fn pll_calculation_produces_valid_frequencies() {
        // Reference PLL values from esp-miner (first-match algorithm).
        // Format: (target_mhz, [fb_div, ref_div, post_div]).
        let test_cases = [
            (62.5, [0xd2, 0x02, 0x65]),
            (75.0, [0xd2, 0x02, 0x64]),
            (100.0, [0xe0, 0x02, 0x63]),
            (400.0, [0xe0, 0x02, 0x60]),
            (500.0, [0xa2, 0x02, 0x30]),
        ];

        let config = bm1370();
        for (target_mhz, esp_raw) in test_cases {
            let freq = Frequency::from_mhz(target_mhz);
            let pll = config.calculate_pll(freq).unwrap();

            let esp_post1 = ((esp_raw[2] >> 4) & 0xf) + 1;
            let esp_post2 = (esp_raw[2] & 0xf) + 1;
            let esp_actual =
                CRYSTAL_MHZ * esp_raw[0] as f32 / (esp_raw[1] * esp_post1 * esp_post2) as f32;

            let our_post1 = ((pll.post_div >> 4) & 0xf) + 1;
            let our_post2 = (pll.post_div & 0xf) + 1;
            let our_actual =
                CRYSTAL_MHZ * pll.fb_div as f32 / (pll.ref_div * our_post1 * our_post2) as f32;

            let esp_error = (target_mhz - esp_actual).abs();
            let our_error = (target_mhz - our_actual).abs();

            assert!(
                (0xa0..=0xef).contains(&pll.fb_div),
                "fb_div out of range: {:#04x} at {} MHz",
                pll.fb_div,
                target_mhz
            );
            assert!(
                pll.ref_div == 1 || pll.ref_div == 2,
                "ref_div invalid: {} at {} MHz",
                pll.ref_div,
                target_mhz
            );
            assert!(
                our_error < 1.0,
                "error {:.4} MHz too large for target {} MHz",
                our_error,
                target_mhz
            );
            assert!(
                our_error <= esp_error + 0.01,
                "worse than esp-miner at {} MHz (ours {:.4}, esp {:.4})",
                target_mhz,
                our_error,
                esp_error
            );
        }
    }

    #[test]
    fn rejects_out_of_range_frequencies() {
        // 700 MHz has an exact divider solution (fb_div 0xa8, ref_div 2,
        // post divs 3x1) within the search bounds, so only the frequency
        // range check can reject it.
        assert_eq!(bm1370().calculate_pll(Frequency::from_mhz(700.0)), None);
        assert_eq!(bm1362().calculate_pll(Frequency::from_mhz(600.0)), None);
        assert_eq!(bm1370().calculate_pll(Frequency::from_mhz(40.0)), None);
    }

    #[test]
    fn bm1362_and_bm1370_pll_identical_in_shared_vco_range() {
        // Within the VCO range both models accept (BM1362 [2000, 3200]
        // intersected with BM1370 [1600, 3200]), the PLL search yields
        // identical configurations.
        let bm1362_config = bm1362();
        let bm1370_config = bm1370();
        for freq_mhz in [100.0, 200.0, 300.0, 400.0, 500.0] {
            let freq = Frequency::from_mhz(freq_mhz);
            assert_eq!(
                bm1362_config.calculate_pll(freq).unwrap(),
                bm1370_config.calculate_pll(freq).unwrap(),
                "BM1362 and BM1370 should produce identical PLL at {} MHz",
                freq_mhz
            );
        }
    }

    /// Every PLL write an S19 J Pro hashboard emits during its ramp,
    /// in the order emitted. Each entry is the payload of a
    /// `write_register(pll)` command captured on the serial bus.
    /// 76 steps total.
    #[rustfmt::skip]
    const S19J_PRO_RAMP: &[PllDivider] = &[
        low(0xa2, 0x02, 0x55),
        low(0xaf, 0x02, 0x64),
        low(0xa5, 0x02, 0x54),
        low(0xa8, 0x02, 0x63),
        low(0xb6, 0x02, 0x63),
        low(0xa8, 0x02, 0x53),
        low(0xb4, 0x02, 0x53),
        low(0xa8, 0x02, 0x62),
        low(0xaa, 0x02, 0x43),
        low(0xa2, 0x02, 0x52),
        low(0xab, 0x02, 0x52),
        low(0xb4, 0x02, 0x52),
        low(0xbd, 0x02, 0x52),
        low(0xa5, 0x02, 0x42),
        low(0xa1, 0x02, 0x61),
        low(0xa8, 0x02, 0x61),
        low(0xaf, 0x02, 0x61),
        low(0xb6, 0x02, 0x61),
        low(0xa2, 0x02, 0x51),
        low(0xa8, 0x02, 0x51),
        low(0xae, 0x02, 0x51),
        low(0xb4, 0x02, 0x51),
        low(0xba, 0x02, 0x51),
        low(0xa0, 0x02, 0x41),
        low(0xa5, 0x02, 0x41),
        low(0xaa, 0x02, 0x41),
        low(0xaf, 0x02, 0x41),
        low(0xb4, 0x02, 0x41),
        low(0xb9, 0x02, 0x41),
        low(0xbe, 0x02, 0x41),
        high(0xc3, 0x02, 0x41),
        low(0xa0, 0x02, 0x31),
        low(0xa4, 0x02, 0x31),
        low(0xa8, 0x02, 0x31),
        low(0xac, 0x02, 0x31),
        low(0xb0, 0x02, 0x31),
        low(0xb4, 0x02, 0x31),
        low(0xa1, 0x02, 0x60),
        low(0xbc, 0x02, 0x31),
        low(0xa8, 0x02, 0x60),
        high(0xc4, 0x02, 0x31),
        low(0xaf, 0x02, 0x60),
        high(0xcc, 0x02, 0x31),
        low(0xb6, 0x02, 0x60),
        high(0xd4, 0x02, 0x31),
        low(0xa2, 0x02, 0x50),
        low(0xa5, 0x02, 0x50),
        low(0xa8, 0x02, 0x50),
        low(0xab, 0x02, 0x50),
        low(0xae, 0x02, 0x50),
        low(0xb1, 0x02, 0x50),
        low(0xb4, 0x02, 0x50),
        low(0xb7, 0x02, 0x50),
        low(0xba, 0x02, 0x50),
        low(0xbd, 0x02, 0x50),
        low(0xa0, 0x02, 0x40),
        high(0xc3, 0x02, 0x50),
        low(0xa5, 0x02, 0x40),
        high(0xc9, 0x02, 0x50),
        low(0xaa, 0x02, 0x40),
        high(0xcf, 0x02, 0x50),
        low(0xaf, 0x02, 0x40),
        high(0xd5, 0x02, 0x50),
        low(0xb4, 0x02, 0x40),
        high(0xdb, 0x02, 0x50),
        low(0xb9, 0x02, 0x40),
        high(0xe1, 0x02, 0x50),
        low(0xbe, 0x02, 0x40),
        high(0xe7, 0x02, 0x50),
        high(0xc3, 0x02, 0x40),
        high(0xed, 0x02, 0x50),
        low(0xa0, 0x02, 0x30),
        low(0xa2, 0x02, 0x30),
        low(0xa4, 0x02, 0x30),
        low(0xa6, 0x02, 0x30),
        low(0xa8, 0x02, 0x30),
    ];

    /// Derives the target frequency of each captured PLL write in the
    /// S19 J Pro ramp, runs `calculate_pll` on it, and asserts our VCO
    /// is not higher than the firmware's at any step. Equality
    /// counts as success (our_vco == captured_vco), so exact matches
    /// pass trivially; mismatches must pick a lower VCO.
    #[test]
    fn pll_ramp_never_higher_vco_than_firmware() {
        let config = bm1362();

        for &captured in S19J_PRO_RAMP {
            let post1 = ((captured.post_div >> 4) & 0xf) + 1;
            let post2 = (captured.post_div & 0xf) + 1;
            let captured_mhz =
                CRYSTAL_MHZ * captured.fb_div as f32 / (captured.ref_div * post1 * post2) as f32;
            let captured_vco = CRYSTAL_MHZ * captured.fb_div as f32 / captured.ref_div as f32;

            let pll = config
                .calculate_pll(Frequency::from_mhz(captured_mhz))
                .unwrap();
            let our_vco = CRYSTAL_MHZ * pll.fb_div as f32 / pll.ref_div as f32;

            assert!(
                our_vco <= captured_vco,
                "at {:.4} MHz: captured VCO {:.1}, ours {:.1} (higher than firmware)",
                captured_mhz,
                captured_vco,
                our_vco
            );
        }
    }
}
