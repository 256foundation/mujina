//! Stratum Local job source implementation.
//!
//! Integrates the binary Cap'n Proto Stratum Local protocol into mujina-miner's
//! job source abstraction. Supports both TCP (`stratum-local://`,
//! `stratum-local+tcp://`) and Unix domain sockets (`stratum-local+unix://`).

use std::collections::VecDeque;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::pin::Pin;
use std::str::FromStr;
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use bitcoin::Network;
use bitcoin::address::{Address, NetworkChecked, NetworkUnchecked};
use bitcoin::block::Version;
use bitcoin::hash_types::{BlockHash, TxMerkleNode};
use bitcoin::hashes::{Hash as _, HashEngine as _, sha256d};
use bitcoin::pow::{CompactTarget, Target};
use stratum_local::coinbase::{
    CoinbaseParts, MAX_TXOUT_LEN, build_txout, stream_legacy_coinbase, write_compact_size,
};
use stratum_local::miner::{
    DEFAULT_MAX_IN_FLIGHT_SHARES, InFlightShares, TargetState, validate_job_additions,
};
use stratum_local::wire::{
    MAX_FRAME_SIZE, MAX_USER_AGENT_LEN, MAX_USER_IDENTITY_LEN, MiningJob, RegisterRequest,
    RegisterResponse, RegisterStatus, ShareStatus, StratumMessage, SubmitShare, TokioFrameReader,
    decode_frame, encode_frame_vec, write_frame_timeout,
};
use stratum_local::{MAINNET_MAGIC, REGTEST_MAGIC, SIGNET_MAGIC, TESTNET4_MAGIC, TESTNET5_MAGIC};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpStream, UnixStream};
use tokio::sync::mpsc;
use tokio::time::{self, Instant};
use tokio_util::sync::CancellationToken;

use crate::tracing::prelude::*;
use crate::types::HashRate;

use super::upstream::TransportEndpoint;
use super::{
    ExtranonceRange, GeneralPurposeBits, JobTemplate, MerkleRootKind, MerkleRootTemplate, Share,
    SourceCommand, SourceEvent, VersionTemplate,
};

/// Default Open Mode rolling extranonce2 width in bytes (2^32 extranonces).
const DEFAULT_OPEN_MODE_EN2_LEN: usize = 4;

/// Maximum number of recent jobs cached for late share submissions.
const MAX_CACHED_JOBS: usize = 16;

/// Handshake timeout waiting for `RegisterResponse`.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Write timeout for outbound `RegisterRequest` and `SubmitShare` frames.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// Minimum connection duration before reconnect backoff resets.
const STABLE_CONNECTION_THRESHOLD: Duration = Duration::from_secs(60);

/// Initial reconnect delay (doubles up to `MAX_RECONNECT_DELAY`, jittered).
const INITIAL_RECONNECT_DELAY: Duration = Duration::from_secs(1);

/// Maximum reconnect delay.
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(60);

/// Maximum tolerated gap between jobs before recycling the connection.
const MAX_JOB_GAP: Duration = Duration::from_secs(2 * 60);

/// Default coinbase graffiti appended by Mujina in Open Mode.
const DEFAULT_GRAFFITI: &[u8] = b"/mujina/";

/// Parts-per-million representing 100% of `unallocatedSats`.
const PPM_SCALE: u64 = 1_000_000;

/// Parsed payout rule from `MUJINA_PAYOUT` (`<addr>[:<N>%|<N>bps|<N>ppm]`).
#[derive(Debug, Clone)]
struct ParsedPayoutRule {
    address: Address<NetworkUnchecked>,
    share_ppm: u64,
}

/// Network-validated payout destination with its share in parts per million.
#[derive(Debug, Clone)]
struct ValidatedPayout {
    script: Vec<u8>,
    share_ppm: u64,
}

/// Configuration for [`StratumLocalSource`].
#[derive(Debug, Clone)]
pub struct StratumLocalConfig {
    /// Upstream TCP host:port or Unix socket path.
    pub endpoint: TransportEndpoint,
    /// Worker identity advertised in `RegisterRequest.userIdentity`.
    pub worker: String,
    /// Optional comma-separated payout rules (`<addr>[:<N>%|<N>bps|<N>ppm]`).
    /// When `None`, server-managed templates (`unallocatedSats == 0`) are
    /// mined with zero miner outputs, and jobs with `unallocatedSats > 0`
    /// are refused.
    pub payout: Option<String>,
    /// Client user agent advertised in `RegisterRequest.userAgent`.
    pub user_agent: String,
    /// Optional miner graffiti bytes for Open Mode coinbase construction.
    /// `None` uses [`DEFAULT_GRAFFITI`] (`"/mujina/"`); `Some(vec![])` omits graffiti.
    pub graffiti: Option<Vec<u8>>,
}

/// Async byte stream used by [`StratumLocalSource`].
pub trait SlStream: AsyncRead + AsyncWrite + Send + Unpin + 'static {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin + 'static> SlStream for T {}

/// Factory for opening Stratum Local transport connections.
#[async_trait]
pub trait SlConnector: Send + Sync {
    async fn connect(&mut self) -> io::Result<Pin<Box<dyn SlStream>>>;
}

/// Production TCP / Unix socket connector for Stratum Local.
pub struct EndpointConnector {
    endpoint: TransportEndpoint,
}

impl EndpointConnector {
    pub fn new(endpoint: TransportEndpoint) -> Self {
        Self { endpoint }
    }
}

#[async_trait]
impl SlConnector for EndpointConnector {
    async fn connect(&mut self) -> io::Result<Pin<Box<dyn SlStream>>> {
        match &self.endpoint {
            TransportEndpoint::Tcp { host, port } => {
                let stream = TcpStream::connect((host.as_str(), *port)).await?;
                let _ = stream.set_nodelay(true);
                Ok(Box::pin(stream))
            }
            TransportEndpoint::Unix(path) => {
                let stream = UnixStream::connect(path).await?;
                Ok(Box::pin(stream))
            }
        }
    }
}

/// Exponential backoff with per-process jitter (mirrors `StratumV1Source`).
struct ExponentialBackoff {
    current: Duration,
    initial: Duration,
    max: Duration,
    jitter_state: RandomState,
    jitter_step: u64,
}

impl ExponentialBackoff {
    fn new(initial: Duration, max: Duration) -> Self {
        Self {
            current: initial,
            initial,
            max,
            jitter_state: RandomState::new(),
            jitter_step: 0,
        }
    }

    fn next_delay(&mut self) -> Duration {
        let nominal = self.current;
        self.current = (self.current * 2).min(self.max);

        let mut hasher = self.jitter_state.build_hasher();
        hasher.write_u64(self.jitter_step);
        self.jitter_step = self.jitter_step.wrapping_add(1);
        let hash = hasher.finish();
        let jitter = 0.5 + (hash as f64 / u64::MAX as f64) * 0.5;
        nominal.mul_f64(jitter)
    }

    fn reset(&mut self) {
        self.current = self.initial;
    }
}

/// Outcome of a single connection attempt.
enum ConnectOutcome {
    Shutdown,
    Disconnected,
    Fatal(anyhow::Error),
}

/// Cached per-job state needed to assemble `SubmitShare` and re-emit on `SetTarget`.
#[derive(Debug, Clone)]
struct CachedJob {
    job_id: u32,
    prev_hash: [u8; 32],
    base_version: u32,
    version_rolling_mask: u32,
    nbits: u32,
    ntime: u32,
    height: u32,
    en2_len: usize,
    miner_graffiti: Vec<u8>,
    miner_vout_count: u16,
    miner_vouts: Vec<u8>,
    coinbase_weight_need: u32,
    merkle_root: MerkleRootKind,
}

impl CachedJob {
    fn to_job_template(&self, target_state: &TargetState) -> Result<JobTemplate> {
        let gp_bits_mask = GeneralPurposeBits::from_mask(self.version_rolling_mask);
        // Clear any base bits inside the rollable GP range so VersionTemplate::new
        // always succeeds even if a server sets bits in 13..=28.
        let clean_base = self.base_version & !((u32::from(gp_bits_mask.to_u16())) << 13);
        let version =
            VersionTemplate::new(Version::from_consensus(clean_base as i32), gp_bits_mask)
                .context("invalid Stratum Local job version template")?;

        let share_target = Target::from_le_bytes(*target_state.target());

        Ok(JobTemplate {
            id: format!("{}:{}", self.job_id, target_state.target_id()),
            prev_blockhash: BlockHash::from_byte_array(self.prev_hash),
            version,
            bits: CompactTarget::from_consensus(self.nbits),
            share_target,
            time: self.ntime,
            merkle_root: self.merkle_root.clone(),
        })
    }
}

/// Stratum Local job source.
pub struct StratumLocalSource {
    config: StratumLocalConfig,
    event_tx: mpsc::Sender<SourceEvent>,
    command_rx: mpsc::Receiver<SourceCommand>,
    shutdown: CancellationToken,
    connector: Box<dyn SlConnector>,
    expected_hashrate: HashRate,
    first_share_logged: bool,
}

impl StratumLocalSource {
    /// Create a new Stratum Local job source.
    pub fn new(
        config: StratumLocalConfig,
        command_rx: mpsc::Receiver<SourceCommand>,
        event_tx: mpsc::Sender<SourceEvent>,
        shutdown: CancellationToken,
        connector: Box<dyn SlConnector>,
    ) -> Self {
        Self {
            config,
            event_tx,
            command_rx,
            shutdown,
            connector,
            expected_hashrate: HashRate::default(),
            first_share_logged: false,
        }
    }

    /// Create a source using the default TCP / Unix endpoint connector.
    pub fn with_endpoint(
        config: StratumLocalConfig,
        command_rx: mpsc::Receiver<SourceCommand>,
        event_tx: mpsc::Sender<SourceEvent>,
        shutdown: CancellationToken,
    ) -> Self {
        let connector = Box::new(EndpointConnector::new(config.endpoint.clone()));
        Self::new(config, command_rx, event_tx, shutdown, connector)
    }

    /// Human-readable name derived from the endpoint.
    pub fn name(&self) -> String {
        self.config.endpoint.to_string()
    }

    /// Run the Stratum Local source event loop until shutdown or fatal error.
    pub async fn run(mut self) -> Result<()> {
        info!(endpoint = %self.config.endpoint, "Waiting for hash threads before connecting");

        // Phase 1: wait for a positive hashrate estimate so RegisterRequest
        // carries a meaningful nominalHashRate.
        loop {
            tokio::select! {
                Some(cmd) = self.command_rx.recv() => {
                    match cmd {
                        SourceCommand::UpdateHashRate(rate) => {
                            self.expected_hashrate = rate;
                            if !rate.is_zero() {
                                break;
                            }
                        }
                        SourceCommand::SubmitShare(_) => {}
                    }
                }
                _ = self.shutdown.cancelled() => {
                    return Ok(());
                }
            }
        }

        // Phase 2: connect and maintain session with exponential backoff.
        let mut backoff = ExponentialBackoff::new(INITIAL_RECONNECT_DELAY, MAX_RECONNECT_DELAY);

        loop {
            self.first_share_logged = false;
            info!(endpoint = %self.config.endpoint, "Connecting to Stratum Local server");

            let connected_at = Instant::now();
            match self.connect_and_run().await {
                ConnectOutcome::Shutdown => return Ok(()),
                ConnectOutcome::Fatal(err) => {
                    error!(error = %err, "Fatal Stratum Local error, not reconnecting");
                    return Err(err);
                }
                ConnectOutcome::Disconnected => {
                    if let Err(e) = self.event_tx.send(SourceEvent::ClearJobs).await {
                        warn!(error = %e, "Failed to send ClearJobs");
                    }
                    if connected_at.elapsed() >= STABLE_CONNECTION_THRESHOLD {
                        backoff.reset();
                    }
                    let delay = backoff.next_delay();
                    info!(
                        endpoint = %self.config.endpoint,
                        delay_secs = delay.as_secs_f64(),
                        "Reconnecting to Stratum Local server after backoff"
                    );
                    if self.backoff_wait(delay).await {
                        return Ok(());
                    }
                }
            }
        }
    }

    async fn connect_and_run(&mut self) -> ConnectOutcome {
        let stream = tokio::select! {
            res = self.connector.connect() => match res {
                Ok(s) => s,
                Err(e) => {
                    warn!(error = %e, "Failed to connect to Stratum Local server");
                    return ConnectOutcome::Disconnected;
                }
            },
            _ = self.shutdown.cancelled() => return ConnectOutcome::Shutdown,
        };

        let (mut reader, mut writer) = tokio::io::split(stream);

        let payout_rules = match self.config.payout.as_deref() {
            Some(raw) if !raw.trim().is_empty() => match parse_payout_rules(raw) {
                Ok(rules) => rules,
                Err(e) => {
                    return ConnectOutcome::Fatal(anyhow::anyhow!("invalid MUJINA_PAYOUT: {e}"));
                }
            },
            _ => Vec::new(),
        };

        let nominal_hash_rate = self.expected_hashrate.0;
        let worker_name = if self.config.worker.trim().is_empty() {
            "mujina"
        } else {
            self.config.worker.trim()
        };
        let user_identity = truncate_utf8(worker_name, MAX_USER_IDENTITY_LEN);
        let user_agent = truncate_utf8(&self.config.user_agent, MAX_USER_AGENT_LEN);

        // Send RegisterRequest.
        let reg_frame = match encode_frame_vec(&StratumMessage::RegisterRequest(RegisterRequest {
            nominal_hash_rate,
            user_identity,
            user_agent,
        })) {
            Ok(f) => f,
            Err(e) => return ConnectOutcome::Fatal(anyhow::anyhow!("encode RegisterRequest: {e}")),
        };

        if let Err(e) = write_frame_timeout(&mut writer, &reg_frame, WRITE_TIMEOUT).await {
            warn!(error = %e, "Failed to send RegisterRequest");
            return ConnectOutcome::Disconnected;
        }

        let mut frame_reader = TokioFrameReader::new(MAX_FRAME_SIZE);

        // Await RegisterResponse within HANDSHAKE_TIMEOUT.
        let (session_extranonce, network_magic, payouts) = match self
            .await_register_response(&mut reader, &mut frame_reader, payout_rules)
            .await
        {
            Ok(res) => res,
            Err(outcome) => return outcome,
        };

        let mut target_state = TargetState::new();
        let mut in_flight: InFlightShares<256, u32> = InFlightShares::new();
        let mut jobs: VecDeque<CachedJob> = VecDeque::with_capacity(MAX_CACHED_JOBS);
        let mut last_prev_hash: Option<[u8; 32]> = None;
        let mut deferred_job: Option<(CachedJob, bool)> = None;
        let mut gap_start = Instant::now();
        let mut warned_unused_payout = false;

        loop {
            tokio::select! {
                res = frame_reader.read_frame(&mut reader) => {
                    let frame = match res {
                        Ok(Some(f)) => f,
                        Ok(None) => {
                            warn!("Stratum Local server closed connection");
                            break ConnectOutcome::Disconnected;
                        }
                        Err(e) => {
                            warn!(error = %e, "Stratum Local read error");
                            break ConnectOutcome::Disconnected;
                        }
                    };

                    match decode_frame(frame) {
                        Ok(StratumMessage::SetTarget(set_target)) => {
                            target_state.apply(&set_target);
                            debug!(
                                target_id = target_state.target_id(),
                                "Received Stratum Local SetTarget"
                            );

                            if let Some((job, is_replace)) = deferred_job.take() {
                                if let Err(e) = self.emit_job(&job, &target_state, is_replace).await {
                                    warn!(error = %e, "Failed to emit deferred job");
                                }
                            } else if let Some(active) = jobs.back() {
                                // Re-emit current job with the new share_target and target_id
                                // so in-flight shares for the previous target keep its target_id.
                                if let Err(e) = self.emit_job(active, &target_state, false).await {
                                    warn!(error = %e, "Failed to re-emit job after SetTarget");
                                }
                            }
                        }

                        Ok(StratumMessage::MiningJob(job)) => {
                            gap_start = Instant::now();
                            if job.unallocated_sats == 0
                                && !payouts.is_empty()
                                && !warned_unused_payout
                            {
                                warned_unused_payout = true;
                                warn!(
                                    endpoint = %self.config.endpoint,
                                    job_id = job.job_id,
                                    payout_outputs = payouts.len(),
                                    "Server sent a server-managed job (unallocated_sats=0); configured MUJINA_PAYOUT is unused"
                                );
                            }
                            let graffiti = self
                                .config
                                .graffiti
                                .as_deref()
                                .unwrap_or(DEFAULT_GRAFFITI);

                            match prepare_cached_job(
                                &job,
                                &session_extranonce,
                                &payouts,
                                graffiti,
                            ) {
                                Ok(cached) => {
                                    let is_replace = last_prev_hash != Some(cached.prev_hash);
                                    last_prev_hash = Some(cached.prev_hash);

                                    if jobs.len() == MAX_CACHED_JOBS {
                                        jobs.pop_front();
                                    }
                                    jobs.push_back(cached.clone());

                                    if target_state.ready_for_jobs(nominal_hash_rate) {
                                        deferred_job = None;
                                        if let Err(e) =
                                            self.emit_job(&cached, &target_state, is_replace).await
                                        {
                                            warn!(error = %e, "Failed to emit MiningJob");
                                        }
                                    } else {
                                        debug!(
                                            job_id = cached.job_id,
                                            height = cached.height,
                                            "Deferring MiningJob until initial SetTarget arrives"
                                        );
                                        deferred_job = Some((cached, is_replace));
                                    }
                                }
                                Err(e) => {
                                    warn!(
                                        job_id = job.job_id,
                                        error = %e,
                                        "Refusing invalid Stratum Local MiningJob"
                                    );
                                    deferred_job = None;
                                    if let Err(send_err) =
                                        self.event_tx.send(SourceEvent::ClearJobs).await
                                    {
                                        warn!(error = %send_err, "Failed to send ClearJobs");
                                    }
                                }
                            }
                        }

                        Ok(StratumMessage::ShareResponse(resp)) => {
                            let nonce = in_flight.take(resp.job_id, resp.share_id);
                            if nonce.is_none() {
                                debug!(
                                    share_id = resp.share_id,
                                    job_id = resp.job_id,
                                    "Ignoring ShareResponse for unknown share"
                                );
                                continue;
                            }
                            match resp.status {
                                ShareStatus::Accepted => {
                                    if resp.block_found {
                                        info!(
                                            endpoint = %self.config.endpoint,
                                            job_id = resp.job_id,
                                            share_id = resp.share_id,
                                            "Block found and accepted by Stratum Local server!"
                                        );
                                    } else if !self.first_share_logged {
                                        self.first_share_logged = true;
                                        info!(
                                            endpoint = %self.config.endpoint,
                                            job_id = resp.job_id,
                                            nonce = format!("{:#x}", nonce.unwrap_or(0)),
                                            "First Stratum Local share accepted."
                                        );
                                    } else {
                                        debug!(
                                            endpoint = %self.config.endpoint,
                                            job_id = resp.job_id,
                                            share_id = resp.share_id,
                                            "Stratum Local share accepted."
                                        );
                                    }
                                }
                                ShareStatus::Stale | ShareStatus::Rejected => {
                                    warn!(
                                        endpoint = %self.config.endpoint,
                                        job_id = resp.job_id,
                                        share_id = resp.share_id,
                                        status = ?resp.status,
                                        reason = %sanitize_log_text(resp.reason),
                                        "Stratum Local share not accepted"
                                    );
                                }
                            }
                        }

                        Ok(StratumMessage::RegisterResponse(_)) => {
                            debug!("Ignoring duplicate RegisterResponse after handshake");
                        }

                        Ok(StratumMessage::RegisterRequest(_) | StratumMessage::SubmitShare(_)) => {
                            warn!("Received client-only message from Stratum Local server; disconnecting");
                            break ConnectOutcome::Disconnected;
                        }

                        Ok(StratumMessage::Unknown(disc)) => {
                            debug!(discriminant = disc, "Ignoring unknown Stratum Local message type");
                        }

                        Err(e) => {
                            warn!(error = %e, "Malformed Stratum Local frame; disconnecting");
                            break ConnectOutcome::Disconnected;
                        }
                    }
                }

                Some(cmd) = self.command_rx.recv() => {
                    match cmd {
                        SourceCommand::SubmitShare(share) => {
                            if let Err(e) = self.handle_submit_share(
                                share,
                                &session_extranonce,
                                &jobs,
                                &mut in_flight,
                                &mut writer,
                            ).await {
                                warn!(error = %e, "Failed to write SubmitShare; disconnecting");
                                break ConnectOutcome::Disconnected;
                            }
                        }
                        SourceCommand::UpdateHashRate(rate) => {
                            self.expected_hashrate = rate;
                        }
                    }
                }

                _ = time::sleep_until(gap_start + MAX_JOB_GAP) => {
                    warn!(
                        gap_secs = MAX_JOB_GAP.as_secs(),
                        network_magic = format!("{network_magic:#010x}"),
                        "No MiningJob from Stratum Local server within gap limit; reconnecting"
                    );
                    break ConnectOutcome::Disconnected;
                }

                _ = self.shutdown.cancelled() => {
                    break ConnectOutcome::Shutdown;
                }
            }
        }
    }

    async fn await_register_response<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
        frame_reader: &mut TokioFrameReader,
        payout_rules: Vec<ParsedPayoutRule>,
    ) -> std::result::Result<(Vec<u8>, u32, Vec<ValidatedPayout>), ConnectOutcome> {
        let deadline = Instant::now() + HANDSHAKE_TIMEOUT;

        loop {
            tokio::select! {
                res = frame_reader.read_frame(reader) => {
                    let frame = match res {
                        Ok(Some(f)) => f,
                        Ok(None) => {
                            warn!("Stratum Local server closed connection before RegisterResponse");
                            return Err(ConnectOutcome::Disconnected);
                        }
                        Err(e) => {
                            warn!(error = %e, "Read error awaiting RegisterResponse");
                            return Err(ConnectOutcome::Disconnected);
                        }
                    };

                    match decode_frame(frame) {
                        Ok(StratumMessage::RegisterResponse(resp)) => {
                            return self.validate_register_response(&resp, payout_rules);
                        }
                        Ok(StratumMessage::Unknown(disc)) => {
                            debug!(discriminant = disc, "Ignoring unknown message during handshake");
                            continue;
                        }
                        Ok(_) => {
                            warn!("Unexpected message before RegisterResponse");
                            return Err(ConnectOutcome::Disconnected);
                        }
                        Err(e) => {
                            warn!(error = %e, "Malformed frame awaiting RegisterResponse");
                            return Err(ConnectOutcome::Disconnected);
                        }
                    }
                }

                _ = time::sleep_until(deadline) => {
                    warn!("Timed out waiting for Stratum Local RegisterResponse");
                    return Err(ConnectOutcome::Disconnected);
                }

                _ = self.shutdown.cancelled() => {
                    return Err(ConnectOutcome::Shutdown);
                }
            }
        }
    }

    fn validate_register_response(
        &self,
        resp: &RegisterResponse<'_>,
        payout_rules: Vec<ParsedPayoutRule>,
    ) -> std::result::Result<(Vec<u8>, u32, Vec<ValidatedPayout>), ConnectOutcome> {
        match resp.status {
            RegisterStatus::Accepted => {}
            RegisterStatus::Unauthorized => {
                let reason = sanitize_log_text(resp.reject_reason);
                return Err(ConnectOutcome::Fatal(anyhow::anyhow!(
                    "Stratum Local registration unauthorized: {reason}"
                )));
            }
            RegisterStatus::Rejected => {
                let reason = sanitize_log_text(resp.reject_reason);
                warn!(reason = %reason, "Stratum Local registration rejected");
                return Err(ConnectOutcome::Disconnected);
            }
        }

        let mut payouts = Vec::with_capacity(payout_rules.len());
        for rule in payout_rules {
            match validate_address_for_magic(rule.address, resp.network_magic) {
                Ok(checked) => payouts.push(ValidatedPayout {
                    script: checked.script_pubkey().into_bytes(),
                    share_ppm: rule.share_ppm,
                }),
                Err(msg) => return Err(ConnectOutcome::Fatal(anyhow::anyhow!(msg))),
            }
        }

        info!(
            endpoint = %self.config.endpoint,
            server_identity = %sanitize_log_text(resp.server_identity),
            server_agent = %sanitize_log_text(resp.server_agent),
            network = network_name(resp.network_magic),
            extranonce = hex::encode(resp.session_extranonce),
            payout_outputs = payouts.len(),
            "Registered with Stratum Local server."
        );

        Ok((
            resp.session_extranonce.to_vec(),
            resp.network_magic,
            payouts,
        ))
    }

    async fn emit_job(
        &self,
        job: &CachedJob,
        target_state: &TargetState,
        is_replace: bool,
    ) -> Result<()> {
        let template = job.to_job_template(target_state)?;
        let event = if is_replace {
            SourceEvent::ReplaceJob(template)
        } else {
            SourceEvent::UpdateJob(template)
        };
        self.event_tx.send(event).await?;
        Ok(())
    }

    async fn handle_submit_share<W: AsyncWrite + Unpin>(
        &self,
        share: Share,
        session_extranonce: &[u8],
        jobs: &VecDeque<CachedJob>,
        in_flight: &mut InFlightShares<256, u32>,
        writer: &mut W,
    ) -> Result<()> {
        let Some((job_id, target_id)) = parse_job_and_target_id(&share.job_id) else {
            warn!(job_id = %share.job_id, "Cannot parse Stratum Local job_id:target_id");
            return Ok(());
        };

        let Some(job) = jobs.iter().rev().find(|j| j.job_id == job_id) else {
            debug!(job_id, "Dropping share for evicted Stratum Local job");
            return Ok(());
        };

        let mut miner_extranonce = Vec::with_capacity(session_extranonce.len() + job.en2_len);
        miner_extranonce.extend_from_slice(session_extranonce);
        if job.en2_len > 0 {
            match share.extranonce {
                Some(ext) => {
                    let bytes: Vec<u8> = ext.into();
                    if bytes.len() != job.en2_len {
                        warn!(
                            expected = job.en2_len,
                            got = bytes.len(),
                            "Share extranonce width mismatch"
                        );
                        return Ok(());
                    }
                    miner_extranonce.extend_from_slice(&bytes);
                }
                None => miner_extranonce.resize(session_extranonce.len() + job.en2_len, 0),
            }
        }

        // Enforce Section 2.3 recommended cap of 16 regular shares in flight,
        // reserving remaining shareId slots up to 256 for block candidates.
        let is_block = check_is_block_candidate(job, &share);
        if !is_block && in_flight.len() >= DEFAULT_MAX_IN_FLIGHT_SHARES {
            warn!(
                in_flight = in_flight.len(),
                job_id, "Dropping regular share: in-flight window full"
            );
            return Ok(());
        }

        let Some(share_id) = in_flight.allocate(job_id, share.nonce) else {
            warn!(job_id, "Dropping share: all 256 shareIds in flight");
            return Ok(());
        };

        let submit = SubmitShare {
            share_id,
            target_id,
            job_id,
            nonce: share.nonce,
            ntime: share.time,
            version: share.version.to_consensus() as u32,
            miner_extranonce: &miner_extranonce,
            miner_graffiti: &job.miner_graffiti,
            miner_vout_count: job.miner_vout_count,
            miner_vouts: &job.miner_vouts,
            coinbase_weight_need: job.coinbase_weight_need,
        };

        let frame = encode_frame_vec(&StratumMessage::SubmitShare(submit))
            .map_err(|e| anyhow::anyhow!("encode SubmitShare: {e}"))?;

        write_frame_timeout(writer, &frame, WRITE_TIMEOUT).await?;
        debug!(
            job_id,
            target_id,
            share_id,
            nonce = format!("{:#x}", share.nonce),
            "Submitted Stratum Local share"
        );
        Ok(())
    }

    async fn backoff_wait(&mut self, delay: Duration) -> bool {
        let sleep = tokio::time::sleep(delay);
        tokio::pin!(sleep);

        loop {
            tokio::select! {
                _ = &mut sleep => return false,
                Some(cmd) = self.command_rx.recv() => {
                    if let SourceCommand::UpdateHashRate(rate) = cmd {
                        self.expected_hashrate = rate;
                    }
                }
                _ = self.shutdown.cancelled() => return true,
            }
        }
    }
}

/// Validate an inbound `MiningJob` and build a [`CachedJob`] for Mujina's scheduler.
fn prepare_cached_job(
    job: &MiningJob<'_>,
    session_extranonce: &[u8],
    payouts: &[ValidatedPayout],
    graffiti: &[u8],
) -> Result<CachedJob> {
    // Build miner payout outputs if unallocated_sats > 0.
    let mut miner_vouts = Vec::new();
    let mut miner_vout_count: u16 = 0;
    if job.unallocated_sats > 0 {
        if payouts.is_empty() {
            anyhow::bail!("job has unallocated_sats > 0 but no MUJINA_PAYOUT configured");
        }
        let total_ppm: u64 = payouts.iter().map(|p| p.share_ppm).sum();
        let mut allocated: u64 = 0;
        let last_idx = payouts.len() - 1;
        for (idx, rule) in payouts.iter().enumerate() {
            let sats = if idx == last_idx && total_ppm == PPM_SCALE {
                job.unallocated_sats.saturating_sub(allocated)
            } else {
                ((u128::from(job.unallocated_sats) * u128::from(rule.share_ppm))
                    / u128::from(PPM_SCALE)) as u64
            };
            if sats == 0 {
                continue;
            }
            let mut buf = [0u8; MAX_TXOUT_LEN];
            let len = build_txout(sats, &rule.script, &mut buf)
                .ok_or_else(|| anyhow::anyhow!("payout script exceeds MAX_SCRIPT_PUBKEY_LEN"))?;
            miner_vouts.extend_from_slice(&buf[..len]);
            miner_vout_count = miner_vout_count
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("miner vout count overflow"))?;
            allocated = allocated
                .checked_add(sats)
                .ok_or_else(|| anyhow::anyhow!("miner payout sum overflow"))?;
        }
    }

    let validated = validate_job_additions(
        job,
        session_extranonce,
        DEFAULT_OPEN_MODE_EN2_LEN,
        &miner_vouts,
        miner_vout_count,
        graffiti,
    )
    .map_err(|e| anyhow::anyhow!("{e}"))?;

    let en2_len = validated.en2_len;
    let miner_graffiti = graffiti[..validated.miner_graffiti_len].to_vec();
    let total_vout_count = validated.total_vout_count;
    let script_sig_len = validated.script_sig_len;
    let weight_need = validated.coinbase_weight_need;

    let merkle_branches: Vec<TxMerkleNode> = job
        .merkle_path
        .chunks_exact(32)
        .map(|chunk| {
            let mut arr = [0u8; 32];
            arr.copy_from_slice(chunk);
            TxMerkleNode::from_byte_array(arr)
        })
        .collect();

    let merkle_root = if en2_len == 0 {
        let mut engine = sha256d::Hash::engine();
        stream_legacy_coinbase(
            &CoinbaseParts {
                coinbase_version: job.coinbase_version,
                script_sig_head: job.script_sig_head,
                miner_extranonce: session_extranonce,
                template_graffiti: job.template_graffiti,
                miner_graffiti: &miner_graffiti,
                script_sig_tail: job.script_sig_tail,
                coinbase_sequence: job.coinbase_sequence,
                miner_vout_count,
                miner_vouts: &miner_vouts,
                template_vout_count: job.template_vout_count,
                template_vouts: job.template_vouts,
                coinbase_lock_time: job.coinbase_lock_time,
                merkle_path: job.merkle_path,
            },
            |chunk| engine.input(chunk),
        );
        let mut node = sha256d::Hash::from_engine(engine).to_byte_array();
        let mut concat = [0u8; 64];
        for branch in job.merkle_path.chunks_exact(32) {
            concat[..32].copy_from_slice(&node);
            concat[32..].copy_from_slice(branch);
            node = sha256d::Hash::hash(&concat).to_byte_array();
        }
        MerkleRootKind::Fixed(TxMerkleNode::from_byte_array(node))
    } else {
        // coinbase_prefix = version(4) || vin_count(1) || prevout(36) || scriptSig_len || head
        let mut coinbase_prefix = Vec::with_capacity(42 + job.script_sig_head.len());
        coinbase_prefix.extend_from_slice(&job.coinbase_version.to_le_bytes());
        coinbase_prefix.push(0x01);
        coinbase_prefix.extend_from_slice(&[0u8; 32]);
        coinbase_prefix.extend_from_slice(&0xffff_ffffu32.to_le_bytes());
        let mut cs_buf = [0u8; 9];
        let cs_len = write_compact_size(script_sig_len as u64, &mut cs_buf);
        coinbase_prefix.extend_from_slice(&cs_buf[..cs_len]);
        coinbase_prefix.extend_from_slice(job.script_sig_head);

        // coinbase_suffix = templateGraffiti || minerGraffiti || tail || sequence(4) || vout_count || minerVouts || templateVouts || locktime(4)
        let mut coinbase_suffix = Vec::with_capacity(
            job.template_graffiti.len()
                + miner_graffiti.len()
                + job.script_sig_tail.len()
                + 17
                + miner_vouts.len()
                + job.template_vouts.len(),
        );
        coinbase_suffix.extend_from_slice(job.template_graffiti);
        coinbase_suffix.extend_from_slice(&miner_graffiti);
        coinbase_suffix.extend_from_slice(job.script_sig_tail);
        coinbase_suffix.extend_from_slice(&job.coinbase_sequence.to_le_bytes());
        let vout_cs_len = write_compact_size(u64::from(total_vout_count), &mut cs_buf);
        coinbase_suffix.extend_from_slice(&cs_buf[..vout_cs_len]);
        coinbase_suffix.extend_from_slice(&miner_vouts);
        coinbase_suffix.extend_from_slice(job.template_vouts);
        coinbase_suffix.extend_from_slice(&job.coinbase_lock_time.to_le_bytes());

        let extranonce_range = ExtranonceRange::full(en2_len)?;

        MerkleRootKind::Computed(MerkleRootTemplate {
            coinbase_prefix,
            extranonce_prefix: session_extranonce.to_vec(),
            extranonce_range,
            coinbase_suffix,
            merkle_branches,
        })
    };

    Ok(CachedJob {
        job_id: job.job_id,
        prev_hash: *job.prev_hash,
        base_version: job.version,
        version_rolling_mask: job.version_rolling_mask,
        nbits: job.nbits,
        ntime: job.ntime,
        height: job.height,
        en2_len,
        miner_graffiti,
        miner_vout_count,
        miner_vouts,
        coinbase_weight_need: weight_need,
        merkle_root,
    })
}

/// Check if a solved share meets the block's network target (`nbits`).
fn check_is_block_candidate(job: &CachedJob, share: &Share) -> bool {
    let merkle_root = match (&job.merkle_root, share.extranonce) {
        (MerkleRootKind::Fixed(root), _) => *root,
        (MerkleRootKind::Computed(tmpl), Some(ext)) => match tmpl.compute_merkle_root(&ext) {
            Ok(root) => root,
            Err(_) => return false,
        },
        _ => return false,
    };

    let header = bitcoin::block::Header {
        version: share.version,
        prev_blockhash: BlockHash::from_byte_array(job.prev_hash),
        merkle_root,
        time: share.time,
        bits: CompactTarget::from_consensus(job.nbits),
        nonce: share.nonce,
    };
    header.validate_pow(header.target()).is_ok()
}

/// Parse comma-separated payout rules: `<addr>[:<N>%|<N>bps|<N>ppm]`.
///
/// The final entry may omit the `:share` suffix to claim the remainder up to
/// 100% (e.g. `bc1qdev...:1%,bc1qme...` assigns 1% and 99%; a single unsuffixed
/// address assigns 100%).
fn parse_payout_rules(raw: &str) -> Result<Vec<ParsedPayoutRule>> {
    let entries: Vec<&str> = raw.split(',').map(str::trim).collect();
    if entries.is_empty() || entries.iter().any(|e| e.is_empty()) {
        anyhow::bail!("empty entry in payout rule list");
    }

    let last_idx = entries.len() - 1;
    let mut rules = Vec::with_capacity(entries.len());
    let mut total_ppm: u64 = 0;

    for (idx, entry) in entries.iter().enumerate() {
        let (addr_str, share_ppm) = match entry.split_once(':') {
            Some((a, spec)) => (a.trim(), parse_share_ppm(spec.trim())?),
            None => {
                if idx != last_idx {
                    anyhow::bail!("only the last payout entry may omit a share suffix ('{entry}')");
                }
                let remainder = PPM_SCALE.saturating_sub(total_ppm);
                if remainder == 0 {
                    anyhow::bail!(
                        "no remaining payout share left for unsuffixed address '{entry}'"
                    );
                }
                (*entry, remainder)
            }
        };
        let address = Address::<NetworkUnchecked>::from_str(addr_str)
            .with_context(|| format!("invalid Bitcoin address '{addr_str}'"))?;
        total_ppm = total_ppm
            .checked_add(share_ppm)
            .ok_or_else(|| anyhow::anyhow!("payout share sum overflow"))?;
        if total_ppm > PPM_SCALE {
            anyhow::bail!("payout shares exceed 100% ({total_ppm} ppm)");
        }
        rules.push(ParsedPayoutRule { address, share_ppm });
    }

    Ok(rules)
}

fn parse_share_ppm(spec: &str) -> Result<u64> {
    let (num_str, mult) = if let Some(n) = spec.strip_suffix('%') {
        (n, 10_000u64)
    } else if let Some(n) = spec.strip_suffix("bps") {
        (n, 100u64)
    } else if let Some(n) = spec.strip_suffix("ppm") {
        (n, 1u64)
    } else {
        anyhow::bail!("invalid payout share '{spec}' (expected %, bps, or ppm suffix)");
    };

    let val: u64 = num_str
        .trim()
        .parse()
        .with_context(|| format!("invalid payout share number in '{spec}'"))?;
    if val == 0 {
        anyhow::bail!("payout share must be greater than zero ('{spec}')");
    }
    let ppm = val
        .checked_mul(mult)
        .ok_or_else(|| anyhow::anyhow!("payout share overflow in '{spec}'"))?;
    if ppm > PPM_SCALE {
        anyhow::bail!("payout share '{spec}' exceeds 100%");
    }
    Ok(ppm)
}

/// Validate a payout address against the server's `networkMagic`.
fn validate_address_for_magic(
    addr: Address<NetworkUnchecked>,
    magic: u32,
) -> std::result::Result<Address<NetworkChecked>, String> {
    let expected = match magic {
        MAINNET_MAGIC => Network::Bitcoin,
        REGTEST_MAGIC => Network::Regtest,
        SIGNET_MAGIC => Network::Signet,
        TESTNET4_MAGIC | TESTNET5_MAGIC => Network::Testnet4,
        _ => Network::Testnet,
    };

    // Accept Testnet / Testnet4 / Signet interchangeably on non-mainnet, non-regtest
    // chains (including custom signet magics), while keeping mainnet and regtest strict.
    let checked = match expected {
        Network::Bitcoin => addr.require_network(Network::Bitcoin),
        Network::Regtest => addr.require_network(Network::Regtest),
        _ => addr
            .clone()
            .require_network(Network::Signet)
            .or_else(|_| addr.clone().require_network(Network::Testnet))
            .or_else(|_| addr.require_network(Network::Testnet4)),
    };

    checked.map_err(|e| {
        format!(
            "payout address does not match server network {} ({magic:#010x}): {e}",
            network_name(magic)
        )
    })
}

fn network_name(magic: u32) -> &'static str {
    match magic {
        MAINNET_MAGIC => "mainnet",
        TESTNET4_MAGIC => "testnet4",
        TESTNET5_MAGIC => "testnet5",
        SIGNET_MAGIC => "signet",
        REGTEST_MAGIC => "regtest",
        _ => "custom/testnet",
    }
}

fn parse_job_and_target_id(id: &str) -> Option<(u32, u8)> {
    let (job_s, target_s) = id.split_once(':')?;
    Some((job_s.parse().ok()?, target_s.parse().ok()?))
}

/// Truncate `s` to at most `max_bytes` on a valid UTF-8 character boundary.
fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn sanitize_log_text(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job_source::Extranonce;
    use stratum_local::wire::{SetTarget, ShareResponse, write_frame};
    use tokio::io::DuplexStream;

    struct DuplexConnector {
        stream: Option<DuplexStream>,
    }

    #[async_trait]
    impl SlConnector for DuplexConnector {
        async fn connect(&mut self) -> io::Result<Pin<Box<dyn SlStream>>> {
            self.stream
                .take()
                .map(|s| Box::pin(s) as Pin<Box<dyn SlStream>>)
                .ok_or_else(|| io::Error::new(io::ErrorKind::ConnectionRefused, "mock exhausted"))
        }
    }

    fn sample_template_vouts() -> Vec<u8> {
        // 0-sat witness commitment OP_RETURN output (47 bytes: 8 value + 1 len + 38 script)
        let mut v = vec![0u8; 8];
        v.push(38);
        v.extend_from_slice(&[0x6a, 0x24, 0xaa, 0x21, 0xa9, 0xed]);
        v.extend_from_slice(&[0u8; 32]);
        v
    }

    fn sample_mining_job<'a>(
        prev_hash: &'a [u8; 32],
        template_vouts: &'a [u8],
        merkle_path: &'a [u8],
    ) -> MiningJob<'a> {
        MiningJob {
            job_id: 42,
            version: 0x2000_0000,
            version_rolling_mask: 0x1fff_ffe0,
            prev_hash,
            ntime: 0x6553_f100,
            nbits: 0x1d00_ffff,
            height: 840_000,
            total_sats: 312_500_000,
            unallocated_sats: 312_500_000,
            coinbase_version: 2,
            coinbase_sequence: 0xffff_ffff,
            coinbase_lock_time: 0,
            script_sig_head: &[0x03, 0x20, 0xa1, 0x07],
            template_graffiti: b"/pool/",
            script_sig_tail: &[],
            template_vout_count: 1,
            template_vouts,
            merkle_path,
            tx_count: 1,
            coinbase_weight_budget: 8000,
            graffiti_budget: 32,
            script_sig_len: 0,
        }
    }

    fn single_payout(addr: &str) -> Vec<ValidatedPayout> {
        let spk = Address::from_str(addr)
            .unwrap()
            .assume_checked()
            .script_pubkey()
            .into_bytes();
        vec![ValidatedPayout {
            script: spk,
            share_ppm: PPM_SCALE,
        }]
    }

    #[test]
    fn parse_payout_rules_single_multi_and_invalid() {
        let addr1 = "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4";
        let addr2 = "1BvBMSEYstWetqTFn5Au4m4GFg7xJaNVN2";

        let single = parse_payout_rules(addr1).unwrap();
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].share_ppm, PPM_SCALE);

        let split = parse_payout_rules(&format!("{addr1}:90%, {addr2}:10%")).unwrap();
        assert_eq!(split.len(), 2);
        assert_eq!(split[0].share_ppm, 900_000);
        assert_eq!(split[1].share_ppm, 100_000);

        let mixed = parse_payout_rules(&format!("{addr1}:5000bps,{addr2}:250000ppm")).unwrap();
        assert_eq!(mixed[0].share_ppm, 500_000);
        assert_eq!(mixed[1].share_ppm, 250_000);

        // Last address without suffix gets the remainder.
        let remainder = parse_payout_rules(&format!("{addr1}:1%,{addr2}")).unwrap();
        assert_eq!(remainder.len(), 2);
        assert_eq!(remainder[0].share_ppm, 10_000);
        assert_eq!(remainder[1].share_ppm, 990_000);

        // Unsuffixed non-last entry, 100% + unsuffixed, >100%, or 0% must fail.
        assert!(parse_payout_rules(&format!("{addr1},{addr2}")).is_err());
        assert!(parse_payout_rules(&format!("{addr1}:100%,{addr2}")).is_err());
        assert!(parse_payout_rules(&format!("{addr1}:60%,{addr2}:50%")).is_err());
        assert!(parse_payout_rules(&format!("{addr1}:0%")).is_err());
        assert!(parse_payout_rules(&format!("{addr1}:50")).is_err());
    }

    #[test]
    fn prepare_job_multi_payout_preserves_exact_satoshis() {
        let prev = [0x11u8; 32];
        let vouts = sample_template_vouts();
        let mut job = sample_mining_job(&prev, &vouts, &[]);
        // Choose an amount not evenly divisible by 3 to verify remainder goes to last output.
        job.total_sats = 100;
        job.unallocated_sats = 100;

        let spk1 = Address::from_str("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4")
            .unwrap()
            .assume_checked()
            .script_pubkey()
            .into_bytes();
        let spk2 = Address::from_str("1BvBMSEYstWetqTFn5Au4m4GFg7xJaNVN2")
            .unwrap()
            .assume_checked()
            .script_pubkey()
            .into_bytes();
        let payouts = vec![
            ValidatedPayout {
                script: spk1,
                share_ppm: 333_333,
            },
            ValidatedPayout {
                script: spk2,
                share_ppm: 666_667,
            },
        ];

        let cached = prepare_cached_job(&job, &[1, 2, 3, 4], &payouts, b"")
            .expect("multi-payout job should succeed");
        assert_eq!(cached.miner_vout_count, 2);
        assert!(cached.miner_graffiti.is_empty());
        let sum = stratum_local::coinbase::validate_template_vouts(
            &cached.miner_vouts,
            cached.miner_vout_count,
        )
        .unwrap();
        assert_eq!(sum, 100);
    }

    #[test]
    fn prepare_job_server_managed_without_payout_address() {
        let prev = [0x11u8; 32];
        let vouts = sample_template_vouts();

        // unallocated_sats > 0 without payout rules must be refused.
        let unallocated_job = sample_mining_job(&prev, &vouts, &[]);
        assert!(prepare_cached_job(&unallocated_job, &[1, 2, 3, 4], &[], b"/mujina/").is_err());

        // unallocated_sats == 0 without payout rules succeeds with 0 miner outputs.
        let mut managed_job = sample_mining_job(&prev, &vouts, &[]);
        managed_job.total_sats = 0;
        managed_job.unallocated_sats = 0;
        let cached = prepare_cached_job(&managed_job, &[1, 2, 3, 4], &[], b"/mujina/")
            .expect("server-managed job without payout address should succeed");
        assert_eq!(cached.miner_vout_count, 0);
        assert!(cached.miner_vouts.is_empty());
    }

    #[test]
    fn validate_address_network_matching() {
        let mainnet = Address::from_str("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4").unwrap();
        assert!(validate_address_for_magic(mainnet.clone(), MAINNET_MAGIC).is_ok());
        assert!(validate_address_for_magic(mainnet.clone(), SIGNET_MAGIC).is_err());
        assert!(validate_address_for_magic(mainnet, REGTEST_MAGIC).is_err());

        let signet = Address::from_str("tb1q926s020s7nl8nv47vk5tgrfr3ckt8ja2um2k7z").unwrap();
        assert!(validate_address_for_magic(signet.clone(), SIGNET_MAGIC).is_ok());
        assert!(validate_address_for_magic(signet.clone(), TESTNET4_MAGIC).is_ok());
        assert!(validate_address_for_magic(signet, MAINNET_MAGIC).is_err());
    }

    #[test]
    fn prepare_job_open_and_closed_en2_zero() {
        let prev = [0x11u8; 32];
        let vouts = sample_template_vouts();
        let job = sample_mining_job(&prev, &vouts, &[]);
        let payouts = single_payout("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4");

        // Open Mode: 4-byte rolling en2 + graffiti.
        let cached = prepare_cached_job(&job, &[1, 2, 3, 4], &payouts, b"/mujina/")
            .expect("open mode job should succeed");
        assert_eq!(cached.en2_len, 4);
        assert_eq!(cached.miner_graffiti, b"/mujina/");
        assert_eq!(cached.miner_vout_count, 1);
        assert!(matches!(cached.merkle_root, MerkleRootKind::Computed(_)));

        // Verify MerkleRootTemplate computes a valid coinbase txid/merkle root.
        if let MerkleRootKind::Computed(ref tmpl) = cached.merkle_root {
            let root = tmpl
                .compute_merkle_root(&Extranonce::from_array([0, 0, 0, 1]))
                .expect("merkle root computation must succeed");
            assert_ne!(root, TxMerkleNode::all_zeros());
        }

        // Closed Mode with en2 == 0 -> Fixed merkle root.
        let mut closed = job;
        closed.script_sig_len =
            (closed.script_sig_head.len() + closed.template_graffiti.len() + 4) as u8;
        let cached_closed = prepare_cached_job(&closed, &[1, 2, 3, 4], &payouts, b"/mujina/")
            .expect("closed mode en2 == 0 should succeed");
        assert_eq!(cached_closed.en2_len, 0);
        assert!(cached_closed.miner_graffiti.is_empty());
        assert!(matches!(
            cached_closed.merkle_root,
            MerkleRootKind::Fixed(_)
        ));
    }

    #[test]
    fn prepare_job_rejects_bad_reward_and_weight() {
        let prev = [0x11u8; 32];
        let vouts = sample_template_vouts();
        let payouts = single_payout("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4");

        let mut bad_reward = sample_mining_job(&prev, &vouts, &[]);
        bad_reward.unallocated_sats += 1;
        assert!(prepare_cached_job(&bad_reward, &[1, 2, 3, 4], &payouts, b"/m/").is_err());

        let mut tight_weight = sample_mining_job(&prev, &vouts, &[]);
        tight_weight.coinbase_weight_budget = 16;
        assert!(prepare_cached_job(&tight_weight, &[1, 2, 3, 4], &payouts, b"/m/").is_err());

        let mut zero_nbits = sample_mining_job(&prev, &vouts, &[]);
        zero_nbits.nbits = 0;
        assert!(prepare_cached_job(&zero_nbits, &[1, 2, 3, 4], &payouts, b"/m/").is_err());
    }

    #[tokio::test]
    async fn end_to_end_handshake_job_target_and_share_submit() {
        let (client_stream, mut server_stream) = tokio::io::duplex(16384);
        let (event_tx, mut event_rx) = mpsc::channel(16);
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let shutdown = CancellationToken::new();

        let config = StratumLocalConfig {
            endpoint: TransportEndpoint::Tcp {
                host: "127.0.0.1".into(),
                port: 3332,
            },
            worker: "rig01".into(),
            payout: Some("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4".into()),
            user_agent: "mujina-test/0.1".into(),
            graffiti: Some(b"/mujina/".to_vec()),
        };

        let source = StratumLocalSource::new(
            config,
            cmd_rx,
            event_tx,
            shutdown.clone(),
            Box::new(DuplexConnector {
                stream: Some(client_stream),
            }),
        );
        let task = tokio::spawn(source.run());

        // Report positive hashrate to trigger connection.
        cmd_tx
            .send(SourceCommand::UpdateHashRate(HashRate::from_gigahashes(
                500.0,
            )))
            .await
            .unwrap();

        // Server reads RegisterRequest.
        let mut server_reader = TokioFrameReader::new(MAX_FRAME_SIZE);
        let frame = server_reader
            .read_frame(&mut server_stream)
            .await
            .unwrap()
            .unwrap();
        match decode_frame(frame).unwrap() {
            StratumMessage::RegisterRequest(req) => {
                assert_eq!(req.user_identity, "rig01");
                assert_eq!(req.nominal_hash_rate, 500_000_000_000);
            }
            other => panic!("expected RegisterRequest, got {other:?}"),
        }

        // Server sends RegisterResponse (Accepted).
        let reg_resp = encode_frame_vec(&StratumMessage::RegisterResponse(RegisterResponse {
            status: RegisterStatus::Accepted,
            network_magic: MAINNET_MAGIC,
            server_identity: "test-server",
            server_agent: "sl-test/0.3",
            session_extranonce: &[0xaa, 0xbb, 0xcc, 0xdd],
            reject_reason: "",
        }))
        .unwrap();
        write_frame(&mut server_stream, &reg_resp).await.unwrap();

        // Server sends MiningJob before SetTarget -> must be deferred because nominal_hash_rate > 0.
        let prev = [0x22u8; 32];
        let vouts = sample_template_vouts();
        let job_frame = encode_frame_vec(&StratumMessage::MiningJob(sample_mining_job(
            &prev,
            &vouts,
            &[],
        )))
        .unwrap();
        write_frame(&mut server_stream, &job_frame).await.unwrap();

        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            event_rx.try_recv().is_err(),
            "job must wait for initial SetTarget"
        );

        // Server sends SetTarget (target_id = 7) -> deferred job is now emitted.
        let mut target_le = [0u8; 32];
        target_le[30] = 0x01;
        let target_frame = encode_frame_vec(&StratumMessage::SetTarget(SetTarget {
            target_id: 7,
            target: &target_le,
        }))
        .unwrap();
        write_frame(&mut server_stream, &target_frame)
            .await
            .unwrap();

        let job_template = match event_rx.recv().await.unwrap() {
            SourceEvent::ReplaceJob(t) => t,
            other => panic!("expected ReplaceJob, got {other:?}"),
        };
        assert_eq!(job_template.id, "42:7");
        assert_eq!(job_template.share_target, Target::from_le_bytes(target_le));

        // Submit a share tagged with "42:7" and verify SubmitShare on the wire.
        cmd_tx
            .send(SourceCommand::SubmitShare(Share {
                job_id: "42:7".into(),
                nonce: 0x1234_5678,
                time: 0x6553_f10a,
                version: Version::from_consensus(0x2000_2000),
                extranonce: Some(Extranonce::from_array([0x00, 0x00, 0x00, 0x01])),
            }))
            .await
            .unwrap();

        let frame = server_reader
            .read_frame(&mut server_stream)
            .await
            .unwrap()
            .unwrap();
        let share_id = match decode_frame(frame).unwrap() {
            StratumMessage::SubmitShare(s) => {
                assert_eq!(s.job_id, 42);
                assert_eq!(s.target_id, 7);
                assert_eq!(s.nonce, 0x1234_5678);
                assert_eq!(s.ntime, 0x6553_f10a);
                assert_eq!(s.version, 0x2000_2000);
                assert_eq!(s.miner_extranonce, &[0xaa, 0xbb, 0xcc, 0xdd, 0, 0, 0, 1]);
                assert_eq!(s.miner_graffiti, b"/mujina/");
                assert_eq!(s.miner_vout_count, 1);
                s.share_id
            }
            other => panic!("expected SubmitShare, got {other:?}"),
        };

        // Server sends ShareResponse (Accepted).
        let share_resp = encode_frame_vec(&StratumMessage::ShareResponse(ShareResponse {
            share_id,
            job_id: 42,
            status: ShareStatus::Accepted,
            block_found: false,
            reason: "",
        }))
        .unwrap();
        write_frame(&mut server_stream, &share_resp).await.unwrap();

        shutdown.cancel();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn unauthorized_registration_is_fatal() {
        let (client_stream, mut server_stream) = tokio::io::duplex(4096);
        let (event_tx, _event_rx) = mpsc::channel(16);
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let shutdown = CancellationToken::new();

        let config = StratumLocalConfig {
            endpoint: TransportEndpoint::Tcp {
                host: "127.0.0.1".into(),
                port: 3332,
            },
            worker: "bad-worker".into(),
            payout: None,
            user_agent: "mujina-test/0.1".into(),
            graffiti: None,
        };

        let source = StratumLocalSource::new(
            config,
            cmd_rx,
            event_tx,
            shutdown,
            Box::new(DuplexConnector {
                stream: Some(client_stream),
            }),
        );
        let task = tokio::spawn(source.run());

        cmd_tx
            .send(SourceCommand::UpdateHashRate(HashRate::from_gigahashes(
                100.0,
            )))
            .await
            .unwrap();

        let mut server_reader = TokioFrameReader::new(MAX_FRAME_SIZE);
        assert!(
            server_reader
                .read_frame(&mut server_stream)
                .await
                .unwrap()
                .is_some()
        );
        let resp = encode_frame_vec(&StratumMessage::RegisterResponse(RegisterResponse {
            status: RegisterStatus::Unauthorized,
            network_magic: MAINNET_MAGIC,
            server_identity: "test",
            server_agent: "test",
            session_extranonce: &[],
            reject_reason: "not allowed",
        }))
        .unwrap();
        write_frame(&mut server_stream, &resp).await.unwrap();

        let err = task.await.unwrap().unwrap_err();
        assert!(err.to_string().contains("unauthorized"));
    }
}
