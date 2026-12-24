//! Local microfrontends proxy lifecycle for a run.

use std::time::Duration;

use itertools::Itertools;
use tracing::{debug, error, info, warn};
use turborepo_microfrontends_config::MicrofrontendsConfigs;
use turborepo_microfrontends_proxy::ProxyServer;

use crate::{Error, Run};

impl Run {
    pub(crate) async fn start_proxy_if_needed(
        &self,
        register_shutdown_handler: bool,
    ) -> Result<
        Option<(
            tokio::sync::broadcast::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
        Error,
    > {
        let Some(mfe_configs) = &self.execution.micro_frontend_configs else {
            return Ok(None);
        };

        if !mfe_configs.should_use_turborepo_proxy()
            || !mfe_configs.has_dev_task(self.execution.engine.task_ids())
        {
            return Ok(None);
        }

        info!("Starting Turborepo microfrontends proxy");

        let config = self.load_proxy_config(mfe_configs).await?;
        let (mut server, shutdown_handle) = self.start_proxy_server(config).await?;

        let signal_handler_complete_rx = self.setup_shutdown_handlers(
            &mut server,
            shutdown_handle.clone(),
            register_shutdown_handler,
        );

        tokio::spawn(async move {
            if let Err(e) = server.run().await {
                error!("Turborepo proxy error: {}", e);
            }
        });

        info!("Turborepo proxy started successfully");
        Ok(Some((shutdown_handle, signal_handler_complete_rx)))
    }

    async fn load_proxy_config(
        &self,
        mfe_configs: &MicrofrontendsConfigs,
    ) -> Result<turborepo_microfrontends::Config, Error> {
        let config_path = mfe_configs
            .configs()
            .sorted_by(|(a, _), (b, _)| a.cmp(b))
            .find_map(|(pkg, _tasks)| mfe_configs.config_filename(pkg));

        let Some(config_path) = config_path else {
            return Err(Error::Proxy(
                "No microfrontends config file found".to_string(),
            ));
        };

        let full_path = self.repo_root().join_unix_path(config_path);
        let contents = std::fs::read_to_string(&full_path).map_err(|e| {
            Error::Proxy(format!("Failed to read microfrontends config file: {}", e))
        })?;

        let config = turborepo_microfrontends::TurborepoMfeConfig::from_str(
            &contents,
            full_path.as_str(),
        )
        .map_err(|e| Error::Proxy(format!("Failed to parse microfrontends config: {}", e)))?;

        Ok(config.into_config())
    }

    async fn start_proxy_server(
        &self,
        config: turborepo_microfrontends::Config,
    ) -> Result<(ProxyServer, tokio::sync::broadcast::Sender<()>), Error> {
        let server = ProxyServer::new(config)
            .map_err(|e| Error::Proxy(format!("Failed to create Turborepo proxy: {}", e)))?;

        if !server.check_port_available().await {
            return Err(Error::Proxy("Port is not available.".to_string()));
        }

        let shutdown_handle = server.shutdown_handle();
        Ok((server, shutdown_handle))
    }

    fn setup_shutdown_handlers(
        &self,
        server: &mut ProxyServer,
        shutdown_handle: tokio::sync::broadcast::Sender<()>,
        register_signal_handler: bool,
    ) -> tokio::sync::oneshot::Receiver<()> {
        let (proxy_shutdown_complete_tx, proxy_shutdown_complete_rx) =
            tokio::sync::oneshot::channel();
        let (cleanup_complete_tx, cleanup_complete_rx) = tokio::sync::oneshot::channel();
        let (signal_handler_complete_tx, signal_handler_complete_rx) = register_signal_handler
            .then(tokio::sync::oneshot::channel)
            .map(|(tx, rx)| (Some(tx), Some(rx)))
            .unwrap_or((None, None));

        server.set_shutdown_complete_tx(proxy_shutdown_complete_tx);

        tokio::spawn(async move {
            if proxy_shutdown_complete_rx.await.is_ok() {
                let _ = cleanup_complete_tx.send(());
                if let Some(signal_handler_complete_tx) = signal_handler_complete_tx {
                    let _ = signal_handler_complete_tx.send(());
                }
            }
        });

        if let Some(signal_handler_complete_rx) = signal_handler_complete_rx {
            self.register_proxy_signal_handler(shutdown_handle, signal_handler_complete_rx);
        }

        cleanup_complete_rx
    }

    fn register_proxy_signal_handler(
        &self,
        shutdown_handle: tokio::sync::broadcast::Sender<()>,
        shutdown_complete_rx: tokio::sync::oneshot::Receiver<()>,
    ) {
        if let Some(subscriber) = self.services.signal_handler.subscribe() {
            let signal_handler = self.services.signal_handler.clone();
            let process_manager = self.services.processes.clone();
            let force_shutdown_timeout = Self::force_shutdown_timeout();
            let shutdown_started_emitted = self.services.shutdown_started_emitted.clone();
            tokio::spawn(async move {
                info!("Proxy signal handler registered and waiting");
                let Ok(guard) = subscriber.listen().await else {
                    debug!("proxy signal handler exited before notifying subscriber");
                    return;
                };

                if guard.signal().is_none() {
                    let _ = shutdown_handle.send(());
                    let _ = tokio::time::timeout(Duration::from_millis(1000), shutdown_complete_rx)
                        .await;
                    process_manager.stop().await;
                    debug!("Child processes stopped");
                    return;
                }

                Self::emit_shutdown_started_once(
                    shutdown_started_emitted.as_ref(),
                    force_shutdown_timeout,
                );

                let graceful_process_manager = process_manager.clone();
                let graceful_shutdown = async move {
                    info!("Signal received! Shutting down proxy BEFORE process manager stops");
                    let _ = shutdown_handle.send(());
                    debug!(
                        "Proxy shutdown signal sent, waiting for shutdown completion notification"
                    );

                    match tokio::time::timeout(
                        tokio::time::Duration::from_millis(1000),
                        shutdown_complete_rx,
                    )
                    .await
                    {
                        Ok(Ok(())) => {
                            info!("Proxy websocket close complete, now stopping child processes");
                        }
                        Ok(Err(_)) => {
                            warn!("Proxy shutdown notification channel closed unexpectedly");
                        }
                        Err(_) => {
                            info!("Proxy shutdown notification timed out after 1000 milliseconds");
                        }
                    }

                    graceful_process_manager.shutdown(None).await;
                };
                Self::wait_for_process_manager_shutdown(
                    process_manager.clone(),
                    force_shutdown_timeout,
                    Some(signal_handler.subscribe_signals()),
                    graceful_shutdown,
                )
                .await;

                debug!("Child processes stopped");
            });
        } else {
            warn!("Could not subscribe to signal handler for proxy shutdown");
        }
    }

    pub(crate) async fn cleanup_proxy(
        &self,
        proxy_shutdown: Option<(
            tokio::sync::broadcast::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    ) {
        let Some((shutdown_tx, shutdown_complete_rx)) = proxy_shutdown else {
            return;
        };

        info!("Shutting down Turborepo proxy gracefully BEFORE stopping child processes");
        let _ = shutdown_tx.send(());
        debug!("Sent shutdown signal to proxy, waiting for completion signal");

        match tokio::time::timeout(tokio::time::Duration::from_secs(2), shutdown_complete_rx).await
        {
            Ok(Ok(())) => {
                info!("Proxy shutdown completed successfully");
            }
            Ok(Err(_)) => {
                warn!("Proxy shutdown channel closed unexpectedly");
            }
            Err(_) => {
                warn!("Proxy shutdown timed out after 2 seconds");
            }
        }

        info!("Proxy shutdown complete, proceeding with visitor cleanup");
    }
}
