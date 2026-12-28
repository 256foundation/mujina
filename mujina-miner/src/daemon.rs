//! Daemon lifecycle management for mujina-miner.
//!
//! This module handles the core daemon functionality including initialization,
//! task management, signal handling, and graceful shutdown.

use std::env;
use std::sync::Arc;

use anyhow::Context as _;
use tokio::signal::unix::{self, SignalKind};
use tokio::sync::{Notify, mpsc, watch};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::api_client::types::MinerTelemetry;
use crate::tracing::prelude::*;
use crate::{
    api::{self, ApiConfig, commands::SchedulerCommand},
    backplane::Backplane,
    config::{Configuration, Location},
    cpu_miner::CpuMinerConfig,
    job_source::{
        SourceCommand, SourceEvent,
        dummy::DummySource,
        forced_rate::{ForcedRateConfig, ForcedRateSource},
        stratum_local::{StratumLocalConfig, StratumLocalSource},
        stratum_v1::StratumV1Source,
        upstream::{Endpoint, Protocol},
    },
    scheduler::{self, SourceRegistration, ThreadRegistration},
    stratum_v1::{PoolConfig as StratumPoolConfig, TcpConnector},
    systree::Tree,
    transport::{CpuDeviceInfo, Device, TransportEvent, UsbTransport, cpu as cpu_transport},
};

/// The main daemon.
pub struct Daemon {
    shutdown: CancellationToken,
    tracker: TaskTracker,
}

impl Daemon {
    /// Create a new daemon instance.
    pub fn new() -> Self {
        Self {
            shutdown: CancellationToken::new(),
            tracker: TaskTracker::new(),
        }
    }

    /// Run the daemon until shutdown is requested.
    pub async fn run(self) -> anyhow::Result<()> {
        // The layers a setting's value comes from, read before
        // anything else starts. A file the daemon cannot use ends the
        // run here, and the first board to attach resolves against a
        // full stack.
        let configuration = Configuration::load(Location::discover())?;

        // Create channels for component communication. Each transport gets its
        // own event channel; the backplane waits for one enumeration completion
        // per channel.
        let (thread_tx, thread_rx) = mpsc::channel::<ThreadRegistration>(10);
        let (source_reg_tx, source_reg_rx) = mpsc::channel::<SourceRegistration>(10);
        let mut transport_rxs: Vec<mpsc::Receiver<TransportEvent>> = Vec::new();

        // Create and start USB transport discovery
        if std::env::var("MUJINA_USB_DISABLE").is_err() {
            let (usb_tx, usb_rx) = mpsc::channel::<TransportEvent>(100);
            let usb_transport = UsbTransport::new(usb_tx);
            if let Err(e) = usb_transport.start_discovery(self.shutdown.clone()).await {
                error!("Failed to start USB discovery: {}", e);
            }
            transport_rxs.push(usb_rx);
        } else {
            info!("USB discovery disabled (MUJINA_USB_DISABLE set)");
        }

        // Inject CPU miner virtual device if configured
        if let Some(config) = CpuMinerConfig::from_env() {
            info!(threads = config.thread_count, "CPU miner enabled");
            let (cpu_tx, cpu_rx) = mpsc::channel::<TransportEvent>(100);
            let device = TransportEvent::Connected(Device::Cpu(CpuDeviceInfo {
                device_id: cpu_transport::DeviceId::new(format!("cpu-{}", config.thread_count)),
                thread_count: config.thread_count,
            }));
            // Send the device and its enumeration completion, then drop the
            // sender; the CPU transport has no further events.
            if let Err(e) = cpu_tx.send(device).await {
                error!("Failed to send CPU miner event: {}", e);
            }
            let _ = cpu_tx
                .send(TransportEvent::InitialEnumerationComplete)
                .await;
            transport_rxs.push(cpu_rx);
        }

        self.tracker
            .spawn(configuration.clone().save_until(self.shutdown.clone()));

        // The tree of all values in the miner. Boards attach
        // their own attributes under it as they are found.
        let systree = Tree::new(configuration.clone());

        // Notified once boards present at startup have started.
        let enumerated = Arc::new(Notify::new());

        // Create and start backplane
        let backplane = Backplane::new(
            transport_rxs,
            thread_tx,
            systree.root().collection("boards"),
        )
        .when_enumerated({
            let enumerated = enumerated.clone();
            move || enumerated.notify_one()
        });
        self.tracker.spawn(backplane.run(self.shutdown.clone()));

        // Create job source (Stratum v1, Stratum Local, or Dummy)
        // Controlled by environment variables:
        // - MUJINA_POOL_URL: Pool address (e.g., stratum+tcp://localhost:3333,
        //   stratum-local://localhost:3332, or stratum-local+unix:///run/sl/bitcoind.sock)
        // - MUJINA_POOL_USER: Worker username / identity (optional, defaults to "mujina-testing")
        // - MUJINA_POOL_PASS: Worker password (Stratum v1 only, defaults to "x")
        // - MUJINA_PAYOUT: Optional comma-separated payout rules for Stratum Local
        //   (<addr>[:<N>%|<N>bps|<N>ppm], omit for server-managed payouts)
        // - MUJINA_GRAFFITI: Optional Open Mode coinbase graffiti for Stratum Local
        //   (defaults to "/mujina/", set to "" to omit)
        let (source_event_tx, source_event_rx) = mpsc::channel::<SourceEvent>(100);
        let (source_cmd_tx, source_cmd_rx) = mpsc::channel(10);

        if let Ok(pool_url) = env::var("MUJINA_POOL_URL") {
            let endpoint = Endpoint::parse(&pool_url).context("Failed to parse MUJINA_POOL_URL")?;
            let pool_user =
                env::var("MUJINA_POOL_USER").unwrap_or_else(|_| "mujina-testing".to_string());
            let user_agent = "mujina-miner/0.1.0-alpha".to_string();

            // Optionally wrap with ForcedRateSource for testing (shared across protocols).
            let (pool_event_tx, pool_cmd_rx, forced_rate) = match ForcedRateConfig::from_env() {
                Some(forced_rate_config) => {
                    info!(
                        rate = %forced_rate_config.target_rate,
                        "Forced share rate wrapper enabled"
                    );
                    let (inner_event_tx, inner_event_rx) = mpsc::channel::<SourceEvent>(100);
                    let (inner_cmd_tx, inner_cmd_rx) = mpsc::channel::<SourceCommand>(10);
                    let forced_rate = ForcedRateSource::new(
                        forced_rate_config,
                        inner_event_rx,
                        source_event_tx,
                        inner_cmd_tx,
                        source_cmd_rx,
                        self.shutdown.clone(),
                    );
                    (inner_event_tx, inner_cmd_rx, Some(forced_rate))
                }
                None => (source_event_tx, source_cmd_rx, None),
            };

            let source_name = match endpoint.protocol {
                Protocol::StratumLocal => {
                    let payout = env::var("MUJINA_PAYOUT")
                        .ok()
                        .filter(|s| !s.trim().is_empty());
                    let graffiti = env::var("MUJINA_GRAFFITI").ok().map(String::into_bytes);
                    info!(
                        endpoint = %endpoint.transport,
                        worker = %pool_user,
                        has_payout = payout.is_some(),
                        "Using Stratum Local source"
                    );
                    let sl_config = StratumLocalConfig {
                        endpoint: endpoint.transport,
                        worker: pool_user,
                        payout,
                        user_agent,
                        graffiti,
                    };
                    let sl_source = StratumLocalSource::with_endpoint(
                        sl_config,
                        pool_cmd_rx,
                        pool_event_tx,
                        self.shutdown.clone(),
                    );
                    let name = sl_source.name();
                    self.tracker.spawn(async move {
                        if let Err(e) = sl_source.run().await {
                            error!("Stratum Local source error: {}", e);
                        }
                    });
                    name
                }
                Protocol::StratumV1 => {
                    let pool_pass =
                        env::var("MUJINA_POOL_PASS").unwrap_or_else(|_| "x".to_string());
                    let stratum_config = StratumPoolConfig {
                        url: pool_url.clone(),
                        username: pool_user,
                        password: pool_pass,
                        user_agent,
                    };
                    let stratum_source = StratumV1Source::new(
                        stratum_config,
                        pool_cmd_rx,
                        pool_event_tx,
                        self.shutdown.clone(),
                        Box::new(TcpConnector::new(pool_url.clone())),
                    );
                    let name = stratum_source.name();
                    self.tracker.spawn(async move {
                        if let Err(e) = stratum_source.run().await {
                            error!("Stratum v1 source error: {}", e);
                        }
                    });
                    name
                }
            };

            let source_name = match forced_rate {
                Some(forced_rate) => {
                    self.tracker.spawn(async move {
                        if let Err(e) = forced_rate.run().await {
                            error!("Forced rate wrapper error: {}", e);
                        }
                    });
                    format!("{} (forced-rate)", source_name)
                }
                None => source_name,
            };

            source_reg_tx
                .send(SourceRegistration {
                    name: source_name,
                    url: Some(pool_url),
                    event_rx: source_event_rx,
                    command_tx: source_cmd_tx,
                })
                .await?;
        } else {
            // Use DummySource
            info!("Using dummy job source (set MUJINA_POOL_URL to use Stratum v1)");

            let dummy_source = DummySource::new(
                source_cmd_rx,
                source_event_tx,
                self.shutdown.clone(),
                tokio::time::Duration::from_secs(30),
            )?;

            source_reg_tx
                .send(SourceRegistration {
                    name: "dummy".into(),
                    url: None,
                    event_rx: source_event_rx,
                    command_tx: source_cmd_tx,
                })
                .await?;

            self.tracker.spawn(async move {
                if let Err(e) = dummy_source.run().await {
                    error!("DummySource error: {}", e);
                }
            });
        }

        // Miner state channel: scheduler publishes snapshots, API serves them.
        let (miner_telemetry_tx, miner_telemetry_rx) = watch::channel(MinerTelemetry::default());

        // Command channel: API sends commands, scheduler processes them.
        let (scheduler_cmd_tx, scheduler_cmd_rx) = mpsc::channel::<SchedulerCommand>(16);

        // Start the scheduler
        self.tracker.spawn(scheduler::task(
            self.shutdown.clone(),
            thread_rx,
            source_reg_rx,
            miner_telemetry_tx,
            scheduler_cmd_rx,
            systree.root(),
        ));

        // Start the API server
        self.tracker.spawn({
            let shutdown = self.shutdown.clone();
            let systree = systree.clone();
            let configuration = configuration.clone();
            async move {
                // ASCII 'M' (77) + 'U' (85) = 7785
                const API_PORT: u16 = 7785;

                let bind_addr = match env::var("MUJINA_API_LISTEN") {
                    Ok(addr) if addr.contains(':') => addr,
                    Ok(addr) => format!("{addr}:{API_PORT}"),
                    Err(_) => format!("127.0.0.1:{API_PORT}"),
                };
                let config = ApiConfig { bind_addr };
                if let Err(e) = api::serve(
                    config,
                    shutdown,
                    miner_telemetry_rx,
                    scheduler_cmd_tx,
                    systree,
                    configuration,
                )
                .await
                {
                    error!("API server error: {}", e);
                }
            }
        });

        self.tracker.close();

        info!("Started.");
        info!("For debugging, set MUJINA_LOG=debug or trace.");

        // Install signal handlers
        let mut sigint = unix::signal(SignalKind::interrupt())?;
        let mut sigterm = unix::signal(SignalKind::terminate())?;
        let mut sighup = unix::signal(SignalKind::hangup())?;

        // Wait for a shutdown signal, rereading the configuration
        // files whenever asked. MIP-0001 UR10 asks for an explicit
        // reload rather than a file watch.
        loop {
            tokio::select! {
                _ = sigint.recv() => {
                    info!("Received SIGINT.");
                    break;
                },
                _ = sigterm.recv() => {
                    info!("Received SIGTERM.");
                    break;
                },
                _ = enumerated.notified() => {
                    // Report unused configuration entries only after
                    // startup boards and all daemon components have
                    // attached.
                    configuration.report_unused(&systree);
                },
                _ = sighup.recv() => {
                    info!("Received SIGHUP.");
                    if let Err(e) = configuration.reload(&systree) {
                        error!(
                            error = %format!("{e:#}"),
                            "Reload failed. The configuration stays as it was."
                        );
                    }
                },
            }
        }

        // Initiate shutdown
        self.shutdown.cancel();

        // Wait for all tasks to complete
        self.tracker.wait().await;
        info!("Exiting.");

        Ok(())
    }
}

impl Default for Daemon {
    fn default() -> Self {
        Self::new()
    }
}
