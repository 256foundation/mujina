//! CPU hashboard implementation.
//!
//! Provides a virtual board that uses CPU cores for SHA-256 hashing.
//! See [`CpuMinerConfig`] for environment variable configuration.

use anyhow::{Result, anyhow};
use tokio::sync::watch;

use super::{BackplaneConnector, BoardAttributes, BoardInfo, BoardModel, VirtualBoardDescriptor};
use crate::{
    api_client::types::BoardTelemetry,
    asic::hash_thread::HashThread,
    cpu_miner::{CpuHashThread, CpuMinerConfig, CpuThreadAttributes},
    systree::Cursor,
};

/// Board model reported by the CPU miner.
const MODEL: BoardModel = BoardModel {
    name: "CPU Miner",
    key: "cpu-miner",
};

/// Fixed serial number for the virtual CPU board.
///
/// A daemon runs at most one CPU board, so its identity does not vary.
/// Deriving the serial from the thread count would relocate saved
/// settings whenever the thread count changes.
const SERIAL: &str = "0";

inventory::submit! {
    VirtualBoardDescriptor {
        device_type: "cpu_miner",
        name: MODEL.name,
        create_fn: |boards| Box::pin(create_cpu_board(boards)),
    }
}

async fn create_cpu_board(boards: Cursor) -> Result<BackplaneConnector> {
    let config = CpuMinerConfig::from_env()
        .ok_or_else(|| anyhow!("cpu miner not configured (MUJINA_CPUMINER_THREADS not set)"))?;

    let board_name = format!("cpu-{}", config.thread_count);

    let (attrs, claim) = BoardAttributes::attach(&boards, MODEL, SERIAL);

    let info = BoardInfo {
        model: MODEL.name.into(),
        key: attrs.key().into(),
        serial_number: Some(SERIAL.into()),
    };

    let initial_state = BoardTelemetry {
        name: board_name.clone(),
        model: info.model.clone(),
        serial: info.serial_number.clone(),
        ..Default::default()
    };
    let (_telemetry_tx, telemetry_rx) = watch::channel(initial_state);

    let sys_threads = attrs.cursor().child("threads");
    let threads: Vec<Box<dyn HashThread>> = (0..config.thread_count)
        .map(|i| {
            let thread = CpuThreadAttributes::attach(&sys_threads.child(&i.to_string()));
            Box::new(CpuHashThread::new(
                format!("CPU Core {i}"),
                thread,
                config.start_nonce,
            )) as _
        })
        .collect();

    Ok(BackplaneConnector {
        info,
        claim,
        threads,
        telemetry_rx,
        shutdown: None,
    })
}
