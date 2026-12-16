//! Tests for job formatting, version masks, and nonce attribution.

use std::sync::{Arc, RwLock};

use futures::stream;
use tokio::sync::mpsc;

use super::super::Actor;
use super::super::work::{compute_task_merkle_root, task_to_job_full};
use super::harness::*;
use crate::asic::bm13xx::chip_config;
use crate::asic::bm13xx::command::{Destination, RegisterCommand, WriteRegister};
use crate::asic::bm13xx::peripherals::BoardPeripherals;
use crate::asic::bm13xx::reader::Reader;
use crate::asic::bm13xx::register::{ChipModel, MidstateConfig, Register};
use crate::asic::bm13xx::response::{NonceFields, Response};
use crate::asic::bm13xx::topology::TopologySpec;
use crate::asic::hash_thread::{HashTask, HashThreadStatus, ThreadAttributes};
use crate::job_source::GeneralPurposeBits;
use crate::systree::{Tree, Unconfigured};

#[test]
fn test_task_to_job_full_converts_high_level_types() {
    use crate::asic::bm13xx::test_data::esp_miner_job;
    use crate::job_source::{JobTemplate, MerkleRootKind, VersionTemplate};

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
        regulator: flags.regulator.consumer("thread"),
        power_ceiling: flags.power_ceiling.subscribe(),
        run_signal: flags.run_signal.subscribe(),
    };
    let sys = Tree::new(Arc::new(Unconfigured)).root();
    let (event_tx, _event_rx) = mpsc::channel(4);
    let (reader, _channels) = Reader::spawn(stream::pending::<Result<Response, std::io::Error>>());
    let mut actor = Actor::new(
        ThreadAttributes::attach(&sys),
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

#[tokio::test(start_paused = true)]
async fn a_bm1362_nonce_counts_for_the_chip_at_the_address_in_it() {
    let sys = thread_cursor();
    let flags = PeripheralFlags::default();
    let chain = TopologySpec::single_domain(64);
    let mut actor = idle_actor_with(&flags, &sys, chip_config::bm1362(), chain);
    actor.chain.assign_addresses().unwrap();
    let task = task_with_a_coinbase();
    let merkle_root = compute_task_merkle_root(&task).unwrap();
    let job_id = actor.work.chip_jobs.insert(task, merkle_root);
    let solution = solution_report(job_id, 0);
    let NonceFields::BM1362 { chip_address, .. } =
        NonceFields::from_nonce(ChipModel::BM1362, solution.nonce)
    else {
        unreachable!("a BM1362 nonce");
    };
    let sender = actor.chain.index_of_address(chip_address).unwrap().index();

    // The solution meets the chip's ticket mask. The same nonce
    // with a bit changed falls short of it, which is a hardware
    // error of the same chip.
    actor.handle_nonce(solution).await;
    actor.handle_nonce(solution_report(job_id, 1)).await;
    actor.publish_chips();

    for chip in 0..64 {
        let at = sys.child("chips").child(&chip.to_string());
        let count = |name: &str| at.child(name).render_json();
        let (nonces, errors) = if chip == sender { (2, 1) } else { (0, 0) };
        assert_eq!(
            count("nonces"),
            Some(serde_json::json!(nonces)),
            "chip {chip}"
        );
        assert_eq!(
            count("hardware_errors"),
            Some(serde_json::json!(errors)),
            "chip {chip}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_bm1370_nonce_on_a_chain_of_several_chips_counts_for_none() {
    let sys = thread_cursor();
    let flags = PeripheralFlags::default();
    let chain = TopologySpec::single_domain(3);
    let mut actor = idle_actor_with(&flags, &sys, chip_config::bm1370(), chain);
    actor.chain.assign_addresses().unwrap();
    let task = task_with_a_coinbase();
    let merkle_root = compute_task_merkle_root(&task).unwrap();
    let job_id = actor.work.chip_jobs.insert(task, merkle_root);

    actor.handle_nonce(solution_report(job_id, 0)).await;
    actor.publish_chips();

    for chip in 0..3 {
        let chip = sys.child("chips").child(&chip.to_string());
        assert_eq!(
            chip.child("nonces").render_json(),
            Some(serde_json::json!(0))
        );
    }
}

#[tokio::test]
async fn handle_nonce_verifies_fixed_merkle_root_and_delivers_share() {
    use crate::job_source::test_blocks::block_881423;
    use crate::job_source::{JobTemplate, MerkleRootKind, VersionTemplate};
    use crate::types::Difficulty;

    // Build a header-only task using block 881423's precomputed
    // merkle root and no extranonce.
    let computed_task = task_with_a_coinbase();
    let fixed_merkle = compute_task_merkle_root(&computed_task).unwrap();
    let version = block_881423::VERSION.to_consensus() as u32 & !0x1fff_e000;
    let template = Arc::new(JobTemplate {
        id: "fixed-merkle".into(),
        prev_blockhash: *block_881423::PREV_BLOCKHASH,
        version: VersionTemplate::new(
            bitcoin::block::Version::from_consensus(version as i32),
            GeneralPurposeBits::full(),
        )
        .unwrap(),
        bits: *block_881423::BITS,
        share_target: Difficulty::from(1_u64 << 20).to_target(),
        time: block_881423::TIME,
        merkle_root: MerkleRootKind::Fixed(fixed_merkle),
    });
    let (share_tx, mut share_rx) = mpsc::channel(4);
    let task = HashTask {
        template,
        extranonce_range: None,
        extranonce: None,
        share_target: Difficulty::from(1_u64 << 20).to_target(),
        ntime: block_881423::TIME,
        share_tx,
    };

    let flags = PeripheralFlags::default();
    let mut actor = idle_actor(&flags);
    actor.send_job(&task).await.unwrap();

    actor.handle_nonce(solution_report(0, 0)).await;

    let share = share_rx
        .try_recv()
        .expect("fixed-merkle task should verify nonce and emit share");
    assert_eq!(share.nonce, block_881423::NONCE);
    assert_eq!(share.extranonce, None);
    assert_eq!(share.ntime, block_881423::TIME);
}

#[tokio::test]
async fn ticket_mask_clamps_to_easier_share_target_and_updates_only_on_change() {
    use crate::asic::bm13xx::register::{Log2Difficulty, TicketMask};
    use crate::types::Difficulty;

    let flags = PeripheralFlags::default();
    let peripherals = BoardPeripherals {
        reset_line: Box::new(MockResetLine(flags.clone())),
        regulator: flags.regulator.consumer("thread"),
        power_ceiling: flags.power_ceiling.subscribe(),
        run_signal: flags.run_signal.subscribe(),
    };
    let sys = Tree::new(Arc::new(Unconfigured)).root();
    let (event_tx, _event_rx) = mpsc::channel(4);
    let (reader, _channels) = Reader::spawn(stream::pending::<Result<Response, std::io::Error>>());
    let mut actor = Actor::new(
        ThreadAttributes::attach(&sys),
        chip_config::bm1370(),
        TopologySpec::single_domain(1),
        event_tx,
        Arc::new(RwLock::new(HashThreadStatus::default())),
        RecordingSink::default(),
        peripherals,
        reader,
    );

    let mut task = test_task();
    // BM1370 base ASIC difficulty is 256 (2^8). Sending a task with
    // share_target difficulty 16 (2^4) clamps TicketMask down to 2^4.
    task.share_target = Difficulty::from(16_u64).to_target();
    actor.send_job(&task).await.unwrap();
    // Repeating the same difficulty writes no second TicketMask.
    actor.send_job(&task).await.unwrap();
    // Sending a harder share_target (1024) restores base 2^8.
    task.share_target = Difficulty::from(1024_u64).to_target();
    actor.send_job(&task).await.unwrap();
    // Another harder share_target (2048) stays at base 2^8 with no
    // write.
    task.share_target = Difficulty::from(2048_u64).to_target();
    actor.send_job(&task).await.unwrap();

    let ticket_masks: Vec<TicketMask> = actor
        .chip_commands
        .registers
        .iter()
        .filter_map(|cmd| match cmd {
            RegisterCommand::WriteRegister(WriteRegister {
                destination: Destination::Broadcast,
                register: Register::TicketMask(mask),
            }) => Some(*mask),
            _ => None,
        })
        .collect();
    assert_eq!(
        ticket_masks,
        [
            TicketMask::new(Log2Difficulty::from_difficulty(Difficulty::from(16_u64))),
            TicketMask::new(Log2Difficulty::from_difficulty(Difficulty::from(256_u64))),
        ]
    );
}

#[tokio::test]
async fn roll_ntime_preserves_state_on_conversion_and_send_failure() {
    use std::io;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use futures::Sink;

    use crate::asic::bm13xx::command::JobCommand;

    /// Sink that accepts register writes but fails job sends.
    struct FailingJobSink;

    impl Sink<RegisterCommand> for FailingJobSink {
        type Error = io::Error;
        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
            Poll::Ready(Ok(()))
        }
        fn start_send(self: Pin<&mut Self>, _: RegisterCommand) -> Result<(), io::Error> {
            Ok(())
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
            Poll::Ready(Ok(()))
        }
        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    impl Sink<JobCommand> for FailingJobSink {
        type Error = io::Error;
        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
            Poll::Ready(Ok(()))
        }
        fn start_send(self: Pin<&mut Self>, _: JobCommand) -> Result<(), io::Error> {
            Err(io::Error::other("job write failed"))
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
            Poll::Ready(Ok(()))
        }
        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    // Case 1: conversion failure (Computed merkle root with missing
    // extranonce).
    let flags = PeripheralFlags::default();
    let mut actor = idle_actor(&flags);
    let mut broken_task = task_with_a_coinbase();
    broken_task.extranonce = None;
    let initial_ntime = broken_task.ntime;
    actor.work.current_task = Some(broken_task);

    actor.roll_ntime().await;

    assert_eq!(
        actor.work.current_task.as_ref().unwrap().ntime,
        initial_ntime
    );
    assert_eq!(actor.work.chip_jobs.peek_next_id(), 0);
    assert!(actor.work.chip_jobs.get(0).is_none());

    // Case 2: sink send failure on a valid task.
    let peripherals = BoardPeripherals {
        reset_line: Box::new(MockResetLine(flags.clone())),
        regulator: flags.regulator.consumer("thread"),
        power_ceiling: flags.power_ceiling.subscribe(),
        run_signal: flags.run_signal.subscribe(),
    };
    let sys = Tree::new(Arc::new(Unconfigured)).root();
    let (event_tx, _event_rx) = mpsc::channel(4);
    let (reader, _channels) = Reader::spawn(stream::pending::<Result<Response, std::io::Error>>());
    let mut failing_actor = Actor::new(
        ThreadAttributes::attach(&sys),
        chip_config::bm1370(),
        TopologySpec::single_domain(1),
        event_tx,
        Arc::new(RwLock::new(HashThreadStatus::default())),
        FailingJobSink,
        peripherals,
        reader,
    );
    let valid_task = test_task();
    let start_ntime = valid_task.ntime;
    failing_actor.work.current_task = Some(valid_task);

    failing_actor.roll_ntime().await;

    assert_eq!(
        failing_actor.work.current_task.as_ref().unwrap().ntime,
        start_ntime
    );
    assert_eq!(failing_actor.work.chip_jobs.peek_next_id(), 0);
    assert!(failing_actor.work.chip_jobs.get(0).is_none());

    // Case 3: assign_task send_job failure does not orphan the
    // failed task.
    failing_actor.lifecycle = super::super::bring_up::Lifecycle::Running;
    failing_actor.work.current_task = None;
    let (tx, rx) = tokio::sync::oneshot::channel();
    let (_reg_tx, mut reg_rx) = mpsc::channel(1);
    failing_actor
        .assign_task(test_task(), tx, true, &mut reg_rx)
        .await;
    assert!(rx.await.unwrap().is_err());
    assert!(failing_actor.work.current_task.is_none());
    assert!(!failing_actor.status.read().unwrap().is_active);
}
