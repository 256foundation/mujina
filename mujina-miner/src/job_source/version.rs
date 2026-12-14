//! Block version template with rolling capability.

use std::fmt;
use std::ops::BitAnd;

use bitcoin::block::Version;

/// General purpose bits for version rolling (BIP320, bits 13-28).
///
/// A 16-bit bit field occupying positions 13-28 of the block version
/// word. Used both as a mask (which bits may roll in a
/// `VersionTemplate`) and as a value (which bits were rolled).
///
/// Bit 0 corresponds to bit 13 of the block version, and bit 15
/// corresponds to bit 28.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct GeneralPurposeBits(u16);

impl GeneralPurposeBits {
    pub const fn new(bits: u16) -> Self {
        Self(bits)
    }

    pub const fn to_u16(self) -> u16 {
        self.0
    }

    /// Decodes general purpose bits from big-endian wire bytes.
    pub const fn from_be_bytes(bytes: [u8; 2]) -> Self {
        Self(u16::from_be_bytes(bytes))
    }

    /// Encodes general purpose bits into big-endian wire bytes.
    pub const fn to_be_bytes(self) -> [u8; 2] {
        self.0.to_be_bytes()
    }

    /// Extracts bits 13-28 from a 32-bit Stratum version mask.
    ///
    /// # Example
    ///
    /// ```
    /// use mujina_miner::job_source::GeneralPurposeBits;
    ///
    /// // Stratum mask 0x1fffe000 (bits 13-28 all set)
    /// let gp_bits = GeneralPurposeBits::from_mask(0x1fff_e000);
    /// assert_eq!(gp_bits, GeneralPurposeBits::full());
    /// ```
    pub const fn from_mask(mask: u32) -> Self {
        Self(((mask >> 13) & 0xffff) as u16)
    }

    /// Extracts bits 13-28 from a block version.
    pub fn from_version(version: Version) -> Self {
        Self::from_mask(version.to_consensus() as u32)
    }

    /// Returns a mask with all 16 bits rollable.
    pub const fn full() -> Self {
        Self(0xffff)
    }

    /// Returns a mask with zero bits rollable.
    pub const fn none() -> Self {
        Self(0x0000)
    }

    /// Returns true if all 16 bits are zero.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns true if all bits set in `value` are also set in `self`.
    pub const fn contains(self, value: Self) -> bool {
        (value.0 & !self.0) == 0
    }

    /// Applies these bits to a base version to produce the final version.
    ///
    /// Shifts these bits left 13 positions and ORs with the base version.
    ///
    /// # Example
    ///
    /// ```
    /// use mujina_miner::job_source::GeneralPurposeBits;
    /// use bitcoin::block::Version;
    ///
    /// let base = Version::from_consensus(0x2000_0000);
    /// let gp_bits = GeneralPurposeBits::new(0x05a2);
    /// let version = gp_bits.apply_to_version(base);
    /// assert_eq!(version.to_consensus(), 0x20b4_4000);
    /// ```
    pub fn apply_to_version(self, base_version: Version) -> Version {
        let base = base_version.to_consensus();
        let rolled = base | ((self.0 as i32) << 13);
        Version::from_consensus(rolled)
    }
}

impl BitAnd for GeneralPurposeBits {
    type Output = Self;

    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

impl From<u16> for GeneralPurposeBits {
    fn from(bits: u16) -> Self {
        Self(bits)
    }
}

impl From<GeneralPurposeBits> for u16 {
    fn from(gp: GeneralPurposeBits) -> Self {
        gp.0
    }
}

impl fmt::Debug for GeneralPurposeBits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GeneralPurposeBits({:#06x})", self.0)
    }
}

impl fmt::Display for GeneralPurposeBits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#06x}", self.0)
    }
}

/// Errors from VersionTemplate operations
#[derive(Debug, thiserror::Error)]
pub enum VersionTemplateError {
    #[error("Base version 0x{base_value:08x} has rollable general purpose bits set: {gp_bits}")]
    BaseHasGeneralPurposeBits {
        base_value: u32,
        gp_bits: GeneralPurposeBits,
    },

    #[error("General purpose bits {gp_bits} exceed mask {mask}")]
    GpBitsExceedMask {
        gp_bits: GeneralPurposeBits,
        mask: GeneralPurposeBits,
    },
}

/// Template for block version with rolling capability.
///
/// Mining hardware can search additional nonce space by modifying bits in the
/// block version field, a technique called "version rolling" (BIP320). In Stratum v1,
/// the upstream specifies which bits miners may modify via the `version_mask` parameter in
/// the `mining.configure` response.
#[derive(Debug, Clone)]
pub struct VersionTemplate {
    /// Base block version (must have bits inside `gp_bits_mask` clear)
    base: Version,

    /// Mask indicating which GP bits (13-28) may be rolled
    gp_bits_mask: GeneralPurposeBits,
}

impl VersionTemplate {
    /// Create with validation that base doesn't conflict with mask.
    ///
    /// Bits in positions 13-28 outside `gp_bits_mask` are fixed by the
    /// upstream and kept unchanged.
    ///
    /// # Errors
    ///
    /// Returns `BaseHasGeneralPurposeBits` if the base version sets any bit
    /// inside `gp_bits_mask`, since rolling replaces those bits.
    pub fn new(
        base: Version,
        gp_bits_mask: GeneralPurposeBits,
    ) -> Result<Self, VersionTemplateError> {
        let conflict = GeneralPurposeBits::from_version(base) & gp_bits_mask;

        if !conflict.is_empty() {
            return Err(VersionTemplateError::BaseHasGeneralPurposeBits {
                base_value: base.to_consensus() as u32,
                gp_bits: conflict,
            });
        }

        Ok(Self { base, gp_bits_mask })
    }

    pub fn base(&self) -> Version {
        self.base
    }

    pub fn gp_bits_mask(&self) -> GeneralPurposeBits {
        self.gp_bits_mask
    }

    /// Apply general purpose bits with validation.
    ///
    /// # Errors
    ///
    /// Returns `GpBitsExceedMask` if GP bits have any bits set outside the allowed mask.
    pub fn apply_gp_bits(
        &self,
        gp_bits: GeneralPurposeBits,
    ) -> Result<Version, VersionTemplateError> {
        if !self.gp_bits_mask.contains(gp_bits) {
            return Err(VersionTemplateError::GpBitsExceedMask {
                gp_bits,
                mask: self.gp_bits_mask,
            });
        }

        Ok(gp_bits.apply_to_version(self.base))
    }

    /// Applies only the bits permitted by the template's mask to the base version.
    ///
    /// Chips such as the BM1370 report all 16 general purpose bits of the
    /// hashed header rather than only the rolled bits. Masking the reported
    /// bits against the template's mask preserves fixed bits in the base
    /// version.
    pub fn apply_masked(&self, reported: GeneralPurposeBits) -> Version {
        (reported & self.gp_bits_mask).apply_to_version(self.base)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job_source::test_blocks::block_881423;

    #[test]
    fn test_version_template_rejects_conflicting_base() {
        let bad_base = *block_881423::VERSION;
        let result = VersionTemplate::new(bad_base, GeneralPurposeBits::full());

        match result {
            Err(VersionTemplateError::BaseHasGeneralPurposeBits {
                base_value,
                gp_bits,
            }) => {
                assert_eq!(base_value, bad_base.to_consensus() as u32);
                assert_eq!(gp_bits, GeneralPurposeBits::from_version(bad_base));
            }
            _ => panic!("Expected BaseHasGeneralPurposeBits error"),
        }
    }

    #[test]
    fn test_version_template_accepts_clean_base() {
        let clean_base = Version::from_consensus(0x2000_0000);
        let template = VersionTemplate::new(clean_base, GeneralPurposeBits::full())
            .expect("clean base should be accepted");
        assert_eq!(template.base(), clean_base);
    }

    #[test]
    fn test_version_template_accepts_base_bits_outside_mask() {
        const MASK: u32 = 0x0000_e000;
        let target_version = *block_881423::VERSION;
        let base = Version::from_consensus(target_version.to_consensus() & !(MASK as i32));
        let mask = GeneralPurposeBits::from_mask(MASK);
        let template = VersionTemplate::new(base, mask).expect("bits outside the mask are allowed");

        let winning_bits = GeneralPurposeBits::from_version(target_version) & mask;
        let rolled = template.apply_gp_bits(winning_bits).unwrap();
        assert_eq!(rolled, target_version);
    }

    #[test]
    fn test_version_template_accepts_gp_bits_when_rolling_disabled() {
        let base = *block_881423::VERSION;
        let template = VersionTemplate::new(base, GeneralPurposeBits::none())
            .expect("disabled rolling accepts fixed GP bits");
        assert_eq!(template.base(), base);
    }

    #[test]
    fn test_version_template_rejects_base_bits_inside_mask() {
        const MASK: u32 = 0x0000_e000;
        let version = *block_881423::VERSION;
        let mask = GeneralPurposeBits::from_mask(MASK);
        let expected_conflict = GeneralPurposeBits::from_version(version) & mask;
        assert!(!expected_conflict.is_empty());

        match VersionTemplate::new(version, mask) {
            Err(VersionTemplateError::BaseHasGeneralPurposeBits {
                base_value,
                gp_bits,
            }) => {
                assert_eq!(base_value, version.to_consensus() as u32);
                assert_eq!(gp_bits, expected_conflict);
            }
            other => panic!("Expected BaseHasGeneralPurposeBits error, got {other:?}"),
        }
    }

    #[test]
    fn test_apply_masked_ignores_bits_outside_mask() {
        const MASK: u32 = 0x0000_e000;
        let target_version = *block_881423::VERSION;
        let base = Version::from_consensus(target_version.to_consensus() & !(MASK as i32));
        let template = VersionTemplate::new(base, GeneralPurposeBits::from_mask(MASK)).unwrap();

        let full_reported = GeneralPurposeBits::from_version(target_version);
        assert_eq!(template.apply_masked(full_reported), target_version);

        let rolled_only = full_reported & template.gp_bits_mask();
        assert_eq!(template.apply_masked(rolled_only), target_version);
    }

    #[test]
    fn test_apply_gp_bits_validates_mask() {
        let mask = GeneralPurposeBits::new(0x0fff);
        let template = VersionTemplate::new(Version::from_consensus(0x2000_0000), mask).unwrap();

        let valid_bits = GeneralPurposeBits::new(0x00ff);
        assert!(template.apply_gp_bits(valid_bits).is_ok());

        let invalid_bits = GeneralPurposeBits::full();
        match template.apply_gp_bits(invalid_bits) {
            Err(VersionTemplateError::GpBitsExceedMask {
                gp_bits,
                mask: err_mask,
            }) => {
                assert_eq!(gp_bits, invalid_bits);
                assert_eq!(err_mask, mask);
            }
            _ => panic!("Expected GpBitsExceedMask error"),
        }
    }

    #[test]
    fn test_gp_bits_contains() {
        let mask = GeneralPurposeBits::new(0x0fff);

        assert!(mask.contains(GeneralPurposeBits::none()));
        assert!(mask.contains(GeneralPurposeBits::new(0x0fff)));
        assert!(mask.contains(GeneralPurposeBits::new(0x00ff)));
        assert!(mask.contains(GeneralPurposeBits::new(0x05a2)));

        assert!(!mask.contains(GeneralPurposeBits::full()));
        assert!(!mask.contains(GeneralPurposeBits::new(0x1000)));
        assert!(!mask.contains(GeneralPurposeBits::new(0xf0ff)));
    }

    #[test]
    fn test_gp_bits_full() {
        let full = GeneralPurposeBits::full();
        assert_eq!(full.to_u16(), 0xffff);

        assert!(full.contains(GeneralPurposeBits::none()));
        assert!(full.contains(GeneralPurposeBits::full()));
        assert!(full.contains(GeneralPurposeBits::new(0xabcd)));
    }

    #[test]
    fn test_gp_bits_be_bytes_round_trip() {
        let gp = GeneralPurposeBits::new(0x22f9);
        assert_eq!(gp.to_be_bytes(), [0x22, 0xf9]);
        assert_eq!(GeneralPurposeBits::from_be_bytes([0x22, 0xf9]), gp);
    }

    #[test]
    fn test_apply_to_version_bit_arithmetic() {
        let gp = GeneralPurposeBits::new(0x05a2);
        let zero_base = Version::from_consensus(0);
        assert_eq!(gp.apply_to_version(zero_base).to_consensus(), 0x05a2 << 13);

        let base = Version::from_consensus(0x2000_0000);
        assert_eq!(
            gp.apply_to_version(base).to_consensus(),
            0x2000_0000 | (0x05a2 << 13)
        );

        assert_eq!(
            GeneralPurposeBits::full()
                .apply_to_version(base)
                .to_consensus(),
            0x3fff_e000
        );

        assert_eq!(
            GeneralPurposeBits::none()
                .apply_to_version(base)
                .to_consensus(),
            0x2000_0000
        );
    }

    #[test]
    fn test_apply_to_version_preserves_non_gp_bits() {
        let non_gp_bits = 0xe000_1fff_u32 as i32;
        let base = Version::from_consensus(non_gp_bits);
        let result = GeneralPurposeBits::full().apply_to_version(base);

        assert_eq!(
            result.to_consensus() & non_gp_bits,
            non_gp_bits,
            "Bits outside GP region should be preserved"
        );
        assert_eq!(
            GeneralPurposeBits::from_version(result),
            GeneralPurposeBits::full()
        );
    }
}
