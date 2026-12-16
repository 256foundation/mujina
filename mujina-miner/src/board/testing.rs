//! Test helpers for board unit tests.
//!
//! Provides a systree-backed board harness and a simulated bitaxe-raw
//! control channel for testing board monitors without hardware.

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

use super::{BoardAttributes, BoardModel};
use crate::config::{Configuration, Location};
use crate::mgmt_protocol::{ControlChannel, bitaxe_raw::ResponseFormat};
use crate::systree::{Claim, Tree};

/// Synthetic board model used in unit tests.
pub(super) const MODEL: BoardModel = BoardModel {
    name: "Test Board",
    key: "test-board",
};

/// Board attributes attached to a systree backed by a default
/// [`Configuration`].
pub(super) struct BoardInTree {
    configuration: Arc<Configuration>,
    tree: Arc<Tree>,
    pub board: BoardAttributes,
    _claim: Claim,
}

impl BoardInTree {
    /// Attaches a board of `model` with serial `"x"`.
    pub fn attach(model: BoardModel) -> Self {
        let configuration = Configuration::load(Location::Defaults).expect("defaults need no file");
        let tree = Tree::new(configuration.clone());
        let (board, claim) = BoardAttributes::attach(&tree.root().collection("boards"), model, "x");
        Self {
            configuration,
            tree,
            board,
            _claim: claim,
        }
    }

    /// Writes attribute values under the board in a single request.
    ///
    /// Mirrors a PATCH request and returns refusal messages on failure.
    pub fn store(&self, writes: &[(&str, Value)]) -> Result<(), String> {
        let writes = writes
            .iter()
            .map(|(name, value)| {
                let selector = self.path(name).parse().expect("a valid selector");
                (selector, value.clone())
            })
            .collect();
        self.configuration
            .store(&self.tree, writes)
            .map_err(|refusals| {
                refusals
                    .iter()
                    .map(|refusal| format!("{refusal}\n"))
                    .collect()
            })
    }

    /// Clears the board's fault by writing `null` to its fault
    /// attribute.
    ///
    /// Returns the refusal message if the clear is rejected.
    pub fn clear(&self) -> Result<(), String> {
        self.store(&[("fault", Value::Null)])
    }

    /// Renders the JSON value at `name` under the board's systree path.
    pub fn read(&self, name: &str) -> Value {
        let path = self.path(name);
        self.tree
            .render(&path.parse().expect("a valid path"))
            .unwrap_or_else(|| panic!("no value at {path}"))
    }

    fn path(&self, name: &str) -> String {
        format!("{}/{name}", self.board.cursor().path())
    }
}

/// Simulated bitaxe-raw control processor over an in-memory duplex
/// stream.
///
/// Models an I2C register map keyed by device address and register
/// offset. Writes store register bytes and record transactions, while
/// reads return stored bytes or a timeout error for unpopulated
/// registers. GPIO writes always succeed.
#[derive(Clone, Default)]
pub(super) struct FakeFirmware {
    bus: Arc<Mutex<Bus>>,
}

#[derive(Default)]
struct Bus {
    registers: HashMap<(u8, u8), Vec<u8>>,
    writes: Vec<(u8, Vec<u8>)>,
}

impl FakeFirmware {
    /// Spawns the simulated firmware task and returns its control
    /// channel.
    pub fn start(&self) -> ControlChannel {
        let (host, device) = tokio::io::duplex(1024);
        tokio::spawn(self.clone().serve(device));
        ControlChannel::new(host, ResponseFormat::V1)
    }

    /// Sets the bytes returned by reads from `register` on `addr`.
    pub fn set(&self, addr: u8, register: u8, bytes: &[u8]) {
        let mut bus = self.bus.lock();
        bus.registers.insert((addr, register), bytes.to_vec());
    }

    /// Returns the payloads written to `register` on `addr`, in write
    /// order.
    pub fn writes_to(&self, addr: u8, register: u8) -> Vec<Vec<u8>> {
        let bus = self.bus.lock();
        bus.writes
            .iter()
            .filter(|(to, bytes)| *to == addr && bytes.first() == Some(&register))
            .map(|(_, bytes)| bytes[1..].to_vec())
            .collect()
    }

    async fn serve(self, mut device: DuplexStream) {
        const PAGE_I2C: u8 = 0x05;
        const I2C_WRITE: u8 = 0x20;
        const I2C_WRITE_READ: u8 = 0x40;
        const TIMEOUT: u8 = 0x10;

        let mut pending = Vec::new();
        let mut chunk = [0u8; 512];
        loop {
            let Ok(read) = device.read(&mut chunk).await else {
                return;
            };
            if read == 0 {
                return;
            }
            pending.extend_from_slice(&chunk[..read]);

            while pending.len() >= 2 {
                let length = u16::from_le_bytes([pending[0], pending[1]]) as usize;
                if pending.len() < length {
                    break;
                }
                let frame: Vec<u8> = pending.drain(..length).collect();
                let (id, page, command, data) = (frame[2], frame[4], frame[5], &frame[6..]);

                let answer = match (page, command) {
                    (PAGE_I2C, I2C_WRITE) => {
                        let mut bus = self.bus.lock();
                        bus.writes.push((data[0], data[1..].to_vec()));
                        if data.len() > 2 {
                            bus.registers.insert((data[0], data[1]), data[2..].to_vec());
                        }
                        Ok(Vec::new())
                    }
                    (PAGE_I2C, I2C_WRITE_READ) => {
                        let (addr, register, count) = (data[0], data[1], data[data.len() - 1]);
                        let bus = self.bus.lock();
                        match bus.registers.get(&(addr, register)) {
                            Some(bytes) => {
                                let mut bytes = bytes.clone();
                                bytes.resize(count.into(), 0);
                                Ok(bytes)
                            }
                            None => Err(TIMEOUT),
                        }
                    }
                    _ => Ok(data.to_vec()),
                };

                let response = match answer {
                    Ok(payload) => {
                        let length = (4 + payload.len()) as u16;
                        let mut response = length.to_le_bytes().to_vec();
                        response.extend_from_slice(&[id, 0x00]);
                        response.extend_from_slice(&payload);
                        response
                    }
                    Err(code) => vec![4, 0, id, code],
                };
                if device.write_all(&response).await.is_err() {
                    return;
                }
            }
        }
    }
}
