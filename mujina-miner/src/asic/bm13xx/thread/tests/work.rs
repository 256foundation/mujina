use std::sync::{Arc, RwLock};

use futures::stream;
use tokio::sync::mpsc;

use super::super::work::task_to_job_full;
use super::super::*;
use super::harness::*;
use crate::asic::bm13xx::chip_config;
use crate::asic::bm13xx::command::{Destination, RegisterCommand, WriteRegister};
use crate::asic::bm13xx::register::{MidstateConfig, Register};
use crate::types::Frequency;

#[test]
fn ramp_covers_range_in_steps() {
    let config = chip_config::bm1370();
    let steps = generate_frequency_ramp_steps(
        &config,
        Frequency::from_mhz(56.25)..=Frequency::from_mhz(525.0),
        Frequency::from_mhz(6.25),
    );

    // 75 steps of 6.25 MHz above the starting frequency
    assert_eq!(steps.len(), 76);

    // Each step is the solver's answer for the next stepped
    // frequency
    for (i, step) in steps.iter().enumerate() {
        let freq = Frequency::from_hz(56_250_000 + i as u64 * 6_250_000);
        assert_eq!(*step, config.calculate_pll(freq).unwrap(), "step {i}");
    }
}

#[test]
fn ramp_ends_on_target_when_step_overshoots() {
    let config = chip_config::bm1370();
    let steps = generate_frequency_ramp_steps(
        &config,
        Frequency::from_mhz(56.25)..=Frequency::from_mhz(60.0),
        Frequency::from_mhz(6.25),
    );

    let expected = [
        config.calculate_pll(Frequency::from_mhz(56.25)).unwrap(),
        config.calculate_pll(Frequency::from_mhz(60.0)).unwrap(),
    ];
    assert_eq!(steps, expected);
}

#[test]
fn test_task_to_job_full_converts_high_level_types() {
    use crate::asic::bm13xx::test_data::esp_miner_job;
    use crate::job_source::{GeneralPurposeBits, JobTemplate, MerkleRootKind, VersionTemplate};

    // Use MerkleRootKind::Fixed with the captured merkle root.
    let template = Arc::new(JobTemplate {
        id: "test".into(),
        prev_blockhash: *esp_miner_job::wire_tx::PREV_BLOCKHASH,
        version: VersionTemplate::new(*esp_miner_job::wire_tx::VERSION, GeneralPurposeBits::full())
            .expect("Valid version template"),
        bits: *esp_miner_job::wire_tx::NBITS,
        share_target: crate::types::Difficulty::from(100_u64).to_target(),
        time: *esp_miner_job::wire_tx::NTIME,
        merkle_root: MerkleRootKind::Fixed(*esp_miner_job::wire_tx::MERKLE_ROOT),
    });

    let (share_tx, _share_rx) = mpsc::channel(1);

    let task = HashTask {
        template,
        extranonce_range: None,
        extranonce: None,
        share_target: crate::types::Difficulty::from(100_u64).to_target(),
        ntime: *esp_miner_job::wire_tx::NTIME,
        share_tx,
    };

    let result = task_to_job_full(&task, *esp_miner_job::wire_tx::JOB_ID).unwrap();

    assert_eq!(result.job_id, *esp_miner_job::wire_tx::JOB_ID);
    assert_eq!(result.num_midstates, 1);
    assert_eq!(result.starting_nonce, 0);
    assert_eq!(result.nbits, *esp_miner_job::wire_tx::NBITS);
    assert_eq!(result.ntime, *esp_miner_job::wire_tx::NTIME);
    assert_eq!(result.version, *esp_miner_job::wire_tx::VERSION);
    assert_eq!(
        result.prev_block_hash,
        *esp_miner_job::wire_tx::PREV_BLOCKHASH
    );
    assert_eq!(result.merkle_root, *esp_miner_job::wire_tx::MERKLE_ROOT);
}

#[tokio::test]
async fn update_version_mask_writes_register_only_on_change() {
    let flags = PeripheralFlags::default();
    let peripherals = BoardPeripherals {
        reset_line: Box::new(MockResetLine(flags.clone())),
        regulator: mock_regulator(flags),
    };
    let (event_tx, _event_rx) = mpsc::channel(4);
    let (reader, _channels) = Reader::spawn(stream::pending::<Result<Response, std::io::Error>>());
    let mut actor = Actor::new(
        chip_config::bm1370(),
        TopologySpec::single_domain(1),
        event_tx,
        Arc::new(RwLock::new(HashThreadStatus::default())),
        RecordingSink::default(),
        peripherals,
        reader,
    );

    let narrow_mask = GeneralPurposeBits::from_mask(0x0000_e000);
    // Change mask from default 0xffff, repeat it, then disable
    // rolling.
    actor.update_version_mask(narrow_mask).await.unwrap();
    actor.update_version_mask(narrow_mask).await.unwrap();
    actor
        .update_version_mask(GeneralPurposeBits::none())
        .await
        .unwrap();

    let written: Vec<Register> = actor
        .chip_commands
        .registers
        .iter()
        .map(|cmd| match cmd {
            RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register,
            }) => register.clone(),
            other => panic!("unexpected register command: {other:?}"),
        })
        .collect();
    assert_eq!(
        written,
        [
            Register::MidstateConfig(MidstateConfig::with_version_mask(narrow_mask.to_u16())),
            Register::MidstateConfig(MidstateConfig::with_version_mask(0)),
        ]
    );
}
