//! Voltage regulators with more than one consumer.
//!
//! More than one task has a say in a rail's voltage. A hash thread
//! needs enough voltage for its clock, and a client may bound what
//! the thread gets. This module puts one [`Regulator`] between them
//! and the chip. Each consumer states what it needs, and the
//! regulator decides and is the only one to write.
//!
//! The Linux kernel's regulator framework is the model, and the
//! parts are the kernel's.
//!
//! | Kernel                   | Here            | What it is                                        |
//! |--------------------------|-----------------|---------------------------------------------------|
//! | `regulator_ops`          | [`Driver`]      | What a regulator chip's driver implements         |
//! | `regulator_dev`, core    | [`Regulator`]   | Keeps constraints and requests, decides, writes   |
//! | `regulation_constraints` | [`Constraints`] | What the regulator can do, as fitted on the board |
//! | `struct regulator`       | [`Consumer`]    | One consumer's handle, with a request of its own  |
//! | notifier                 | [`Event`]       | What a consumer hears from the regulator          |
//!
//! # Rules
//!
//! - A consumer asks for a range of voltage. The regulator takes
//!   the highest minimum and the lowest maximum of the requests and
//!   the constraints, and sets the lowest voltage in that range.
//!   With no request, that is the constraint minimum.
//! - A request is first fitted to the constraints. A minimum below
//!   them is raised and a maximum above them is lowered.
//! - A request that leaves no voltage for all consumers is refused
//!   with [`Error::Refused`]. The consumer's earlier request stays.
//! - The output is on while at least one consumer has enabled it. A
//!   voltage request counts whether or not its consumer has enabled
//!   the output.
//! - A consumer that is dropped withdraws its request and its
//!   enable.
//! - A call returns once the output has settled. The regulator
//!   waits for the ramp after it changes the set point of an output
//!   that is on, and for the turn-on time after it turns the output
//!   on. Both come from the [`Constraints`].
//! - While the driver cannot write the chip, the regulator records
//!   voltage requests and refuses to turn the output on.
//!   [`Regulator::sync`] writes the recorded set point once the
//!   board has configured the chip.
//! - A consumer hears an [`Event`] for a change that another
//!   consumer caused, and none for its own.
//!
//! The regulator has no step limit. It writes a large change of the
//! set point in one command, and a consumer that needs small steps
//! asks in small steps.
//!
//! # In the tree
//!
//! [`RegulatorAttributes`] are a regulator's place in the tree. Its
//! reports are measurements. A [`Driver`] has no reads, so the
//! board's monitor takes them from the chip itself and publishes
//! them.
//!
//! Its two settings, `target_min_voltage_v` and
//! `target_max_voltage_v`, are a client's request for voltage. A
//! [`ClientRequest`] follows them as one more consumer, so a client
//! bounds the voltage and does not override what a hash thread
//! needs. Writing a setting refuses any value that the regulator
//! would refuse as a request.

mod attributes;
mod client;
mod constraints;
mod consumer;
mod core;
mod driver;
mod error;
mod event;

#[cfg(test)]
pub(crate) mod fake;
#[cfg(test)]
mod tests;

pub use self::attributes::{RegulatorAttributes, RegulatorReadings};
pub use self::client::ClientRequest;
pub use self::constraints::{Constraints, RampRate};
pub use self::consumer::{Consumer, ConsumerId};
pub use self::core::Regulator;
pub use self::driver::{Driver, DriverError};
pub use self::error::Error;
pub use self::event::Event;
