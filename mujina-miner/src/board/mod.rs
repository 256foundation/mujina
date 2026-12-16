pub mod attributes;
pub(crate) mod bitaxe;
pub(crate) mod cpu;
pub(crate) mod emberone00;
mod fault;
pub mod pattern;
mod shutdown;
#[cfg(test)]
mod testing;

use anyhow::Result;
use futures::future::BoxFuture;

use crate::{
    asic::hash_thread::HashThread,
    systree::{Claim, Cursor},
    transport::UsbDeviceInfo,
};

pub use attributes::{BoardAttributes, BoardModel};

/// Reason a board is shutting down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownReason {
    /// Planned shutdown such as daemon exit or board replacement.
    ///
    /// Performs full hardware teardown.
    Graceful,

    /// Unexpected device loss such as USB disconnect.
    ///
    /// Cancels background tasks and waits for threads to exit without
    /// writing to the disconnected device.
    Disconnected,
}

/// Callback that shuts down a board when invoked with a
/// [`ShutdownReason`].
pub type BoardShutdown = Box<dyn FnOnce(ShutdownReason) -> BoxFuture<'static, ()> + Send>;

/// Returned by board factory functions with everything the backplane
/// needs to integrate a board into the system.
pub struct BackplaneConnector {
    /// Board identification and metadata.
    pub info: BoardInfo,

    /// Systree claim for this board.
    ///
    /// Dropping the claim removes the board from the systree.
    pub claim: Claim,

    /// Hash threads ready to be scheduled.
    pub threads: Vec<Box<dyn HashThread>>,

    /// Shutdown callback for this board, if teardown is required.
    ///
    /// `None` when the board has no shutdown work to perform.
    pub shutdown: Option<BoardShutdown>,
}

/// Information about a board.
#[derive(Debug, Clone)]
pub struct BoardInfo {
    /// Board model/type (e.g., "Bitaxe Gamma").
    pub model: String,
    /// Systree key identifying this board (e.g., "bitaxe-gamma-e2f5").
    pub key: String,
    /// Serial number if available.
    pub serial_number: Option<String>,
}

/// Factory function signature for creating a board from USB device info.
///
/// The factory is responsible for:
///
/// 1. Opening hardware resources (serial ports, etc.)
/// 2. Attaching the board's attributes under the provided cursor
/// 3. Initializing the board hardware
/// 4. Creating hash threads
/// 5. Returning a [`BackplaneConnector`] with all of the above
///
/// The backplane calls the factory when a matching USB device is
/// discovered and passes a cursor to the boards collection. Each board
/// chooses its own key under that cursor because only the board driver
/// knows the source of its identity.
pub type BoardFactoryFn =
    fn(UsbDeviceInfo, Cursor) -> BoxFuture<'static, Result<BackplaneConnector>>;

/// Board descriptor that gets collected by inventory.
///
/// Board implementors use `inventory::submit!` to register their board type
/// with the system. The backplane will automatically discover all registered
/// boards at runtime.
///
/// ## Pattern Matching
///
/// Each descriptor includes a pattern that specifies which devices it can handle.
/// When multiple descriptors match a device, the one with the highest specificity
/// score is selected. This allows generic fallback handlers while ensuring
/// specific boards are matched correctly.
pub struct BoardDescriptor {
    /// Pattern for matching USB devices
    pub pattern: pattern::BoardPattern,
    /// Human-readable board name (e.g., "Bitaxe Gamma")
    pub name: &'static str,
    /// Factory function to create the board from USB device info
    pub create_fn: BoardFactoryFn,
}

// This creates the inventory collection for board descriptors
inventory::collect!(BoardDescriptor);

/// Factory function signature for creating a virtual board.
///
/// Same contract as [`BoardFactoryFn`], but virtual boards don't
/// receive USB device info. They are configured via environment
/// variables or other means.
pub type VirtualBoardFactoryFn = fn(Cursor) -> BoxFuture<'static, Result<BackplaneConnector>>;

/// Descriptor for virtual boards (CPU miner, test boards, etc.).
///
/// Virtual boards are registered via `inventory::submit!` like USB boards,
/// but match on a device type string rather than USB patterns.
pub struct VirtualBoardDescriptor {
    /// Device type identifier (e.g., "cpu_miner")
    pub device_type: &'static str,
    /// Human-readable board name (e.g., "CPU Miner")
    pub name: &'static str,
    /// Factory function to create the board
    pub create_fn: VirtualBoardFactoryFn,
}

inventory::collect!(VirtualBoardDescriptor);

/// Registry for virtual board descriptors.
pub struct VirtualBoardRegistry;

impl VirtualBoardRegistry {
    /// Find a virtual board descriptor by device type.
    pub fn find(&self, device_type: &str) -> Option<&'static VirtualBoardDescriptor> {
        inventory::iter::<VirtualBoardDescriptor>().find(|desc| desc.device_type == device_type)
    }
}
